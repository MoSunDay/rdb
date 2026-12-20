//! AMQP 0-9-1 consumer registration, Basic.Get, Ack/Nack/Reject, Recover & Tx commit/rollback (04-4).

use std::collections::BTreeSet;

use tokio::sync::mpsc::UnboundedSender;

use super::broker::{AmqpRuntime, BrokerState, ConsumerSub, SettleOp, UnackedItem};
use super::broker_deliver::{
    dead_letter_message, dispatch_queue, execute_publish, requeue_items, sweep_expired,
};
use super::broker_store::{self, StoredMessage};
use super::{chan_err, AmqpError, REPLY_NOT_FOUND, REPLY_PRECONDITION_FAILED};
use crate::storage_port::StoragePort;

/// One `Basic.Get` result (`None` = `Basic.GetEmpty`).
#[derive(Clone, Debug)]
pub struct GetOutcome {
    pub delivery_tag: u64,
    pub msg: StoredMessage,
    pub remaining: u32,
}

/// Register a consumer (`Basic.Consume`). Caller sends `ConsumeOk` BEFORE calling `dispatch_consumer_queue`.
#[allow(clippy::too_many_arguments)]
pub fn register_consumer(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    vhost: &str,
    queue: &str,
    req_tag: &str,
    no_ack: bool,
    frame_max: u32,
    tx: UnboundedSender<Vec<u8>>,
) -> Result<String, AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (vhost.to_string(), queue.to_string());
    if !st.routing.queues.contains_key(&key) {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no queue '{queue}'"),
            60,
            20,
        ));
    }
    let tag = if req_tag.is_empty() {
        st.tag_seq += 1;
        format!("amq.ctag-{}", st.tag_seq)
    } else {
        req_tag.to_string()
    };
    st.consumers.entry(key).or_default().push(ConsumerSub {
        conn_id,
        channel,
        consumer_tag: tag.clone(),
        no_ack,
        frame_max,
        tx,
    });
    Ok(tag)
}

pub fn dispatch_consumer_queue(rt: &AmqpRuntime, vhost: &str, queue: &str) {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    dispatch_queue(&mut st, &rt.port, vhost, queue);
}

pub fn cancel_consumer(rt: &AmqpRuntime, conn_id: u64, channel: u16, tag: &str) {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for subs in st.consumers.values_mut() {
        subs.retain(|c| !(c.conn_id == conn_id && c.channel == channel && c.consumer_tag == tag));
    }
}

pub fn basic_get(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    vhost: &str,
    queue: &str,
    no_ack: bool,
) -> Result<Option<GetOutcome>, AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (vhost.to_string(), queue.to_string());
    if !st.routing.queues.contains_key(&key) {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no queue '{queue}'"),
            60,
            70,
        ));
    }
    sweep_expired(&mut st, &rt.port, vhost, queue);
    let Some(msg) = st.queues.get_mut(&key).and_then(|q| q.pop_front()) else {
        return Ok(None);
    };
    let remaining = st.queues.get(&key).map_or(0, |q| q.len() as u32);
    let dtag = {
        let ch = st
            .channels
            .get_mut(&(conn_id, channel))
            .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 60, 70))?;
        let dtag = ch.next_delivery_tag;
        ch.next_delivery_tag += 1;
        if no_ack {
            if let Some(off) = msg.log_offset {
                broker_store::mark_acked(&rt.port, vhost, queue, off);
            }
        } else {
            ch.unacked.insert(
                dtag,
                UnackedItem {
                    vhost: vhost.to_string(),
                    queue: queue.to_string(),
                    msg: msg.clone(),
                },
            );
        }
        dtag
    };
    Ok(Some(GetOutcome {
        delivery_tag: dtag,
        msg,
        remaining,
    }))
}

pub fn basic_ack(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    delivery_tag: u64,
    multiple: bool,
) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if st
        .channels
        .get(&(conn_id, channel))
        .is_some_and(|c| c.tx_mode)
    {
        if let Some(ch) = st.channels.get_mut(&(conn_id, channel)) {
            ch.tx_settles.push(SettleOp::Ack {
                tag: delivery_tag,
                multiple,
            });
        }
        return Ok(());
    }
    apply_settle(
        &mut st,
        &rt.port,
        conn_id,
        channel,
        delivery_tag,
        multiple,
        true,
        false,
        80,
    )
}

pub fn basic_nack_or_reject(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    delivery_tag: u64,
    multiple: bool,
    requeue: bool,
    method_id: u16,
) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if st
        .channels
        .get(&(conn_id, channel))
        .is_some_and(|c| c.tx_mode)
    {
        if let Some(ch) = st.channels.get_mut(&(conn_id, channel)) {
            ch.tx_settles.push(SettleOp::Nack {
                tag: delivery_tag,
                multiple,
                requeue,
            });
        }
        return Ok(());
    }
    apply_settle(
        &mut st,
        &rt.port,
        conn_id,
        channel,
        delivery_tag,
        multiple,
        false,
        requeue,
        method_id,
    )
}

