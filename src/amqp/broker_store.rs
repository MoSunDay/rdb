//! Persistent AMQP queue log & ack-cursor store backed by `StoragePort::LogPort` (04-4).

use serde::{Deserialize, Serialize};

use super::codec::BasicProperties;
use crate::storage_port::keyspace::CF_MQ_META;
use crate::storage_port::multimodel::{
    log_append, log_bounds, log_fetch, log_truncate_before, mq_meta_delete, mq_meta_get,
    mq_meta_put, mq_meta_scan,
};
use crate::storage_port::kv_write_batch;
use crate::storage_port::types::{batch_put, new_batch};
use crate::storage_port::types::LogAppendInput;
use crate::storage_port::StoragePort;

const CURSOR_NS: &str = "amqp_q_cursor";

/// One queued AMQP message (stored in-memory and optionally persisted to `LogPort`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredMessage {
    pub log_offset: Option<u64>,
    pub exchange: String,
    pub routing_key: String,
    pub props: BasicProperties,
    pub body: Vec<u8>,
    pub redelivered: bool,
    pub enqueued_ms: u64,
    pub expires_ms: Option<u64>,
}

/// Durable consumption progress for one persistent AMQP queue.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueCursor {
    pub head_offset: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acked_offsets: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acked_ranges: Vec<(u64, u64)>,
}

pub fn log_topic(vhost: &str, queue: &str) -> String {
    format!("amqp:{vhost}:{queue}")
}

fn cursor_key(vhost: &str, queue: &str) -> Vec<u8> {
    format!("{vhost}\0{queue}").into_bytes()
}

pub fn load_cursor(port: &StoragePort, vhost: &str, queue: &str) -> QueueCursor {
    mq_meta_get(port, CURSOR_NS, &cursor_key(vhost, queue))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

pub fn save_cursor(port: &StoragePort, vhost: &str, queue: &str, cursor: &QueueCursor) {
    if let Ok(raw) = serde_json::to_vec(cursor) {
        let _ = mq_meta_put(port, CURSOR_NS, &cursor_key(vhost, queue), &raw);
    }
}

/// Persist one or more queue cursors atomically in ONE `CF_MQ_META` `WriteBatch` (`1x fdatasync`, `RPO=0`).
pub fn save_cursors_batch(port: &StoragePort, cursors: &[(String, String, QueueCursor)]) {
    if cursors.is_empty() {
        return;
    }
    if cursors.len() == 1 {
        let (vh, qn, cur) = &cursors[0];
        save_cursor(port, vh, qn, cur);
        return;
    }
    let mut wb = new_batch();
    let ns_prefix = format!("{CURSOR_NS}/");
    for (vh, qn, cur) in cursors {
        if let Ok(raw) = serde_json::to_vec(cur) {
            let ck = cursor_key(vh, qn);
            let mut full = Vec::with_capacity(ns_prefix.len() + ck.len());
            full.extend_from_slice(ns_prefix.as_bytes());
            full.extend_from_slice(&ck);
            batch_put(&mut wb, CF_MQ_META, full, raw);
        }
    }
    let _ = kv_write_batch(port, wb);
}

/// Append one persistent message to `StoragePort::LogPort` and return its physical offset.
pub fn persist_message(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    msg: &StoredMessage,
) -> Result<u64, String> {
    if let Some(res) = super::extent_bridge::try_extent_persist_one(port, vhost, queue, msg) {
        return res;
    }
    let payload = super::fast_codec::encode_stored_message(msg)?;
    let input = LogAppendInput {
        ts_ms: msg.enqueued_ms as i64,
        flags: 0,
        key: msg.routing_key.as_bytes().to_vec(),
        value: payload,
        headers: Vec::new(),
    };
    log_append(port, &log_topic(vhost, queue), 0, &[input]).map_err(|e| e.to_string())
}

/// Mark a persisted message offset acknowledged and truncate any contiguous acked prefix.
pub fn mark_acked(port: &StoragePort, vhost: &str, queue: &str, offset: u64) {
    let loaded = load_cursor(port, vhost, queue);
    let mut head = loaded.head_offset;
    if offset < head {
        return;
    }
    let mut set = super::fast_store_cursor::AckRangeSet::from_cursor(&loaded);
    set.insert(offset);
    let advanced = set.advance_head(&mut head);
    let next_cur = set.to_cursor(head);
    save_cursor(port, vhost, queue, &next_cur);
    if advanced {
        let _ = log_truncate_before(port, &log_topic(vhost, queue), 0, head);
    }
}

/// Purge all persisted records of a queue by truncating `LogPort` to `next_offset`.
pub fn purge_queue_log(port: &StoragePort, vhost: &str, queue: &str) {
    if super::extent_bridge::try_extent_purge_queue(port, vhost, queue) {
        return;
    }
    let topic = log_topic(vhost, queue);
    if let Ok(b) = log_bounds(port, &topic, 0) {
        let cur = QueueCursor {
            head_offset: b.next_offset,
            acked_offsets: Vec::new(),
            acked_ranges: Vec::new(),
        };
        save_cursor(port, vhost, queue, &cur);
        let _ = log_truncate_before(port, &topic, 0, b.next_offset);
    }
}

/// Delete queue cursor & truncate its `LogPort` entries (`Queue.Delete`).
pub fn delete_queue_log(port: &StoragePort, vhost: &str, queue: &str) {
    purge_queue_log(port, vhost, queue);
    let _ = mq_meta_delete(port, CURSOR_NS, &cursor_key(vhost, queue));
}

/// Recover all surviving unacked persistent messages for `(vhost, queue)` on restart.
pub fn recover_queue_messages(port: &StoragePort, vhost: &str, queue: &str) -> Vec<StoredMessage> {
    if let Some(msgs) = super::extent_bridge::try_extent_recover_queue(port, vhost, queue) {
        return msgs;
    }
    let topic = log_topic(vhost, queue);
    let cur = load_cursor(port, vhost, queue);
    let acked = super::fast_store_cursor::AckRangeSet::from_cursor(&cur);
    let Ok(bounds) = log_bounds(port, &topic, 0) else {
        return Vec::new();
    };
    let mut start = cur.head_offset.max(bounds.earliest_offset);
    let mut out = Vec::new();
    while start < bounds.next_offset {
        let Ok(batch) = log_fetch(port, &topic, 0, start, 512) else {
            break;
        };
        if batch.is_empty() {
            break;
        }
        for rec in batch {
            start = rec.offset.saturating_add(1);
            if acked.contains(rec.offset) {
                continue;
            }
            if let Ok(mut msg) = super::fast_codec::decode_stored_message(&rec.value) {
                msg.log_offset = Some(rec.offset);
                out.push(msg);
            }
        }
    }
    out
}

pub fn clear_all_cursors(port: &StoragePort) {
    if let Ok(rows) = mq_meta_scan(port, CURSOR_NS) {
        for (k, _) in rows {
            let _ = mq_meta_delete(port, CURSOR_NS, &k);
        }
    }
}
