//! ORkv Meta Plane atomic CRUD, CAS versioning, ordered `ListObjectsV2`, and Extent ledger (`22-2`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::storage_port::types::{batch_delete, batch_put, new_batch};
use crate::storage_port::{self, StoragePort};

use super::meta_coalesce::MetaWriteCoalescer;
use super::meta_schema::{
    amqp_cursor_key, amqp_qseg_key, amqp_queue_prefix, extent_ledger_key, extent_ledger_prefix,
    gc_queue_key, gc_queue_prefix, kafka_cg_key, kafka_part_prefix, kafka_pe_key,
    kafka_pe_part_key, kafka_seg_key, snapshot_key, snapshot_prefix, AmqpQueueCursorMeta,
    AmqpQueueSegMeta, ConsumerGroupOffsetMeta, ExtentMeta, GcQueueEntry, LogSegmentMeta,
    ProducerStateMeta, SnapshotManifest, META_CF,
};
use super::types::{ExtentError, ExtentId, ExtentResult};

/// Shared handle to the ORkv-backed Extent Meta Plane.
pub struct ExtentMetaPlane {
    pub port: Arc<StoragePort>,
    pub(crate) ledger_mu: Mutex<()>,
    pub(crate) coalescer: Arc<MetaWriteCoalescer>,
    next_extent_id: AtomicU64,
    next_version_id: AtomicU64,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn enc<T: Serialize>(v: &T) -> ExtentResult<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| ExtentError::Protocol(format!("meta encode: {e}")))
}

fn dec<T: DeserializeOwned>(raw: &[u8]) -> ExtentResult<T> {
    serde_json::from_slice(raw).map_err(|e| ExtentError::Protocol(format!("meta decode: {e}")))
}

fn map_port(e: crate::storage_port::types::PortError) -> ExtentError {
    ExtentError::Io(e.to_string())
}

/// Open an [`ExtentMetaPlane`] backed by `port`, hydrating monotonic `ExtentId` allocator.
/// When `node_id > 0`, the top 16 bits of allocated `ExtentId`s encode `(node_id & 0xFFFF) << 48`
/// so independent cluster nodes sharing a multi-node Extent peer mesh never collide on `ExtentId`.
pub fn open_meta_plane_for_node(
    port: Arc<StoragePort>,
    node_id: u64,
) -> ExtentResult<Arc<ExtentMetaPlane>> {
    let ledger = storage_port::kv_scan_prefix(&port, META_CF, &extent_ledger_prefix(), 0)
        .map_err(map_port)?;
    let prefix = (node_id & 0xFFFF) << 48;
    let seq_mask = 0x0000_FFFF_FFFF_FFFFu64;
    let mut max_seq = 0u64;
    for (_, v) in ledger {
        if let Ok(em) = dec::<ExtentMeta>(&v) {
            if node_id == 0 {
                max_seq = max_seq.max(em.extent_id);
            } else if (em.extent_id & !seq_mask) == prefix {
                max_seq = max_seq.max(em.extent_id & seq_mask);
            }
        }
    }
    let next_id = if node_id == 0 {
        max_seq.saturating_add(1)
    } else {
        prefix | max_seq.saturating_add(1).min(seq_mask)
    };
    Ok(Arc::new(ExtentMetaPlane {
        port,
        ledger_mu: Mutex::new(()),
        coalescer: Arc::new(MetaWriteCoalescer::new()),
        next_extent_id: AtomicU64::new(next_id),
        next_version_id: AtomicU64::new(now_ms().max(1) << 16),
    }))
}

/// Open an [`ExtentMetaPlane`] backed by `port`, hydrating monotonic `ExtentId` allocator.
pub fn open_meta_plane(port: Arc<StoragePort>) -> ExtentResult<Arc<ExtentMetaPlane>> {
    open_meta_plane_for_node(port, 0)
}

pub fn alloc_extent_id(mp: &ExtentMetaPlane) -> ExtentId { mp.next_extent_id.fetch_add(1, Ordering::AcqRel) }
pub fn alloc_version_id(mp: &ExtentMetaPlane) -> u64 { mp.next_version_id.fetch_add(1, Ordering::AcqRel) }

#[path = "meta_plane_s3.rs"]
mod meta_plane_s3;
pub use self::meta_plane_s3::*;