pub fn basic_recover(rt: &AmqpRuntime, conn_id: u64, channel: u16) {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let items: Vec<UnackedItem> = st
        .channels
        .get_mut(&(conn_id, channel))
        .map(|ch| std::mem::take(&mut ch.unacked).into_values().collect())
        .unwrap_or_default();
    requeue_items(&mut st, &rt.port, items);
}

pub fn tx_commit(rt: &AmqpRuntime, conn_id: u64, channel: u16) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (vhost, pubs, settles) = {
        let ch = st
            .channels
            .get_mut(&(conn_id, channel))
            .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 90, 20))?;
        if !ch.tx_mode {
            return Err(chan_err(
                REPLY_PRECONDITION_FAILED,
                "channel not in tx mode",
                90,
                20,
            ));
        }
        (
            ch.vhost.clone(),
            std::mem::take(&mut ch.tx_publishes),
            std::mem::take(&mut ch.tx_settles),
        )
    };
    for p in pubs {
        let _ = execute_publish(&mut st, &rt.port, &vhost, p, 0)?;
    }
    for s in settles {
        match s {
            SettleOp::Ack { tag, multiple } => {
                apply_settle(
                    &mut st, &rt.port, conn_id, channel, tag, multiple, true, false, 80,
                )?;
            }
            SettleOp::Nack {
                tag,
                multiple,
                requeue,
            } => {
                apply_settle(
                    &mut st, &rt.port, conn_id, channel, tag, multiple, false, requeue, 120,
                )?;
            }
        }
    }
    Ok(())
}

pub fn tx_rollback(rt: &AmqpRuntime, conn_id: u64, channel: u16) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ch = st
        .channels
        .get_mut(&(conn_id, channel))
        .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 90, 30))?;
    if !ch.tx_mode {
        return Err(chan_err(
            REPLY_PRECONDITION_FAILED,
            "channel not in tx mode",
            90,
            30,
        ));
    }
    ch.tx_publishes.clear();
    ch.tx_settles.clear();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_settle(
    st: &mut BrokerState,
    port: &StoragePort,
    conn_id: u64,
    channel: u16,
    delivery_tag: u64,
    multiple: bool,
    is_ack: bool,
    requeue: bool,
    method_id: u16,
) -> Result<(), AmqpError> {
    let settled: Vec<UnackedItem> = {
        let ch = st
            .channels
            .get_mut(&(conn_id, channel))
            .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 60, method_id))?;
        let tags: Vec<u64> = if multiple {
            if delivery_tag == 0 {
                ch.unacked.keys().copied().collect()
            } else {
                if !ch.unacked.contains_key(&delivery_tag) {
                    return Err(chan_err(
                        REPLY_PRECONDITION_FAILED,
                        format!("unknown delivery tag {delivery_tag}"),
                        60,
                        method_id,
                    ));
                }
                ch.unacked
                    .keys()
                    .copied()
                    .filter(|&t| t <= delivery_tag)
                    .collect()
            }
        } else {
            if !ch.unacked.contains_key(&delivery_tag) {
                return Err(chan_err(
                    REPLY_PRECONDITION_FAILED,
                    format!("unknown delivery tag {delivery_tag}"),
                    60,
                    method_id,
                ));
            }
            vec![delivery_tag]
        };
        tags.into_iter()
            .filter_map(|t| ch.unacked.remove(&t))
            .collect()
    };
    let mut touched = BTreeSet::new();
    for item in settled {
        touched.insert((item.vhost.clone(), item.queue.clone()));
        if is_ack {
            if let Some(off) = item.msg.log_offset {
                broker_store::mark_acked(port, &item.vhost, &item.queue, off);
            }
        } else if requeue {
            let mut m = item.msg;
            m.redelivered = true;
            st.queues
                .entry((item.vhost, item.queue))
                .or_default()
                .push_front(m);
        } else {
            if let Some(off) = item.msg.log_offset {
                broker_store::mark_acked(port, &item.vhost, &item.queue, off);
            }
            if let Some(qmeta) = st
                .routing
                .queues
                .get(&(item.vhost.clone(), item.queue.clone()))
                .cloned()
            {
                dead_letter_message(st, port, &item.vhost, &qmeta, item.msg, "rejected", 0);
            }
        }
    }
    let all_q: Vec<(String, String)> = st.consumers.keys().cloned().collect();
    for (vh, qn) in all_q {
        if touched.contains(&(vh.clone(), qn.clone()))
            || st.consumers.contains_key(&(vh.clone(), qn.clone()))
        {
            dispatch_queue(st, port, &vh, &qn);
        }
    }
    Ok(())
}
