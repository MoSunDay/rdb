//! Atomic single-wave AMQP `Tx.Commit` and batch `Ack`/`Nack(multiple=true)->DLX` executor (`33-2`).
//!
//! Coalesces multi-message durable publishes (`tx_publishes` and batch DLX rejections) into ONE
//! `try_extent_publish_multi_queue_on_rt` (`CF_KV == 0`) or `log_append` wave (`1x fdatasync`,
//! `RPO=0`), and aggregates all acked/dead-lettered offsets into ONE `mark_acked_batch_sync`
//! cursor barrier instead of `2N` per-message `fdatasync`s.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::storage_port::multimodel::log_append;
use crate::storage_port::types::LogAppendInput;

use super::broker::{
    enforce_amqp_write_fence, now_ms, queue_bucket, AmqpRuntime, PublishInput, SettleOp,
    UnackedItem,
};
use super::broker_deliver::dispatch_queue;
use super::broker_settle::validate_tx_commit;
use super::broker_store::{self, StoredMessage};
use super::codec::{FieldTable, FieldValue};
use super::fast_codec::encode_stored_message;
use super::routing::{self, QueueMeta};
use super::{chan_err, AmqpError, REPLY_INTERNAL_ERROR, REPLY_NOT_FOUND, REPLY_PRECONDITION_FAILED};

struct StagedDelivery {
    qname: String,
    qmeta: QueueMeta,
    msg: StoredMessage,
    encoded: Option<Vec<u8>>,
}

fn persist_err(e: impl std::fmt::Display) -> AmqpError {
    chan_err(REPLY_INTERNAL_ERROR, format!("persist failed: {e}"), 60, 40)
}

/// Route, durably persist in ONE atomic wave (`1x fdatasync`, `RPO=0`, `CF_KV == 0` under Extent),
/// and enqueue a batch of `PublishInput`s into their target queue buckets.
pub(super) fn publish_batch_sync(
    rt: &AmqpRuntime,
    vhost: &str,
    inputs: Vec<PublishInput>,
    dlx_depth: u8,
) -> Result<BTreeSet<(String, String)>, AmqpError> {
    if inputs.is_empty() {
        return Ok(BTreeSet::new());
    }
    if dlx_depth == 0 {
        enforce_amqp_write_fence(&rt.port, inputs[0].routing_key.as_bytes(), 90, 20)?;
    }
    let now = now_ms();
    let mut staged: Vec<StagedDelivery> = Vec::with_capacity(inputs.len());
    {
        let r = rt.routing.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        for input in inputs {
            let targets = routing::route_message(
                &r, vhost, &input.exchange, &input.routing_key, input.props.headers.as_ref(),
            )?;
            if targets.is_empty() {
                continue;
            }
            let is_persistent = input.props.delivery_mode == Some(2);
            let msg_ttl = input.props.expiration.as_deref().and_then(|s| s.parse::<u64>().ok());
            for qname in targets {
                let Some(qmeta) = r.queues.get(&(vhost.to_string(), qname.clone())).cloned() else {
                    continue;
                };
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
                let encoded = if qmeta.durable && is_persistent {
                    Some(encode_stored_message(&msg).map_err(persist_err)?)
                } else {
                    None
                };
                staged.push(StagedDelivery { qname, qmeta, msg, encoded });
            }
        }
    }
    if staged.is_empty() {
        return Ok(BTreeSet::new());
    }

    // Persist ALL durable deliveries across ALL target queues in ONE atomic wave (`RPO=0`).
    if let Some(ert) = crate::state::lookup_extent_runtime_for_port(&rt.port) {
        type ExtentGroup = (Vec<usize>, Vec<(i64, Vec<u8>)>);
        let mut grouped: BTreeMap<String, ExtentGroup> = BTreeMap::new();
        for (idx, item) in staged.iter_mut().enumerate() {
            if let Some(payload) = item.encoded.take() {
                let entry = grouped.entry(item.qname.clone()).or_default();
                entry.0.push(idx);
                entry.1.push((item.msg.enqueued_ms as i64, payload));
            }
        }
        if !grouped.is_empty() {
            let mut loc_groups = Vec::with_capacity(grouped.len());
            let mut batches = Vec::with_capacity(grouped.len());
            for (qname, (locs, items)) in grouped {
                loc_groups.push(locs);
                batches.push((vhost.to_string(), qname, items));
            }
            let results = super::extent_bridge::try_extent_publish_multi_queue_on_rt(&ert, batches);
            for (locs, res) in loc_groups.into_iter().zip(results) {
                let base_off = res.map_err(persist_err)?;
                for (seq, idx) in locs.into_iter().enumerate() {
                    staged[idx].msg.log_offset = Some(base_off.saturating_add(seq as u64));
                }
            }
        }
    } else {
        let mut grouped: BTreeMap<String, (Vec<usize>, Vec<LogAppendInput>)> = BTreeMap::new();
        for (idx, item) in staged.iter_mut().enumerate() {
            if let Some(payload) = item.encoded.take() {
                let entry = grouped.entry(item.qname.clone()).or_default();
                entry.0.push(idx);
                entry.1.push(LogAppendInput {
                    ts_ms: item.msg.enqueued_ms as i64,
                    flags: 0,
                    key: item.msg.routing_key.as_bytes().to_vec(),
                    value: payload,
                    headers: Vec::new(),
                });
            }
        }
        for (qname, (locs, entries)) in grouped {
            let base_off = log_append(&rt.port, &broker_store::log_topic(vhost, &qname), 0, &entries)
                .map_err(persist_err)?;
            for (seq, idx) in locs.into_iter().enumerate() {
                staged[idx].msg.log_offset = Some(base_off.saturating_add(seq as u64));
            }
        }
    }

    let mut by_queue: BTreeMap<String, (QueueMeta, Vec<StoredMessage>)> = BTreeMap::new();
    for item in staged {
        by_queue.entry(item.qname).or_insert_with(|| (item.qmeta, Vec::new())).1.push(item.msg);
    }
    let mut touched = BTreeSet::new();
    let mut evicted_dlx: Vec<(String, QueueMeta, StoredMessage)> = Vec::new();
    for (qname, (qmeta, msgs)) in by_queue {
        touched.insert((vhost.to_string(), qname.clone()));
        let bucket = queue_bucket(rt, vhost, &qname);
        let evicted = {
            let mut qb = bucket.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            qb.msgs.extend(msgs);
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
            evicted_dlx.push((vhost.to_string(), qmeta.clone(), old));
        }
    }
    if !evicted_dlx.is_empty() {
        let offsets: Vec<(String, String, Option<u64>)> = evicted_dlx
            .iter()
            .map(|(vh, qm, m)| (vh.clone(), qm.name.clone(), m.log_offset))
            .collect();
        let (ok_flags, dlx_touched) = dead_letter_batch(rt, evicted_dlx, "maxlen", dlx_depth);
        touched.extend(dlx_touched);
        let mut ack_updates: BTreeMap<(String, String), Vec<u64>> = BTreeMap::new();
        for ((vh, qn, off_opt), ok) in offsets.into_iter().zip(ok_flags) {
            if ok {
                if let Some(off) = off_opt {
                    ack_updates.entry((vh, qn)).or_default().push(off);
                }
            }
        }
        rt.fast_store.mark_acked_batch_sync(&rt.port, &ack_updates);
    }
    Ok(touched)
}

