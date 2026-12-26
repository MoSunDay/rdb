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
use super::fast_codec::encode_stored_message;
use super::fast_store::{PersistJob, PersistTarget};
use tokio::sync::mpsc::UnboundedSender;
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

/// Fast-path publish for TCP `serve.rs` (`17-3`): non-persistent runs inline
/// (0 `spawn_blocking`), while `delivery_mode=2` to durable queues batches via
/// `AmqpFastStore` ELR Leader (`Ok(None)` = confirm will be emitted post-fdatasync).
pub fn publish_message_fast(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    input: PublishInput,
    tx: &UnboundedSender<Vec<u8>>,
) -> Result<Option<PublishOutcome>, AmqpError> {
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
            return Ok(Some(PublishOutcome {
                returned: false,
                confirm_tag: None,
            }));
        }
        let ctag = if ch.confirm_mode {
            ch.confirm_seq += 1;
            Some(ch.confirm_seq)
        } else {
            None
        };
        (ch.vhost.clone(), ctag)
    };
    let target_metas: Vec<(String, QueueMeta)> = {
        let r = rt
            .routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let targets = routing::route_message(
            &r,
            &vhost,
            &input.exchange,
            &input.routing_key,
            input.props.headers.as_ref(),
        )?;
        if targets.is_empty() {
            return Ok(Some(PublishOutcome {
                returned: input.mandatory,
                confirm_tag,
            }));
        }
        targets
            .into_iter()
            .filter_map(|qn| {
                r.queues
                    .get(&(vhost.clone(), qn.clone()))
                    .cloned()
                    .map(|m| (qn, m))
            })
            .collect()
    };
    if target_metas.is_empty() {
        return Ok(Some(PublishOutcome {
            returned: input.mandatory,
            confirm_tag,
        }));
    }
    let is_persistent = input.props.delivery_mode == Some(2);
    let any_durable = is_persistent && target_metas.iter().any(|(_, m)| m.durable);
    let now = now_ms();
    let msg_ttl = input
        .props
        .expiration
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok());
    if !any_durable && !(confirm_tag.is_some() && rt.fast_store.has_pending()) {
        for (qname, qmeta) in target_metas {
            let eff_ttl = match (qmeta.message_ttl_ms, msg_ttl) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let msg = StoredMessage {
                log_offset: None,
                exchange: input.exchange.clone(),
                routing_key: input.routing_key.clone(),
                props: input.props.clone(),
                body: input.body.clone(),
                redelivered: false,
                enqueued_ms: now,
                expires_ms: eff_ttl.map(|t| now.saturating_add(t)),
            };
            enqueue_persisted_into_queue(rt, &vhost, &qname, &qmeta, msg, 0);
            dispatch_queue(rt, &vhost, &qname);
        }
        return Ok(Some(PublishOutcome {
            returned: false,
            confirm_tag,
        }));
    }
    let mut targets = Vec::with_capacity(target_metas.len());
    for (qname, qmeta) in target_metas {
        let eff_ttl = match (qmeta.message_ttl_ms, msg_ttl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let msg = StoredMessage {
            log_offset: None,
            exchange: input.exchange.clone(),
            routing_key: input.routing_key.clone(),
            props: input.props.clone(),
            body: input.body.clone(),
            redelivered: false,
            enqueued_ms: now,
            expires_ms: eff_ttl.map(|t| now.saturating_add(t)),
        };
        let encoded = if is_persistent && qmeta.durable {
            Some(
                encode_stored_message(&msg).map_err(|e| {
                    chan_err(REPLY_INTERNAL_ERROR, format!("persist failed: {e}"), 60, 40)
                })?,
            )
        } else {
            None
        };
        targets.push(PersistTarget {
            qname,
            qmeta,
            msg,
            encoded,
        });
    }
    rt.fast_store.submit_persist(PersistJob {
        vhost,
        channel,
        confirm_tag,
        tx: tx.clone(),
        targets,
    });
    Ok(None)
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
    enqueue_persisted_into_queue(rt, vhost, qname, qmeta, msg, dlx_depth);
    Ok(())
}

/// Insert an already-persisted (or transient) message into `QueueBucket` and apply max-length DLX.
pub(super) fn enqueue_persisted_into_queue(
    rt: &AmqpRuntime,
    vhost: &str,
    qname: &str,
    qmeta: &QueueMeta,
    msg: StoredMessage,
    dlx_depth: u8,
) {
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
        let off = old.log_offset;
        if dead_letter_message(rt, vhost, qmeta, old, "maxlen", dlx_depth) {
            if let Some(off) = off {
                rt.fast_store.mark_acked_sync(&rt.port, vhost, qname, off);
            }
        }
    }
}

/// Route `msg` to its configured dead-letter exchange (`RPO=0`).
/// Returns `true` when DLX is not configured (message dropped intentionally) or
/// when DLX persistence succeeded; returns `false` only on durable write failure.
pub(super) fn dead_letter_message(
    rt: &AmqpRuntime,
    vhost: &str,
    qmeta: &QueueMeta,
    mut msg: StoredMessage,
    reason: &str,
    dlx_depth: u8,
) -> bool {
    if dlx_depth >= 4 {
        return true;
    }
    let Some(dlx) = qmeta.dlx.as_deref() else {
        return true;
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
    execute_publish(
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
    )
    .is_ok()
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
        let off = m.log_offset;
        if dead_letter_message(rt, vhost, &qmeta, m, "expired", 0) {
            if let Some(off) = off {
                rt.fast_store.mark_acked_sync(&rt.port, vhost, qname, off);
            }
        }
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
