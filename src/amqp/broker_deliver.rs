//! AMQP 0-9-1 publish routing, TTL/DLX dead-lettering, requeue, and QoS-aware
//! push delivery (`04-4` & `10-5` T19: per-`(vhost, queue)` fine-grained locks).

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

use super::broker::{
    enforce_amqp_write_fence, get_queue_bucket, now_ms, queue_bucket, AmqpRuntime, PublishInput,
    UnackedItem,
};
use super::broker_store::{self, StoredMessage};
use super::codec::{encode_body_frames, encode_header_frame, FieldTable, FieldValue};
use super::methods_enc::encode_basic_deliver;
use super::routing::{self, QueueMeta};
use super::{chan_err, AmqpError, REPLY_INTERNAL_ERROR, REPLY_NOT_FOUND};

/// Outcome of `Basic.Publish` (mandatory return + optional Publisher Confirm tag).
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
    let ch_arc = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
        .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 60, 40))?;
    let (vhost, confirm_tag) = {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        (ch.vhost.clone(), ctag)
    };
    let returned = execute_publish(rt, &vhost, input, 0)?;
    Ok(PublishOutcome {
        returned,
        confirm_tag,
    })
}

pub(super) fn execute_publish(
    rt: &AmqpRuntime,
    vhost: &str,
    input: PublishInput,
    dlx_depth: u8,
) -> Result<bool, AmqpError> {
    let target_metas: Vec<(String, QueueMeta)> = {
        let r = rt
            .routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let targets = routing::route_message(
            &r,
            vhost,
            &input.exchange,
            &input.routing_key,
            input.props.headers.as_ref(),
        )?;
        if targets.is_empty() {
            return Ok(input.mandatory);
        }
        targets
            .into_iter()
            .filter_map(|qn| {
                r.queues
                    .get(&(vhost.to_string(), qn.clone()))
                    .cloned()
                    .map(|m| (qn, m))
            })
            .collect()
    };
    if target_metas.is_empty() {
        return Ok(input.mandatory);
    }
    let now = now_ms();
    let msg_ttl = input
        .props
        .expiration
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok());
    for (qname, qmeta) in target_metas {
        enqueue_into_queue(rt, vhost, &qname, &qmeta, &input, now, msg_ttl, dlx_depth)?;
        dispatch_queue(rt, vhost, &qname);
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn enqueue_into_queue(
    rt: &AmqpRuntime,
    vhost: &str,
    qname: &str,
    qmeta: &QueueMeta,
    input: &PublishInput,
    now: u64,
    msg_ttl: Option<u64>,
    dlx_depth: u8,
) -> Result<(), AmqpError> {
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
        let off = broker_store::persist_message(&rt.port, vhost, qname, &msg)
            .map_err(|e| chan_err(REPLY_INTERNAL_ERROR, format!("persist failed: {e}"), 60, 40))?;
        msg.log_offset = Some(off);
    }
    let bucket = queue_bucket(rt, vhost, qname);
    let evicted = {
        let mut qb = bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        qb.msgs.push_back(msg);
        let mut ev = Vec::new();
        if let Some(cap) = qmeta.max_length {
            while qb.msgs.len() > cap {
                if let Some(old) = qb.msgs.pop_front() {
                    ev.push(old);
                }
            }
        }
        ev
    };
    for old in evicted {
        if let Some(off) = old.log_offset {
            broker_store::mark_acked(&rt.port, vhost, qname, off);
        }
        dead_letter_message(rt, vhost, qmeta, old, "maxlen", dlx_depth);
    }
    Ok(())
}

pub(super) fn dead_letter_message(
    rt: &AmqpRuntime,
    vhost: &str,
    qmeta: &QueueMeta,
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
    msg.props.expiration = None;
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
        rt,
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

pub(super) fn sweep_expired(rt: &AmqpRuntime, vhost: &str, qname: &str) {
    let qmeta = rt
        .routing
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .get(&(vhost.to_string(), qname.to_string()))
        .cloned();
    let Some(qmeta) = qmeta else { return };
    let Some(bucket) = get_queue_bucket(rt, vhost, qname) else {
        return;
    };
    let now = now_ms();
    let expired = {
        let mut qb = bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !qb.msgs.iter().any(|m| m.expires_ms.is_some_and(|e| now >= e)) {
            return;
        }
        let mut exp = Vec::new();
        let mut kept = VecDeque::with_capacity(qb.msgs.len());
        while let Some(m) = qb.msgs.pop_front() {
            if m.expires_ms.is_some_and(|e| now >= e) {
                exp.push(m);
            } else {
                kept.push_back(m);
            }
        }
        qb.msgs = kept;
        exp
    };
    for m in expired {
        if let Some(off) = m.log_offset {
            broker_store::mark_acked(&rt.port, vhost, qname, off);
        }
        dead_letter_message(rt, vhost, &qmeta, m, "expired", 0);
    }
}

pub fn requeue_items(rt: &AmqpRuntime, items: Vec<UnackedItem>) {
    let mut touched = BTreeSet::new();
    for item in items.into_iter().rev() {
        let mut m = item.msg;
        m.redelivered = true;
        touched.insert((item.vhost.clone(), item.queue.clone()));
        if let Some(bucket) = get_queue_bucket(rt, &item.vhost, &item.queue) {
            let mut qb = bucket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            qb.msgs.push_front(m);
        }
    }
    for (vh, qn) in touched {
        dispatch_queue(rt, &vh, &qn);
    }
}

/// Push ready messages from `(vhost, queue)` to eligible consumers respecting
/// `Basic.Qos` under ONLY this queue's `QueueBucket` lock.
pub fn dispatch_queue(rt: &AmqpRuntime, vhost: &str, queue: &str) {
    sweep_expired(rt, vhost, queue);
    let Some(bucket) = get_queue_bucket(rt, vhost, queue) else {
        return;
    };
    let mut qb = bucket
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if qb.msgs.is_empty() || qb.consumers.is_empty() {
            break;
        }
        let n_subs = qb.consumers.len();
        let start = qb.rr_cursor % n_subs;
        let mut picked = None;
        for step in 0..n_subs {
            let idx = (start + step) % n_subs;
            let sub = &qb.consumers[idx];
            if sub.tx.is_closed() {
                continue;
            }
            let eligible = rt
                .channels
                .get(&(sub.conn_id, sub.channel))
                .is_some_and(|entry| {
                    let ch = entry
                        .value()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let Some(msg) = qb.msgs.pop_front() else {
            break;
        };
        qb.rr_cursor = (idx + 1) % n_subs;
        let ch_arc = rt
            .channels
            .get(&(sub.conn_id, sub.channel))
            .map(|e| Arc::clone(e.value()));
        let Some(ch_arc) = ch_arc else {
            qb.msgs.push_front(msg);
            continue;
        };
        let dtag = {
            let mut ch = ch_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let dtag = ch.next_delivery_tag;
            ch.next_delivery_tag += 1;
            if sub.no_ack {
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
                let mut ch = ch_arc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                ch.unacked.remove(&dtag);
            }
            let mut m = msg;
            m.redelivered = true;
            qb.msgs.push_front(m);
            qb.consumers.retain(|c| !c.tx.is_closed());
        }
    }
}