/// Batch dead-letter route + single-wave durable persist preserving exact `x-first-death-*` headers.
pub(super) fn dead_letter_batch(
    rt: &AmqpRuntime,
    items: Vec<(String, QueueMeta, StoredMessage)>,
    reason: &str,
    dlx_depth: u8,
) -> (Vec<bool>, BTreeSet<(String, String)>) {
    let n = items.len();
    let mut ok_flags = vec![true; n];
    let mut touched = BTreeSet::new();
    if dlx_depth >= 4 || n == 0 {
        return (ok_flags, touched);
    }
    let mut by_vhost: BTreeMap<String, (Vec<usize>, Vec<PublishInput>)> = BTreeMap::new();
    for (idx, (vhost, qmeta, mut msg)) in items.into_iter().enumerate() {
        let Some(dlx) = qmeta.dlx.as_deref() else {
            continue;
        };
        let rk = qmeta.dlrk.clone().unwrap_or_else(|| msg.routing_key.clone());
        msg.props.expiration = None;
        let hdrs = msg.props.headers.get_or_insert_with(FieldTable::new);
        hdrs.insert("x-first-death-queue".into(), FieldValue::LongString(qmeta.name.as_bytes().to_vec()));
        hdrs.insert("x-first-death-reason".into(), FieldValue::LongString(reason.as_bytes().to_vec()));
        hdrs.insert("x-first-death-exchange".into(), FieldValue::LongString(msg.exchange.as_bytes().to_vec()));
        let entry = by_vhost.entry(vhost).or_default();
        entry.0.push(idx);
        entry.1.push(PublishInput {
            exchange: dlx.to_string(),
            routing_key: rk,
            mandatory: false,
            props: msg.props,
            body: msg.body,
        });
    }
    for (vhost, (idxs, inputs)) in by_vhost {
        match publish_batch_sync(rt, &vhost, inputs, dlx_depth + 1) {
            Ok(t) => touched.extend(t),
            Err(_) => {
                for i in idxs {
                    ok_flags[i] = false;
                }
            }
        }
    }
    (ok_flags, touched)
}

