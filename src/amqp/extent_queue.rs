//! Cluster AMQP 0-9-1 persistent queue backed by Extent Store + ORkv Meta Plane (`22-4`).
//!
//! - Persistent `Basic.Publish` writes 3-replica Extent Store segments (`SyncMode::Full`
//!   `fdatasync`, `RPO=0` publisher confirms), bypassing KV payload compaction.
//! - Compact `AckRangeSet` cursors & queue segment descriptors persist in ORkv Meta Plane
//!   (`CF_SYS` `q/` & `qc/`).
//! - Once every delivery in a sealed segment is acknowledged (`seg.end_offset <= head_offset`),
//!   the segment is deleted from Meta in O(1) and asynchronously unlinked across all replicas.

use std::sync::{Arc, Mutex};

use crate::amqp::broker_store::StoredMessage;
use crate::amqp::fast_codec::{decode_stored_message, encode_stored_message};
use crate::amqp::fast_store_cursor::AckRangeSet;
use crate::extent::gc::{drain_orphan_gc_queue, GcReclaimStats};
use crate::amqp::broker_store::QueueCursor;
use crate::amqp::fast_store::to_extent_cursor_meta;
use crate::extent::log_bridge::{
    seal_active_segment_for_purge,
    append_batch, fence_and_promote_leader, fetch_range, log_bounds_snapshot, open_segmented_log,
    truncate_before, ExtentSegmentedLog, WaveAppendItem,
};
use crate::extent::write_coalesce::ExtentLogCoalescer;
use crate::extent::meta_plane::{
    delete_amqp_queue_seg_and_enqueue_gc, get_amqp_cursor, list_amqp_queue_segs, now_ms,
    put_amqp_cursor, put_amqp_queue_seg, ExtentMetaPlane,
};
use crate::extent::meta_schema::{AmqpQueueCursorMeta, AmqpQueueSegMeta, LogSegmentMeta};
use crate::extent::placement::PlacementRegistry;
use crate::extent::repl_client::ReplicatedExtentCluster;
use crate::extent::types::{ExtentError, ExtentResult};

struct QueueAckState {
    head_offset: u64,
    acked: AckRangeSet,
}

/// Outcome of batch-acking one or more AMQP delivery offsets.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AmqpAckOutcome {
    pub head_offset: u64,
    pub head_advanced: bool,
    pub reclaimed_segments: usize,
    pub unlinked_replicas: usize,
}

/// Clustered AMQP persistent queue backed by Extent Store + ORkv Meta Plane.
pub struct AmqpExtentQueue {
    pub vhost: String,
    pub queue: String,
    pub log: ExtentSegmentedLog,
    pub coalescer: Arc<ExtentLogCoalescer>,
    ack: Mutex<QueueAckState>,
}

fn seg_meta_from_amqp(a: &AmqpQueueSegMeta, epoch: u64) -> LogSegmentMeta {
    LogSegmentMeta {
        extent_id: a.extent_id,
        replicas: a.replicas.clone(),
        base_offset: a.first_delivery_id,
        end_offset: a.acked_up_to,
        min_ts: 0,
        max_ts: 0,
        sealed: a.sealed,
        epoch,
    }
}

fn amqp_meta_from_seg(s: &LogSegmentMeta) -> AmqpQueueSegMeta {
    AmqpQueueSegMeta {
        extent_id: s.extent_id,
        replicas: s.replicas.clone(),
        first_delivery_id: s.base_offset,
        acked_up_to: s.end_offset,
        sealed: s.sealed,
    }
}