pub fn put_kafka_segment(mp: &ExtentMetaPlane, topic: &str, part: u32, seg: &LogSegmentMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &kafka_seg_key(topic, part, seg.base_offset), &enc(seg)?).map_err(map_port)
}
pub fn list_kafka_segments(mp: &ExtentMetaPlane, topic: &str, part: u32) -> ExtentResult<Vec<LogSegmentMeta>> {
    let rows = storage_port::kv_scan_prefix(&mp.port, META_CF, &kafka_part_prefix(topic, part), 0).map_err(map_port)?;
    rows.into_iter().map(|(_, v)| dec(&v)).collect()
}
pub fn delete_kafka_segment_and_enqueue_gc(mp: &ExtentMetaPlane, topic: &str, part: u32, seg: &LogSegmentMeta) -> ExtentResult<()> {
    let mut wb = new_batch();
    batch_delete(&mut wb, META_CF, kafka_seg_key(topic, part, seg.base_offset));
    let gc = GcQueueEntry {
        extent_id: seg.extent_id, epoch: seg.epoch, replicas: seg.replicas.clone(),
        enqueued_ms: now_ms(), reason: format!("kafka_expire:{topic}:{part}"),
    };
    batch_put(&mut wb, META_CF, gc_queue_key(seg.extent_id), enc(&gc)?);
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)
}
pub fn put_consumer_offset(mp: &ExtentMetaPlane, group: &str, topic: &str, part: u32, m: &ConsumerGroupOffsetMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &kafka_cg_key(group, topic, part), &enc(m)?).map_err(map_port)
}
pub fn get_consumer_offset(mp: &ExtentMetaPlane, group: &str, topic: &str, part: u32) -> ExtentResult<Option<ConsumerGroupOffsetMeta>> {
    match storage_port::kv_get(&mp.port, META_CF, &kafka_cg_key(group, topic, part)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)), None => Ok(None),
    }
}
pub fn put_producer_state(mp: &ExtentMetaPlane, producer_id: i64, m: &ProducerStateMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &kafka_pe_key(producer_id), &enc(m)?).map_err(map_port)
}
pub fn get_producer_state(mp: &ExtentMetaPlane, producer_id: i64) -> ExtentResult<Option<ProducerStateMeta>> {
    match storage_port::kv_get(&mp.port, META_CF, &kafka_pe_key(producer_id)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)), None => Ok(None),
    }
}
pub fn put_producer_part_state(
    mp: &ExtentMetaPlane,
    topic: &str,
    part: u32,
    producer_id: i64,
    m: &ProducerStateMeta,
) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &kafka_pe_part_key(topic, part, producer_id), &enc(m)?).map_err(map_port)
}
pub fn get_producer_part_state(
    mp: &ExtentMetaPlane,
    topic: &str,
    part: u32,
    producer_id: i64,
) -> ExtentResult<Option<ProducerStateMeta>> {
    match storage_port::kv_get(&mp.port, META_CF, &kafka_pe_part_key(topic, part, producer_id)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)),
        None => Ok(None),
    }
}
pub fn put_amqp_queue_seg(mp: &ExtentMetaPlane, vhost: &str, queue: &str, seg_id: u64, m: &AmqpQueueSegMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &amqp_qseg_key(vhost, queue, seg_id), &enc(m)?).map_err(map_port)
}
pub fn list_amqp_queue_segs(mp: &ExtentMetaPlane, vhost: &str, queue: &str) -> ExtentResult<Vec<AmqpQueueSegMeta>> {
    let rows = storage_port::kv_scan_prefix(&mp.port, META_CF, &amqp_queue_prefix(vhost, queue), 0).map_err(map_port)?;
    rows.into_iter().map(|(_, v)| dec(&v)).collect()
}
pub fn delete_amqp_queue_seg_and_enqueue_gc(
    mp: &ExtentMetaPlane,
    vhost: &str,
    queue: &str,
    seg_id: u64,
    seg: &AmqpQueueSegMeta,
    epoch: u64,
) -> ExtentResult<()> {
    let mut wb = new_batch();
    batch_delete(&mut wb, META_CF, amqp_qseg_key(vhost, queue, seg_id));
    let gc = GcQueueEntry {
        extent_id: seg.extent_id,
        epoch,
        replicas: seg.replicas.clone(),
        enqueued_ms: now_ms(),
        reason: format!("amqp_acked:{vhost}:{queue}"),
    };
    batch_put(&mut wb, META_CF, gc_queue_key(seg.extent_id), enc(&gc)?);
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)
}
pub fn put_amqp_cursor(mp: &ExtentMetaPlane, vhost: &str, queue: &str, c: &AmqpQueueCursorMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &amqp_cursor_key(vhost, queue), &enc(c)?).map_err(map_port)
}
pub fn get_amqp_cursor(mp: &ExtentMetaPlane, vhost: &str, queue: &str) -> ExtentResult<Option<AmqpQueueCursorMeta>> {
    match storage_port::kv_get(&mp.port, META_CF, &amqp_cursor_key(vhost, queue)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)),
        None => Ok(None),
    }
}
pub fn put_snapshot_manifest(mp: &ExtentMetaPlane, snap: &SnapshotManifest) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &snapshot_key(&snap.namespace, &snap.name), &enc(snap)?).map_err(map_port)
}
/// Atomically commit sealed `ExtentMeta`, new `SnapshotManifest`, and obsolete-extent GC entries (`27-1`).
pub fn commit_snapshot_atomic(
    mp: &ExtentMetaPlane,
    sealed_em: &ExtentMeta,
    snap: &SnapshotManifest,
    old_obsolete: &[ExtentMeta],
    gc_entries: &[GcQueueEntry],
) -> ExtentResult<()> {
    let mut wb = new_batch();
    batch_put(&mut wb, META_CF, extent_ledger_key(sealed_em.extent_id), enc(sealed_em)?);
    batch_put(&mut wb, META_CF, snapshot_key(&snap.namespace, &snap.name), enc(snap)?);
    for em in old_obsolete {
        batch_put(&mut wb, META_CF, extent_ledger_key(em.extent_id), enc(em)?);
    }
    for gc in gc_entries {
        batch_put(&mut wb, META_CF, gc_queue_key(gc.extent_id), enc(gc)?);
    }
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)
}
pub fn get_snapshot_manifest(mp: &ExtentMetaPlane, namespace: &str, name: &str) -> ExtentResult<Option<SnapshotManifest>> {
    match storage_port::kv_get(&mp.port, META_CF, &snapshot_key(namespace, name)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)),
        None => Ok(None),
    }
}
pub fn list_snapshot_manifests(mp: &ExtentMetaPlane, namespace: &str) -> ExtentResult<Vec<SnapshotManifest>> {
    let rows = storage_port::kv_scan_prefix(&mp.port, META_CF, &snapshot_prefix(namespace), 0).map_err(map_port)?;
    rows.into_iter().map(|(_, v)| dec(&v)).collect()
}
pub fn delete_snapshot_and_enqueue_gc(mp: &ExtentMetaPlane, namespace: &str, name: &str, epoch: u64) -> ExtentResult<bool> {
    let Some(old) = get_snapshot_manifest(mp, namespace, name)? else { return Ok(false); };
    let mut wb = new_batch();
    batch_delete(&mut wb, META_CF, snapshot_key(namespace, name));
    let mut seen = std::collections::HashSet::new();
    for c in &old.chunks {
        if seen.insert(c.extent_id) {
            let gc = GcQueueEntry {
                extent_id: c.extent_id,
                epoch,
                replicas: c.replicas.clone(),
                enqueued_ms: now_ms(),
                reason: format!("snapshot_del:{namespace}:{name}"),
            };
            batch_put(&mut wb, META_CF, gc_queue_key(c.extent_id), enc(&gc)?);
        }
    }
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)?;
    Ok(true)
}

