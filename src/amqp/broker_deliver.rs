//! AMQP 0-9-1 publish, consume, QoS dispatch, Ack/Nack/Reject, DLX, TTL & Tx engine (04-4).

use std::collections::BTreeSet;

use super::broker::{
    enforce_amqp_write_fence, now_ms, AmqpRuntime, BrokerState, PublishInput, UnackedItem,
};
use super::broker_store::{self, StoredMessage};
use super::codec::{encode_body_frames, encode_header_frame, FieldTable, FieldValue};
use super::methods_enc::encode_basic_deliver;
use super::routing;
use super::{chan_err, AmqpError, REPLY_INTERNAL_ERROR, REPLY_NOT_FOUND};
use crate::storage_port::StoragePort;

/// Result of `Basic.Publish` (used by `serve.rs` to emit `Basic.Return` & Publisher Confirm).
#[derive(Clone, Debug)]
pub struct PublishOutcome {
    pub returned: bool,
    pub confirm_tag: Option<u64>,
}

pub fn publish_message(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    input: PublishInput,
) -> Result<PublishOutcome, AmqpError> {
    enforce_amqp_write_fence(&rt.port, input.routing_key.as_bytes(), 60, 40)?;
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (vhost, tx_mode, confirm_tag) = {
        let ch = st
            .channels
            .get_mut(&(conn_id, channel))
            .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 60, 40))?;
        if ch.tx_mode {
            ch.tx_publishes.push(input);
            return Ok(PublishOutcome {
                returned: false,
                confirm_tag: None,
            });
        }
        let ctag = if ch.confirm_mode {
            ch.confirm_seq += 1;
            Some(ch.confirm_seq)
        } else {
            None
        };
        (ch.vhost.clone(), ch.tx_mode, ctag)
    };
    let _ = tx_mode;
    let returned = execute_publish(&mut st, &rt.port, &vhost, input, 0)?;
    Ok(PublishOutcome {
        returned,
        confirm_tag,
    })
}

