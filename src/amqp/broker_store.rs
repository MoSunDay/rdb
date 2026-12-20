//! Persistent AMQP queue log & ack-cursor store backed by `StoragePort::LogPort` (04-4).

use serde::{Deserialize, Serialize};

use super::codec::BasicProperties;
use crate::storage_port::multimodel::{
    log_append, log_bounds, log_fetch, log_truncate_before, mq_meta_delete, mq_meta_get,
    mq_meta_put, mq_meta_scan,
};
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
    pub acked_offsets: Vec<u64>,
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

/// Append one persistent message to `StoragePort::LogPort` and return its physical offset.
pub fn persist_message(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    msg: &StoredMessage,
) -> Result<u64, String> {
    let payload = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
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
    let mut cur = load_cursor(port, vhost, queue);
    if offset < cur.head_offset {
        return;
    }
    if !cur.acked_offsets.contains(&offset) {
        cur.acked_offsets.push(offset);
        cur.acked_offsets.sort_unstable();
    }
    let mut advanced = false;
    while cur.acked_offsets.first().copied() == Some(cur.head_offset) {
        cur.acked_offsets.remove(0);
        cur.head_offset = cur.head_offset.saturating_add(1);
        advanced = true;
    }
    save_cursor(port, vhost, queue, &cur);
    if advanced {
        let _ = log_truncate_before(port, &log_topic(vhost, queue), 0, cur.head_offset);
    }
}

/// Purge all persisted records of a queue by truncating `LogPort` to `next_offset`.
pub fn purge_queue_log(port: &StoragePort, vhost: &str, queue: &str) {
    let topic = log_topic(vhost, queue);
    if let Ok(b) = log_bounds(port, &topic, 0) {
        let cur = QueueCursor {
            head_offset: b.next_offset,
            acked_offsets: Vec::new(),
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
    let topic = log_topic(vhost, queue);
    let cur = load_cursor(port, vhost, queue);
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
            if cur.acked_offsets.binary_search(&rec.offset).is_ok() {
                continue;
            }
            if let Ok(mut msg) = serde_json::from_slice::<StoredMessage>(&rec.value) {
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
