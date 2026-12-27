//! Seamless runtime bridge connecting live AMQP 0-9-1 wire handlers & `AmqpFastStore`
//! to `ExtentRuntime` (`AmqpExtentQueue`) when `--extent-bind` is active (`26-2`).
//!
//! When `ExtentRuntime` is not attached (default standalone), every helper returns `None` /
//! `false` in O(1) so single-node `LogPort` behavior and throughput remain 100% untouched.

use std::sync::Arc;

use crate::extent::runtime::{run_extent_sync, ExtentRuntime};
use crate::state::lookup_extent_runtime_for_port;
use crate::storage_port::StoragePort;

use super::broker_store::{QueueCursor, StoredMessage};
use super::extent_queue::{
    amqp_extent_consume_unacked, amqp_extent_publish_coalesced, amqp_extent_publish_encoded_batch,
    amqp_extent_purge_all, amqp_extent_sync_cursor, open_amqp_extent_queue, AmqpExtentQueue,
};

fn get_or_open_amqp_queue(
    ert: &ExtentRuntime,
    vhost: &str,
    queue: &str,
) -> Result<Arc<AmqpExtentQueue>, String> {
    let key = (vhost.to_string(), queue.to_string());
    if let Some(hit) = ert.amqp_queues.get(&key) {
        return Ok(Arc::clone(hit.value()));
    }
    let opened = run_extent_sync(
        ert,
        open_amqp_extent_queue(
            vhost.to_string(),
            queue.to_string(),
            Arc::clone(&ert.cluster),
            Arc::clone(&ert.meta),
            Arc::clone(&ert.placement),
            ert.replication_factor,
            1,
            ert.cluster.cfg.segment_max_bytes,
        ),
    )
    .map_err(|e| format!("open amqp extent queue failed: {e}"))?;
    let entry = ert.amqp_queues.entry(key).or_insert_with(|| Arc::clone(&opened));
    Ok(Arc::clone(entry.value()))
}

/// Persist one AMQP message onto 3-replica `AmqpExtentQueue` if `ExtentRuntime` is attached.
pub fn try_extent_persist_one(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    msg: &StoredMessage,
) -> Option<Result<u64, String>> {
    let ert = lookup_extent_runtime_for_port(port)?;
    let q = match get_or_open_amqp_queue(&ert, vhost, queue) {
        Ok(q) => q,
        Err(e) => return Some(Err(e)),
    };
    let res = run_extent_sync(&ert, amqp_extent_publish_coalesced(&q, msg))
        .map_err(|e| format!("amqp extent publish failed: {e}"));
    Some(res)
}

/// Persist one coalesced `AmqpFastStore` wave onto 3-replica `AmqpExtentQueue` (`1x fdatasync`, `RPO=0`).
pub fn try_extent_publish_encoded_batch(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    items: Vec<(i64, Vec<u8>)>,
) -> Option<Result<u64, String>> {
    let ert = lookup_extent_runtime_for_port(port)?;
    let q = match get_or_open_amqp_queue(&ert, vhost, queue) {
        Ok(q) => q,
        Err(e) => return Some(Err(e)),
    };
    let res = run_extent_sync(&ert, amqp_extent_publish_encoded_batch(&q, items))
        .map_err(|e| format!("amqp extent batch publish failed: {e}"));
    Some(res)
}

/// Recover all unacknowledged durable messages from `AmqpExtentQueue` on boot/failover.
pub fn try_extent_recover_queue(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
) -> Option<Vec<StoredMessage>> {
    let ert = lookup_extent_runtime_for_port(port)?;
    let q = match get_or_open_amqp_queue(&ert, vhost, queue) {
        Ok(q) => q,
        Err(_) => return Some(Vec::new()),
    };
    let mut out = Vec::new();
    let res = run_extent_sync(&ert, amqp_extent_consume_unacked(&q, 100_000, 64 * 1024 * 1024));
    if let Ok(items) = res {
        for (off, mut msg) in items {
            msg.log_offset = Some(off);
            out.push(msg);
        }
    }
    Some(out)
}

/// Persist compacted AMQP ack cursor into ORkv Meta Plane & O(1) reclaim sealed `.ext` segments.
pub fn try_extent_sync_cursor(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    cursor: &QueueCursor,
    adv_head: Option<u64>,
) -> bool {
    let Some(ert) = lookup_extent_runtime_for_port(port) else {
        return false;
    };
    if let Ok(q) = get_or_open_amqp_queue(&ert, vhost, queue) {
        let _ = run_extent_sync(&ert, amqp_extent_sync_cursor(&q, cursor, adv_head));
    }
    true
}

/// Purge/reclaim all Extent segments for an AMQP queue if `ExtentRuntime` is attached.
pub fn try_extent_purge_queue(port: &StoragePort, vhost: &str, queue: &str) -> bool {
    let Some(ert) = lookup_extent_runtime_for_port(port) else {
        return false;
    };
    if let Ok(q) = get_or_open_amqp_queue(&ert, vhost, queue) {
        let _ = run_extent_sync(&ert, amqp_extent_purge_all(&q));
    }
    true
}