/// Open (or cold-recover) a clustered AMQP persistent queue from ORkv Meta Plane + Extent Store.
#[allow(clippy::too_many_arguments)]
pub async fn open_amqp_extent_queue(
    vhost: impl Into<String>,
    queue: impl Into<String>,
    cluster: Arc<ReplicatedExtentCluster>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    replication_factor: usize,
    epoch: u64,
    segment_max_bytes: u64,
) -> ExtentResult<Arc<AmqpExtentQueue>> {
    let vhost = vhost.into();
    let queue = queue.into();
    let persisted_segs = list_amqp_queue_segs(&meta, &vhost, &queue)?;
    let log_segs: Vec<LogSegmentMeta> = persisted_segs
        .iter()
        .map(|s| seg_meta_from_amqp(s, epoch))
        .collect();
    let log = open_segmented_log(
        format!("amqp:{vhost}:{queue}"),
        cluster,
        Arc::clone(&meta),
        registry,
        replication_factor,
        epoch,
        segment_max_bytes,
        log_segs.clone(),
    );
    if !log_segs.is_empty() {
        let _ = fence_and_promote_leader(&log, epoch, log_segs).await?;
    }
    let cursor = get_amqp_cursor(&meta, &vhost, &queue)?;
    let (head_offset, acked) = match cursor {
        Some(c) => {
            let mut set = AckRangeSet::default();
            for (lo, hi) in c.acked_ranges {
                if hi >= c.head_offset {
                    set.insert_range(lo.max(c.head_offset), hi);
                }
            }
            (c.head_offset, set)
        }
        None => {
            let (start, _, _, _) = log_bounds_snapshot(&log);
            (start, AckRangeSet::default())
        }
    };
    Ok(Arc::new(AmqpExtentQueue {
        vhost,
        queue,
        log,
        coalescer: Arc::new(ExtentLogCoalescer::new()),
        ack: Mutex::new(QueueAckState { head_offset, acked }),
    }))
}

/// Publish one persistent AMQP message to 3-replica Extent Store (`RPO=0` publisher confirm).
pub async fn amqp_extent_publish(
    q: &AmqpExtentQueue,
    msg: &StoredMessage,
) -> ExtentResult<u64> {
    let encoded = encode_stored_message(msg).map_err(ExtentError::Protocol)?;
    let ts = msg.enqueued_ms as i64;
    let res = append_batch(&q.log, 1, ts, ts, &encoded, |seg| {
        let am = amqp_meta_from_seg(seg);
        put_amqp_queue_seg(&q.log.meta, &q.vhost, &q.queue, seg.base_offset, &am)
    })
    .await?;
    Ok(res.base_offset)
}

/// Consume up to `max_count` unacknowledged messages straight from Extent Store replicas.
pub async fn amqp_extent_consume_unacked(
    q: &AmqpExtentQueue,
    max_count: usize,
    max_bytes: usize,
) -> ExtentResult<Vec<(u64, StoredMessage)>> {
    let head = {
        let st = q.ack.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.head_offset
    };
    let fetched = fetch_range(&q.log, head, max_bytes.max(1)).await?;
    let mut out = Vec::with_capacity(max_count.min(fetched.batches.len()));
    for b in fetched.batches {
        if out.len() >= max_count {
            break;
        }
        let already_acked = {
            let st = q.ack.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            b.base_offset < st.head_offset || st.acked.contains(b.base_offset)
        };
        if already_acked {
            continue;
        }
        let mut msg = decode_stored_message(&b.payload).map_err(ExtentError::Protocol)?;
        msg.log_offset = Some(b.base_offset);
        out.push((b.base_offset, msg));
    }
    Ok(out)
}