pub fn put_extent_meta(mp: &ExtentMetaPlane, em: &ExtentMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &extent_ledger_key(em.extent_id), &enc(em)?).map_err(map_port)
}
pub fn get_extent_meta(mp: &ExtentMetaPlane, extent_id: ExtentId) -> ExtentResult<Option<ExtentMeta>> {
    match storage_port::kv_get(&mp.port, META_CF, &extent_ledger_key(extent_id)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)), None => Ok(None),
    }
}
pub fn list_extent_metas(mp: &ExtentMetaPlane) -> ExtentResult<Vec<ExtentMeta>> {
    let rows = storage_port::kv_scan_prefix(&mp.port, META_CF, &extent_ledger_prefix(), 0).map_err(map_port)?;
    rows.into_iter().map(|(_, v)| dec(&v)).collect()
}
pub fn enqueue_gc(mp: &ExtentMetaPlane, entry: &GcQueueEntry) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &gc_queue_key(entry.extent_id), &enc(entry)?).map_err(map_port)
}
pub fn list_gc_queue(mp: &ExtentMetaPlane) -> ExtentResult<Vec<GcQueueEntry>> {
    let rows = storage_port::kv_scan_prefix(&mp.port, META_CF, &gc_queue_prefix(), 0).map_err(map_port)?;
    rows.into_iter().map(|(_, v)| dec(&v)).collect()
}
pub fn complete_gc_entry(mp: &ExtentMetaPlane, extent_id: ExtentId) -> ExtentResult<()> {
    let mut wb = new_batch();
    batch_delete(&mut wb, META_CF, gc_queue_key(extent_id));
    batch_delete(&mut wb, META_CF, extent_ledger_key(extent_id));
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)
}
/// Atomically persist multiple `ExtentMeta` updates & `GcQueueEntry` records in 1 WriteBatch (`27-2`).
pub fn enqueue_gc_batch(mp: &ExtentMetaPlane, metas: &[ExtentMeta], entries: &[GcQueueEntry]) -> ExtentResult<()> {
    if metas.is_empty() && entries.is_empty() { return Ok(()); }
    let mut wb = new_batch();
    for em in metas { batch_put(&mut wb, META_CF, extent_ledger_key(em.extent_id), enc(em)?); }
    for g in entries { batch_put(&mut wb, META_CF, gc_queue_key(g.extent_id), enc(g)?); }
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)
}
/// Atomically clear multiple reclaimed `gc/` + `extent/` ledger keys in 1 WriteBatch (`27-2`).
pub fn complete_gc_entries_batch(mp: &ExtentMetaPlane, extent_ids: &[ExtentId]) -> ExtentResult<()> {
    if extent_ids.is_empty() { return Ok(()); }
    let mut wb = new_batch();
    for &eid in extent_ids {
        batch_delete(&mut wb, META_CF, gc_queue_key(eid));
        batch_delete(&mut wb, META_CF, extent_ledger_key(eid));
    }
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)
}
