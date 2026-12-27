//! Runtime bridge connecting live AMQP 0-9-1 & `AmqpFastStore` to `ExtentRuntime` (`26-2`, `30-2`).
//! Provides native async entrypoints (`try_extent_persist_one_async`, `try_extent_publish_encoded_batch_async`)
//! bypassing `run_extent_sync` / `block_in_place` plus zero-alloc nested `DashMap` queue lookup.

use std::sync::Arc;

use tokio::task::JoinSet;

use crate::extent::runtime::{run_extent_sync, ExtentRuntime};
use crate::state::lookup_extent_runtime_for_port;
use crate::storage_port::StoragePort;

use super::broker_store::{QueueCursor, StoredMessage};
use super::extent_queue::{
    amqp_extent_consume_unacked, amqp_extent_publish_coalesced, amqp_extent_publish_encoded_batch,
    amqp_extent_purge_all, amqp_extent_sync_cursor, open_amqp_extent_queue, AmqpExtentQueue,
};

#[inline]
fn peek_amqp_queue(ert: &ExtentRuntime, vhost: &str, queue: &str) -> Option<Arc<AmqpExtentQueue>> {
    ert.amqp_queues.get(vhost).and_then(|qs| qs.get(queue).map(|e| Arc::clone(e.value())))
}

fn cache_amqp_queue(ert: &ExtentRuntime, vhost: &str, queue: &str, opened: Arc<AmqpExtentQueue>) -> Arc<AmqpExtentQueue> {
    let qs = ert.amqp_queues.entry(vhost.to_string()).or_default();
    let entry = qs.entry(queue.to_string()).or_insert_with(|| Arc::clone(&opened));
    Arc::clone(entry.value())
}

/// Zero-alloc cached lookup or native async open of one `AmqpExtentQueue` (`30-2`).
pub async fn get_or_open_amqp_queue_async(
    ert: &ExtentRuntime,
    vhost: &str,
    queue: &str,
) -> Result<Arc<AmqpExtentQueue>, String> {
    if let Some(hit) = peek_amqp_queue(ert, vhost, queue) {
        return Ok(hit);
    }
    let opened = open_amqp_extent_queue(
        vhost.to_string(), queue.to_string(), Arc::clone(&ert.cluster), Arc::clone(&ert.meta),
        Arc::clone(&ert.placement), ert.replication_factor, 1, ert.cluster.cfg.segment_max_bytes,
    )
    .await
    .map_err(|e| format!("open amqp extent queue failed: {e}"))?;
    Ok(cache_amqp_queue(ert, vhost, queue, opened))
}

fn get_or_open_amqp_queue(ert: &ExtentRuntime, vhost: &str, queue: &str) -> Result<Arc<AmqpExtentQueue>, String> {
    if let Some(hit) = peek_amqp_queue(ert, vhost, queue) {
        return Ok(hit);
    }
    run_extent_sync(ert, get_or_open_amqp_queue_async(ert, vhost, queue))
}

/// Native async 3-replica `AmqpExtentQueue` publish (`30-2`, zero `run_extent_sync` hop).
pub async fn try_extent_persist_one_async(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    msg: &StoredMessage,
) -> Option<Result<u64, String>> {
    let ert = lookup_extent_runtime_for_port(port)?;
    let q = match get_or_open_amqp_queue_async(&ert, vhost, queue).await {
        Ok(q) => q,
        Err(e) => return Some(Err(e)),
    };
    Some(amqp_extent_publish_coalesced(&q, msg).await.map_err(|e| format!("amqp extent publish failed: {e}")))
}

/// Native async 3-replica `AmqpExtentQueue` encoded-batch publish (`30-2`, `1x fdatasync`, `RPO=0`).
pub async fn try_extent_publish_encoded_batch_async(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    items: Vec<(i64, Vec<u8>)>,
) -> Option<Result<u64, String>> {
    let ert = lookup_extent_runtime_for_port(port)?;
    let q = match get_or_open_amqp_queue_async(&ert, vhost, queue).await {
        Ok(q) => q,
        Err(e) => return Some(Err(e)),
    };
    Some(amqp_extent_publish_encoded_batch(&q, items).await.map_err(|e| format!("amqp extent batch publish failed: {e}")))
}

/// Native async cursor sync & O(1) sealed-segment reclaim (`30-2`).
pub async fn try_extent_sync_cursor_async(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    cursor: &QueueCursor,
    adv_head: Option<u64>,
) -> bool {
    let Some(ert) = lookup_extent_runtime_for_port(port) else { return false };
    if let Ok(q) = get_or_open_amqp_queue_async(&ert, vhost, queue).await {
        let _ = amqp_extent_sync_cursor(&q, cursor, adv_head).await;
    }
    true
}

/// Persist one AMQP message onto 3-replica `AmqpExtentQueue` from sync context.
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
    Some(run_extent_sync(&ert, amqp_extent_publish_coalesced(&q, msg)).map_err(|e| format!("amqp extent publish failed: {e}")))
}

/// Persist one coalesced `AmqpFastStore` wave onto 3-replica `AmqpExtentQueue` (`1x fdatasync`).
pub fn try_extent_publish_encoded_batch(
    port: &StoragePort,
    vhost: &str,
    queue: &str,
    items: Vec<(i64, Vec<u8>)>,
) -> Option<Result<u64, String>> {
    let ert = lookup_extent_runtime_for_port(port)?;
    Some(try_extent_publish_encoded_batch_on_rt(&ert, vhost, queue, items))
}