/// Settle a batch of already-removed `UnackedItem`s using single-wave DLX + single-batch cursor sync.
pub(super) fn settle_items_batch(
    rt: &AmqpRuntime,
    settled: Vec<UnackedItem>,
    is_ack: bool,
    requeue: bool,
    force_sync_ack: bool,
) -> BTreeSet<(String, String)> {
    let mut touched = BTreeSet::new();
    if settled.is_empty() {
        return touched;
    }
    if !is_ack && requeue {
        let mut by_q: BTreeMap<(String, String), Vec<StoredMessage>> = BTreeMap::new();
        for item in settled.into_iter().rev() {
            touched.insert((item.vhost.clone(), item.queue.clone()));
            let mut m = item.msg;
            m.redelivered = true;
            by_q.entry((item.vhost, item.queue)).or_default().push(m);
        }
        for ((vh, qn), msgs) in by_q {
            let bucket = queue_bucket(rt, &vh, &qn);
            let mut qb = bucket.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for m in msgs {
                qb.msgs.push_front(m);
            }
        }
        return touched;
    }
    if is_ack {
        let mut ack_updates: BTreeMap<(String, String), Vec<u64>> = BTreeMap::new();
        for item in settled {
            touched.insert((item.vhost.clone(), item.queue.clone()));
            if let Some(off) = item.msg.log_offset {
                ack_updates.entry((item.vhost, item.queue)).or_default().push(off);
            }
        }
        if force_sync_ack {
            rt.fast_store.mark_acked_batch_sync(&rt.port, &ack_updates);
        } else {
            rt.fast_store.mark_acked_batch(&rt.port, &ack_updates);
        }
        return touched;
    }
    let qmetas: BTreeMap<(String, String), QueueMeta> = {
        let r = rt.routing.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut map = BTreeMap::new();
        for item in &settled {
            let key = (item.vhost.clone(), item.queue.clone());
            if let std::collections::btree_map::Entry::Vacant(e) = map.entry(key) {
                if let Some(qm) = r.queues.get(e.key()) {
                    e.insert(qm.clone());
                }
            }
        }
        map
    };
    let mut dlx_items: Vec<(String, QueueMeta, StoredMessage)> = Vec::new();
    let mut dlx_src: Vec<(String, String, Option<u64>)> = Vec::new();
    let mut ack_updates: BTreeMap<(String, String), Vec<u64>> = BTreeMap::new();
    for item in settled {
        let key = (item.vhost.clone(), item.queue.clone());
        touched.insert(key.clone());
        let off = item.msg.log_offset;
        if let Some(qm) = qmetas.get(&key) {
            if qm.dlx.is_some() {
                dlx_src.push((item.vhost.clone(), item.queue, off));
                dlx_items.push((item.vhost, qm.clone(), item.msg));
                continue;
            }
        }
        if let Some(off) = off {
            ack_updates.entry(key).or_default().push(off);
        }
    }
    if !dlx_items.is_empty() {
        let (ok_flags, dlx_touched) = dead_letter_batch(rt, dlx_items, "rejected", 0);
        touched.extend(dlx_touched);
        for ((vh, qn, off_opt), ok) in dlx_src.into_iter().zip(ok_flags) {
            if ok {
                if let Some(off) = off_opt {
                    ack_updates.entry((vh, qn)).or_default().push(off);
                }
            }
        }
    }
    rt.fast_store.mark_acked_batch_sync(&rt.port, &ack_updates);
    touched
}

/// Atomic single-wave `Tx.Commit`: validates all exchanges & tags up front, persists all
/// `tx_publishes` in ONE wave, applies all `tx_settles` in ONE batch, and dispatches once.
pub(super) fn tx_commit_fast(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
) -> Result<(), AmqpError> {
    let ch_arc = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
        .ok_or_else(|| chan_err(REPLY_NOT_FOUND, "channel closed", 90, 20))?;
    let (vhost, pubs, settles) = {
        let mut ch = ch_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !ch.tx_mode {
            return Err(chan_err(REPLY_PRECONDITION_FAILED, "channel not in tx mode", 90, 20));
        }
        validate_tx_commit(rt, &ch)?;
        (
            ch.vhost.clone(),
            std::mem::take(&mut ch.tx_publishes),
            std::mem::take(&mut ch.tx_settles),
        )
    };

    let mut touched = publish_batch_sync(rt, &vhost, pubs, 0)?;

    if !settles.is_empty() {
        let (mut ack_items, mut requeue_items, mut dlx_items) = (Vec::new(), Vec::new(), Vec::new());
        {
            let mut ch = ch_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for s in settles {
                let (tag, multiple, is_ack, requeue) = match s {
                    SettleOp::Ack { tag, multiple } => (tag, multiple, true, false),
                    SettleOp::Nack { tag, multiple, requeue } => (tag, multiple, false, requeue),
                };
                let tags: Vec<u64> = if multiple {
                    if tag == 0 {
                        ch.unacked.keys().copied().collect()
                    } else {
                        ch.unacked.keys().copied().filter(|&t| t <= tag).collect()
                    }
                } else {
                    vec![tag]
                };
                let popped: Vec<UnackedItem> =
                    tags.into_iter().filter_map(|t| ch.unacked.remove(&t)).collect();
                if is_ack {
                    ack_items.extend(popped);
                } else if requeue {
                    requeue_items.extend(popped);
                } else {
                    dlx_items.extend(popped);
                }
            }
        }
        touched.extend(settle_items_batch(rt, requeue_items, false, true, false));
        touched.extend(settle_items_batch(rt, dlx_items, false, false, true));
        touched.extend(settle_items_batch(rt, ack_items, true, false, true));
    }

    rt.fast_store.flush_all_sync();
    for (vh, qn) in touched {
        dispatch_queue(rt, &vh, &qn);
    }
    Ok(())
}