/// Acknowledge delivery offsets, compact `AckRangeSet` into ORkv Meta Plane, and O(1) reclaim
/// any sealed Extent segments whose deliveries are 100% acknowledged (`end_offset <= head_offset`).
pub async fn amqp_extent_ack_batch(
    q: &AmqpExtentQueue,
    offsets: &[u64],
) -> ExtentResult<AmqpAckOutcome> {
    let (head_offset, head_advanced, cursor_meta) = {
        let mut st = q.ack.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for &off in offsets {
            if off >= st.head_offset {
                st.acked.insert(off);
            }
        }
        let mut head = st.head_offset;
        let adv = st.acked.advance_head(&mut head);
        st.head_offset = head;
        let cur = st.acked.to_cursor(st.head_offset);
        let cm = AmqpQueueCursorMeta {
            head_offset: st.head_offset,
            acked_ranges: cur.acked_ranges,
            updated_ms: now_ms(),
        };
        (st.head_offset, adv, cm)
    };
    put_amqp_cursor(&q.log.meta, &q.vhost, &q.queue, &cursor_meta)?;

    let mut reclaimed_segments = 0usize;
    let mut unlinked_replicas = 0usize;
    if head_advanced {
        let vhost = q.vhost.clone();
        let queue = q.queue.clone();
        let meta_c = Arc::clone(&q.log.meta);
        let (_, _, epoch, _) = log_bounds_snapshot(&q.log);
        let rep = truncate_before(&q.log, head_offset, move |seg| {
            let am = amqp_meta_from_seg(seg);
            delete_amqp_queue_seg_and_enqueue_gc(&meta_c, &vhost, &queue, seg.base_offset, &am, epoch)
        })
        .await?;
        reclaimed_segments = rep.deleted_segments;
        if reclaimed_segments > 0 {
            let gc: GcReclaimStats = drain_orphan_gc_queue(&q.log.meta, &q.log.cluster).await?;
            unlinked_replicas = gc.replicas_unlinked;
        }
    }
    Ok(AmqpAckOutcome { head_offset, head_advanced, reclaimed_segments, unlinked_replicas })
}

pub fn amqp_extent_cursor_snapshot(q: &AmqpExtentQueue) -> (u64, usize, usize) {
    let st = q.ack.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_, _, _, segs) = log_bounds_snapshot(&q.log);
    (st.head_offset, st.acked.interval_count(), segs)
}

/// High-throughput wave-coalesced persistent publish (`24-1`, `30-2`, `RPO=0`).
pub async fn amqp_extent_publish_coalesced(
    q: &AmqpExtentQueue,
    msg: &StoredMessage,
) -> ExtentResult<u64> {
    let encoded = encode_stored_message(msg).map_err(ExtentError::Protocol)?;
    amqp_extent_publish_encoded_coalesced(q, msg.enqueued_ms as i64, encoded).await
}

/// Zero-copy wave-coalesced publish for an already-encoded AMQP message (`30-2`, `RPO=0`).
pub async fn amqp_extent_publish_encoded_coalesced(
    q: &AmqpExtentQueue,
    ts_ms: i64,
    encoded: Vec<u8>,
) -> ExtentResult<u64> {
    let item = WaveAppendItem { record_count: 1, ts_min: ts_ms, ts_max: ts_ms, payload: encoded };
    let res = q
        .coalescer
        .submit(&q.log, item, |_, _, _| {}, |seg| {
            let am = amqp_meta_from_seg(seg);
            put_amqp_queue_seg(&q.log.meta, &q.vhost, &q.queue, seg.base_offset, &am)
        })
        .await?;
    Ok(res.base_offset)
}

/// Coalesced batch publish for multiple `StoredMessage` items (`30-2`, `1x fdatasync`, `RPO=0`).
pub async fn amqp_extent_publish_batch_coalesced(
    q: &AmqpExtentQueue,
    msgs: &[StoredMessage],
) -> ExtentResult<Vec<u64>> {
    if msgs.is_empty() {
        return Ok(Vec::new());
    }
    let mut wave = Vec::with_capacity(msgs.len());
    for msg in msgs {
        let encoded = encode_stored_message(msg).map_err(ExtentError::Protocol)?;
        let ts = msg.enqueued_ms as i64;
        wave.push(WaveAppendItem { record_count: 1, ts_min: ts, ts_max: ts, payload: encoded });
    }
    let outs = q
        .coalescer
        .submit_batch(&q.log, wave, |_, _, _| {}, |seg| {
            let am = amqp_meta_from_seg(seg);
            put_amqp_queue_seg(&q.log.meta, &q.vhost, &q.queue, seg.base_offset, &am)
        })
        .await?;
    Ok(outs.into_iter().map(|r| r.base_offset).collect())
}