/// Persist one encoded batch directly against a resolved `ExtentRuntime` (0 double lookup).
pub fn try_extent_publish_encoded_batch_on_rt(
    ert: &ExtentRuntime,
    vhost: &str,
    queue: &str,
    items: Vec<(i64, Vec<u8>)>,
) -> Result<u64, String> {
    let q = get_or_open_amqp_queue(ert, vhost, queue)?;
    run_extent_sync(ert, amqp_extent_publish_encoded_batch(&q, items))
        .map_err(|e| format!("amqp extent batch publish failed: {e}"))
}

/// `(vhost, queue, encoded_items)` batch descriptor for multi-queue Extent flushes.
pub type ExtentQueueBatch = (String, String, Vec<(i64, Vec<u8>)>);

/// Persist multi-queue `AmqpFastStore` wave concurrently inside ONE `run_extent_sync` (`30-2`).
pub fn try_extent_publish_multi_queue_on_rt(
    ert: &Arc<ExtentRuntime>,
    batches: Vec<ExtentQueueBatch>,
) -> Vec<Result<u64, String>> {
    if batches.len() <= 1 {
        return batches
            .into_iter()
            .map(|(vh, qn, items)| try_extent_publish_encoded_batch_on_rt(ert, &vh, &qn, items))
            .collect();
    }
    let count = batches.len();
    let ert_c = Arc::clone(ert);
    run_extent_sync(ert, async move {
        let mut set = JoinSet::new();
        for (idx, (vh, qn, items)) in batches.into_iter().enumerate() {
            let rt_i = Arc::clone(&ert_c);
            set.spawn(async move {
                let res = match get_or_open_amqp_queue_async(&rt_i, &vh, &qn).await {
                    Ok(q) => amqp_extent_publish_encoded_batch(&q, items)
                        .await
                        .map_err(|e| format!("amqp extent batch publish failed: {e}")),
                    Err(e) => Err(e),
                };
                (idx, res)
            });
        }
        let mut out: Vec<Result<u64, String>> =
            (0..count).map(|_| Err("amqp extent multi-queue task cancelled".to_string())).collect();
        while let Some(Ok((idx, res))) = set.join_next().await {
            if let Some(slot) = out.get_mut(idx) { *slot = res; }
        }
        out
    })
}

/// Recover all unacknowledged durable messages from `AmqpExtentQueue` on boot/failover.
pub fn try_extent_recover_queue(port: &StoragePort, vhost: &str, queue: &str) -> Option<Vec<StoredMessage>> {
    let ert = lookup_extent_runtime_for_port(port)?;
    let q = match get_or_open_amqp_queue(&ert, vhost, queue) {
        Ok(q) => q,
        Err(_) => return Some(Vec::new()),
    };
    let mut out = Vec::new();
    if let Ok(items) = run_extent_sync(&ert, amqp_extent_consume_unacked(&q, 100_000, 64 * 1024 * 1024)) {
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
    let Some(ert) = lookup_extent_runtime_for_port(port) else { return false };
    if let Ok(q) = get_or_open_amqp_queue(&ert, vhost, queue) {
        let _ = run_extent_sync(&ert, amqp_extent_sync_cursor(&q, cursor, adv_head));
    }
    true
}

/// Persist multiple AMQP ack cursors into ORkv Meta Plane concurrently inside ONE `run_extent_sync` (`33-2`).
pub fn try_extent_sync_cursors_batch(
    port: &StoragePort,
    updates: &[(String, String, QueueCursor, Option<u64>)],
) -> bool {
    let Some(ert) = lookup_extent_runtime_for_port(port) else { return false };
    if updates.is_empty() {
        return true;
    }
    if updates.len() == 1 {
        let (vh, qn, cur, adv) = &updates[0];
        if let Ok(q) = get_or_open_amqp_queue(&ert, vh, qn) {
            let _ = run_extent_sync(&ert, amqp_extent_sync_cursor(&q, cur, *adv));
        }
        return true;
    }
    let owned: Vec<(String, String, QueueCursor, Option<u64>)> = updates.to_vec();
    let ert_c = Arc::clone(&ert);
    run_extent_sync(&ert, async move {
        let mut set = JoinSet::new();
        for (vh, qn, cur, adv) in owned {
            let rt_i = Arc::clone(&ert_c);
            set.spawn(async move {
                if let Ok(q) = get_or_open_amqp_queue_async(&rt_i, &vh, &qn).await {
                    let _ = amqp_extent_sync_cursor(&q, &cur, adv).await;
                }
            });
        }
        while set.join_next().await.is_some() {}
    });
    true
}

/// Purge/reclaim all Extent segments for an AMQP queue if `ExtentRuntime` is attached.
pub fn try_extent_purge_queue(port: &StoragePort, vhost: &str, queue: &str) -> bool {
    let Some(ert) = lookup_extent_runtime_for_port(port) else { return false };
    if let Ok(q) = get_or_open_amqp_queue(&ert, vhost, queue) {
        let _ = run_extent_sync(&ert, amqp_extent_purge_all(&q));
    }
    true
}