pub(super) fn execute_publish(
    st: &mut BrokerState,
    port: &StoragePort,
    vhost: &str,
    input: PublishInput,
    dlx_depth: u8,
) -> Result<bool, AmqpError> {
    let targets = routing::route_message(
        &st.routing,
        vhost,
        &input.exchange,
        &input.routing_key,
        input.props.headers.as_ref(),
    )?;
    if targets.is_empty() {
        return Ok(input.mandatory);
    }
    let now = now_ms();
    let msg_ttl = input
        .props
        .expiration
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok());
    for qname in targets {
        enqueue_into_queue(st, port, vhost, &qname, &input, now, msg_ttl, dlx_depth)?;
        dispatch_queue(st, port, vhost, &qname);
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn enqueue_into_queue(
    st: &mut BrokerState,
    port: &StoragePort,
    vhost: &str,
    qname: &str,
    input: &PublishInput,
    now: u64,
    msg_ttl: Option<u64>,
    dlx_depth: u8,
) -> Result<(), AmqpError> {
    let Some(qmeta) = st
        .routing
        .queues
        .get(&(vhost.to_string(), qname.to_string()))
        .cloned()
    else {
        return Ok(());
    };
    let eff_ttl = match (qmeta.message_ttl_ms, msg_ttl) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let mut msg = StoredMessage {
        log_offset: None,
        exchange: input.exchange.clone(),
        routing_key: input.routing_key.clone(),
        props: input.props.clone(),
        body: input.body.clone(),
        redelivered: false,
        enqueued_ms: now,
        expires_ms: eff_ttl.map(|t| now.saturating_add(t)),
    };
    if qmeta.durable && msg.props.delivery_mode == Some(2) {
        let off = broker_store::persist_message(port, vhost, qname, &msg)
            .map_err(|e| chan_err(REPLY_INTERNAL_ERROR, format!("persist failed: {e}"), 60, 40))?;
        msg.log_offset = Some(off);
    }
    let key = (vhost.to_string(), qname.to_string());
    let q = st.queues.entry(key).or_default();
    q.push_back(msg);
    if let Some(cap) = qmeta.max_length {
        let mut evicted = Vec::new();
        while q.len() > cap {
            if let Some(old) = q.pop_front() {
                evicted.push(old);
            }
        }
        for old in evicted {
            if let Some(off) = old.log_offset {
                broker_store::mark_acked(port, vhost, qname, off);
            }
            dead_letter_message(st, port, vhost, &qmeta, old, "maxlen", dlx_depth);
        }
    }
    Ok(())
}

pub(super) fn dead_letter_message(
    st: &mut BrokerState,
    port: &StoragePort,
    vhost: &str,
    qmeta: &routing::QueueMeta,
    mut msg: StoredMessage,
    reason: &str,
    dlx_depth: u8,
) {
    if dlx_depth >= 4 {
        return;
    }
    let Some(dlx) = qmeta.dlx.as_deref() else {
        return;
    };
    let rk = qmeta
        .dlrk
        .clone()
        .unwrap_or_else(|| msg.routing_key.clone());
    msg.props.expiration = None; // Clear original per-message TTL per RabbitMQ DLX spec.
    let hdrs = msg.props.headers.get_or_insert_with(FieldTable::new);
    hdrs.insert(
        "x-first-death-queue".into(),
        FieldValue::LongString(qmeta.name.as_bytes().to_vec()),
    );
    hdrs.insert(
        "x-first-death-reason".into(),
        FieldValue::LongString(reason.as_bytes().to_vec()),
    );
    hdrs.insert(
        "x-first-death-exchange".into(),
        FieldValue::LongString(msg.exchange.as_bytes().to_vec()),
    );
    let _ = execute_publish(
        st,
        port,
        vhost,
        PublishInput {
            exchange: dlx.to_string(),
            routing_key: rk,
            mandatory: false,
            props: msg.props,
            body: msg.body,
        },
        dlx_depth + 1,
    );
}

pub(super) fn sweep_expired(st: &mut BrokerState, port: &StoragePort, vhost: &str, qname: &str) {
    let key = (vhost.to_string(), qname.to_string());
    let Some(qmeta) = st.routing.queues.get(&key).cloned() else {
        return;
    };
    let now = now_ms();
    let mut expired = Vec::new();
    if let Some(q) = st.queues.get_mut(&key) {
        let mut kept = std::collections::VecDeque::with_capacity(q.len());
        while let Some(m) = q.pop_front() {
            if m.expires_ms.is_some_and(|exp| now >= exp) {
                expired.push(m);
            } else {
                kept.push_back(m);
            }
        }
        *q = kept;
    }
    for m in expired {
        if let Some(off) = m.log_offset {
            broker_store::mark_acked(port, vhost, qname, off);
        }
        dead_letter_message(st, port, vhost, &qmeta, m, "expired", 0);
    }
}

pub fn requeue_items(st: &mut BrokerState, port: &StoragePort, items: Vec<UnackedItem>) {
    let mut touched = BTreeSet::new();
    for item in items.into_iter().rev() {
        let mut m = item.msg;
        m.redelivered = true;
        touched.insert((item.vhost.clone(), item.queue.clone()));
        if let Some(q) = st.queues.get_mut(&(item.vhost, item.queue)) {
            q.push_front(m);
        }
    }
    for (vh, qn) in touched {
        dispatch_queue(st, port, &vh, &qn);
    }
}

/// Push ready messages from `(vhost, queue)` to eligible consumers respecting `Basic.Qos`.
pub fn dispatch_queue(st: &mut BrokerState, port: &StoragePort, vhost: &str, queue: &str) {
    sweep_expired(st, port, vhost, queue);
    let key = (vhost.to_string(), queue.to_string());
    loop {
        if st.queues.get(&key).is_none_or(|q| q.is_empty()) {
            break;
        }
        let n_subs = st.consumers.get(&key).map_or(0, Vec::len);
        if n_subs == 0 {
            break;
        }
        let start = st.rr_cursor.get(&key).copied().unwrap_or(0) % n_subs;
        let mut picked = None;
        for step in 0..n_subs {
            let idx = (start + step) % n_subs;
            let sub = &st.consumers[&key][idx];
            if sub.tx.is_closed() {
                continue;
            }
            let eligible = st
                .channels
                .get(&(sub.conn_id, sub.channel))
                .is_some_and(|ch| {
                    ch.flow_active
                        && (ch.prefetch_count == 0 || ch.unacked.len() < ch.prefetch_count as usize)
                });
            if eligible {
                picked = Some((idx, sub.clone()));
                break;
            }
        }
        let Some((idx, sub)) = picked else {
            break;
        };
        let Some(msg) = st.queues.get_mut(&key).and_then(|q| q.pop_front()) else {
            break;
        };
        st.rr_cursor.insert(key.clone(), (idx + 1) % n_subs);
        let dtag = {
            let Some(ch) = st.channels.get_mut(&(sub.conn_id, sub.channel)) else {
                st.queues.get_mut(&key).unwrap().push_front(msg);
                continue;
            };
            let dtag = ch.next_delivery_tag;
            ch.next_delivery_tag += 1;
            if sub.no_ack {
                if let Some(off) = msg.log_offset {
                    broker_store::mark_acked(port, vhost, queue, off);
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
        let mut wire = encode_basic_deliver(
            sub.channel,
            &sub.consumer_tag,
            dtag,
            msg.redelivered,
            &msg.exchange,
            &msg.routing_key,
        );
        wire.extend_from_slice(&encode_header_frame(
            sub.channel,
            60,
            msg.body.len() as u64,
            &msg.props,
        ));
        for bf in encode_body_frames(sub.channel, &msg.body, sub.frame_max) {
            wire.extend_from_slice(&bf);
        }
        if sub.tx.send(wire).is_err() {
            if !sub.no_ack {
                if let Some(ch) = st.channels.get_mut(&(sub.conn_id, sub.channel)) {
                    ch.unacked.remove(&dtag);
                }
            }
            let mut m = msg;
            m.redelivered = true;
            st.queues.get_mut(&key).unwrap().push_front(m);
            if let Some(subs) = st.consumers.get_mut(&key) {
                subs.retain(|c| !c.tx.is_closed());
            }
        }
    }
}