/// Append a batch of pre-encoded AMQP messages through `ExtentLogCoalescer` (`1x fdatasync`, `RPO=0`).
pub async fn amqp_extent_publish_encoded_batch(
    q: &AmqpExtentQueue,
    items: Vec<(i64, Vec<u8>)>,
) -> ExtentResult<u64> {
    if items.is_empty() {
        return Ok(log_bounds_snapshot(&q.log).1);
    }
    let wave: Vec<WaveAppendItem> = items
        .into_iter()
        .map(|(ts, payload)| WaveAppendItem { record_count: 1, ts_min: ts, ts_max: ts, payload })
        .collect();
    let outs = q
        .coalescer
        .submit_batch(&q.log, wave, |_, _, _| {}, |seg| {
            let am = amqp_meta_from_seg(seg);
            put_amqp_queue_seg(&q.log.meta, &q.vhost, &q.queue, seg.base_offset, &am)
        })
        .await?;
    Ok(outs.first().map(|r| r.base_offset).unwrap_or(0))
}

/// Sync a compacted `QueueCursor` to ORkv Meta Plane & O(1) reclaim sealed Extent segments (`26-2`).
pub async fn amqp_extent_sync_cursor(
    q: &AmqpExtentQueue,
    cur: &QueueCursor,
    adv_head: Option<u64>,
) -> ExtentResult<()> {
    {
        let mut st = q.ack.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.head_offset = st.head_offset.max(cur.head_offset);
        st.acked = AckRangeSet::from_cursor(cur);
    }
    let cm = to_extent_cursor_meta(cur, now_ms());
    put_amqp_cursor(&q.log.meta, &q.vhost, &q.queue, &cm)?;
    if let Some(head) = adv_head {
        let vhost = q.vhost.clone();
        let queue = q.queue.clone();
        let meta_c = Arc::clone(&q.log.meta);
        let (_, _, epoch, _) = log_bounds_snapshot(&q.log);
        let rep = truncate_before(&q.log, head, move |seg| {
            let am = amqp_meta_from_seg(seg);
            delete_amqp_queue_seg_and_enqueue_gc(&meta_c, &vhost, &queue, seg.base_offset, &am, epoch)
        })
        .await?;
        if rep.deleted_segments > 0 {
            let _ = drain_orphan_gc_queue(&q.log.meta, &q.log.cluster).await?;
        }
    }
    Ok(())
}

/// Purge all Extent segments up to current HWM and reset cursor (`26-2`).
pub async fn amqp_extent_purge_all(q: &AmqpExtentQueue) -> ExtentResult<()> {
    let _ = seal_active_segment_for_purge(&q.log).await;
    let (_, hwm, epoch, _) = log_bounds_snapshot(&q.log);
    {
        let mut st = q.ack.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.head_offset = hwm;
        st.acked = AckRangeSet::default();
    }
    let cm = AmqpQueueCursorMeta { head_offset: hwm, acked_ranges: Vec::new(), updated_ms: now_ms() };
    put_amqp_cursor(&q.log.meta, &q.vhost, &q.queue, &cm)?;
    let vhost = q.vhost.clone();
    let queue = q.queue.clone();
    let meta_c = Arc::clone(&q.log.meta);
    let rep = truncate_before(&q.log, hwm, move |seg| {
        let am = amqp_meta_from_seg(seg);
        delete_amqp_queue_seg_and_enqueue_gc(&meta_c, &vhost, &queue, seg.base_offset, &am, epoch)
    })
    .await?;
    if rep.deleted_segments > 0 {
        let _ = drain_orphan_gc_queue(&q.log.meta, &q.log.cluster).await?;
    }
    Ok(())
}
