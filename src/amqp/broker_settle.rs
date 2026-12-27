//! AMQP 0-9-1 consumer registration, Basic.Get, Ack/Nack/Reject, Recover & Tx
//! commit/rollback (`04-4` & `10-5` T19: per-queue sharded locks + O(touched)
//! settlement dispatch).

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use super::broker::{
    get_queue_bucket, queue_bucket, AmqpRuntime, ConsumerSub, SettleOp, UnackedItem,
};
use super::broker_deliver::{
    dead_letter_message, dispatch_queue, execute_publish, requeue_items, sweep_expired,
};
use super::broker_store::StoredMessage;
use super::{chan_err, AmqpError, REPLY_NOT_FOUND, REPLY_PRECONDITION_FAILED};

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
    let exists = rt
        .routing
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .contains_key(&(vhost.to_string(), queue.to_string()));
    if !exists {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no queue '{queue}'"),
            60,
            20,
        ));
    }
    let tag = if req_tag.is_empty() {
        let seq = rt.tag_seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("amq.ctag-{seq}")
    } else {
        req_tag.to_string()
    };
    let bucket = queue_bucket(rt, vhost, queue);
    let mut qb = bucket
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    qb.consumers.push(ConsumerSub {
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
    dispatch_queue(rt, vhost, queue);
}

pub fn cancel_consumer(rt: &AmqpRuntime, conn_id: u64, channel: u16, tag: &str) {
    let q_arcs: Vec<Arc<std::sync::Mutex<super::broker::QueueBucket>>> =
        rt.queues.iter().map(|e| Arc::clone(e.value())).collect();
    for q_arc in q_arcs {
        let mut qb = q_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        qb.consumers
            .retain(|c| !(c.conn_id == conn_id && c.channel == channel && c.consumer_tag == tag));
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
    let exists = rt
        .routing
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .contains_key(&(vhost.to_string(), queue.to_string()));
    if !exists {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no queue '{queue}'"),
            60,
            70,
        ));
    }
    sweep_expired(rt, vhost, queue);
    let Some(bucket) = get_queue_bucket(rt, vhost, queue) else {
        return Ok(None);
    };
    let (msg, remaining) = {
        let mut qb = bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(msg) = qb.msgs.pop_front() else {
            return Ok(None);
        };
        let rem = qb.msgs.len() as u32;
        (msg, rem)
    };
    let ch_arc = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
        .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 60, 70))?;
    let dtag = {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dtag = ch.next_delivery_tag;
        ch.next_delivery_tag += 1;
        if no_ack {
            if let Some(off) = msg.log_offset {
                rt.fast_store.mark_acked(&rt.port, vhost, queue, off);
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
    if let Some(ch_arc) = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
    {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ch.tx_mode {
            ch.tx_settles.push(SettleOp::Ack {
                tag: delivery_tag,
                multiple,
            });
            return Ok(());
        }
    }
    apply_settle(
        rt,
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
    if let Some(ch_arc) = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
    {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ch.tx_mode {
            ch.tx_settles.push(SettleOp::Nack {
                tag: delivery_tag,
                multiple,
                requeue,
            });
            return Ok(());
        }
    }
    apply_settle(
        rt,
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
    let items: Vec<UnackedItem> = rt
        .channels
        .get(&(conn_id, channel))
        .map(|entry| {
            let mut ch = entry
                .value()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut ch.unacked).into_values().collect()
        })
        .unwrap_or_default();
    requeue_items(rt, items);
}

fn validate_tx_commit(
    rt: &AmqpRuntime,
    ch: &crate::amqp::broker::ChannelRuntime,
) -> Result<(), AmqpError> {
    if !ch.tx_publishes.is_empty() {
        let routing = rt
            .routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for p in &ch.tx_publishes {
            if !p.exchange.is_empty()
                && !routing.exchanges.contains_key(&(ch.vhost.clone(), p.exchange.clone()))
            {
                return Err(chan_err(
                    REPLY_NOT_FOUND,
                    format!("no exchange '{}' in vhost '{}'", p.exchange, ch.vhost),
                    90,
                    20,
                ));
            }
        }
    }
    if !ch.tx_settles.is_empty() {
        let mut sim: BTreeSet<u64> = ch.unacked.keys().copied().collect();
        for s in &ch.tx_settles {
            let (tag, multiple) = match *s {
                SettleOp::Ack { tag, multiple } | SettleOp::Nack { tag, multiple, .. } => {
                    (tag, multiple)
                }
            };
            if multiple {
                if tag == 0 {
                    sim.clear();
                } else if !sim.contains(&tag) {
                    return Err(chan_err(
                        REPLY_PRECONDITION_FAILED,
                        format!("unknown delivery tag {tag}"),
                        90,
                        20,
                    ));
                } else {
                    sim.retain(|&t| t > tag);
                }
            } else if !sim.remove(&tag) {
                return Err(chan_err(
                    REPLY_PRECONDITION_FAILED,
                    format!("unknown delivery tag {tag}"),
                    90,
                    20,
                ));
            }
        }
    }
    Ok(())
}

pub fn tx_commit(rt: &AmqpRuntime, conn_id: u64, channel: u16) -> Result<(), AmqpError> {
    let ch_arc = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
        .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 90, 20))?;
    let (vhost, pubs, settles) = {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !ch.tx_mode {
            return Err(chan_err(
                REPLY_PRECONDITION_FAILED,
                "channel not in tx mode",
                90,
                20,
            ));
        }
        validate_tx_commit(rt, &ch)?;
        (
            ch.vhost.clone(),
            std::mem::take(&mut ch.tx_publishes),
            std::mem::take(&mut ch.tx_settles),
        )
    };
    for p in pubs {
        let _ = execute_publish(rt, &vhost, p, 0)?;
    }
    for s in settles {
        match s {
            SettleOp::Ack { tag, multiple } => {
                apply_settle(rt, conn_id, channel, tag, multiple, true, false, 80)?;
            }
            SettleOp::Nack {
                tag,
                multiple,
                requeue,
            } => {
                apply_settle(rt, conn_id, channel, tag, multiple, false, requeue, 120)?;
            }
        }
    }
    rt.fast_store.flush_all_sync();
    Ok(())
}

pub fn tx_rollback(rt: &AmqpRuntime, conn_id: u64, channel: u16) -> Result<(), AmqpError> {
    let ch_arc = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
        .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 90, 30))?;
    let mut ch = ch_arc
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    delivery_tag: u64,
    multiple: bool,
    is_ack: bool,
    requeue: bool,
    method_id: u16,
) -> Result<(), AmqpError> {
    let ch_arc = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
        .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 60, method_id))?;
    let settled: Vec<UnackedItem> = {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    if !is_ack && requeue {
        // Push back in reverse delivery-tag order so original FIFO order is preserved at queue head.
        for item in settled.into_iter().rev() {
            touched.insert((item.vhost.clone(), item.queue.clone()));
            let mut m = item.msg;
            m.redelivered = true;
            let bucket = queue_bucket(rt, &item.vhost, &item.queue);
            let mut qb = bucket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            qb.msgs.push_front(m);
        }
    } else {
    for item in settled {
        touched.insert((item.vhost.clone(), item.queue.clone()));
        if is_ack {
            if let Some(off) = item.msg.log_offset {
                rt.fast_store.mark_acked(&rt.port, &item.vhost, &item.queue, off);
            }
        } else {
            let off = item.msg.log_offset;
            let qmeta = rt
                .routing
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .queues
                .get(&(item.vhost.clone(), item.queue.clone()))
                .cloned();
            let dlx_ok = match qmeta {
                Some(qmeta) => dead_letter_message(rt, &item.vhost, &qmeta, item.msg, "rejected", 0),
                None => true,
            };
            if dlx_ok {
                if let Some(off) = off {
                    rt.fast_store.mark_acked_sync(&rt.port, &item.vhost, &item.queue, off);
                }
            }
        }
    }
    }
    for (vh, qn) in touched {
        dispatch_queue(rt, &vh, &qn);
    }
    Ok(())
}
