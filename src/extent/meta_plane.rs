//! ORkv Meta Plane atomic CRUD, CAS versioning, ordered `ListObjectsV2`, and Extent ledger (`22-2`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::storage_port::types::{batch_delete, batch_put, new_batch, PortWriteBatch};
use crate::storage_port::{self, StoragePort};

use super::meta_coalesce::{MetaWriteCoalescer, MetaWriteOp, MetaWriteOutcome};
use super::meta_schema::{
    decode_object_manifest,
    amqp_cursor_key, amqp_qseg_key, amqp_queue_prefix, bucket_key, bucket_prefix, extent_ledger_key,
    extent_ledger_prefix, gc_queue_key, gc_queue_prefix, kafka_cg_key, kafka_part_prefix,
    kafka_pe_key, kafka_pe_part_key, kafka_seg_key, meta_prefix_upper_bound, mp_part_key, mp_session_key,
    mp_session_prefix, object_bucket_prefix, object_key, AmqpQueueCursorMeta, AmqpQueueSegMeta, BucketMeta,
    ConsumerGroupOffsetMeta, ExtentMeta, GcQueueEntry, LogSegmentMeta, MetaListPage,
    MultipartPartMeta, MultipartSessionMeta, ObjectManifest, ProducerStateMeta, SnapshotManifest, snapshot_key, snapshot_prefix,
    META_CF,
};
use super::types::{ExtentError, ExtentId, ExtentResult, ExtentState};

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

// --- S3 Buckets ---

pub fn put_bucket(mp: &ExtentMetaPlane, bucket: &str) -> ExtentResult<BucketMeta> {
    let meta = BucketMeta { name: bucket.to_string(), created_ms: now_ms() };
    storage_port::kv_put(&mp.port, META_CF, &bucket_key(bucket), &enc(&meta)?).map_err(map_port)?;
    Ok(meta)
}
pub fn bucket_exists_fast(mp: &ExtentMetaPlane, bucket: &str) -> ExtentResult<bool> {
    Ok(storage_port::kv_get(&mp.port, META_CF, &bucket_key(bucket)).map_err(map_port)?.is_some())
}
pub fn get_bucket(mp: &ExtentMetaPlane, bucket: &str) -> ExtentResult<Option<BucketMeta>> {
    match storage_port::kv_get(&mp.port, META_CF, &bucket_key(bucket)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)), None => Ok(None),
    }
}
pub fn delete_bucket(mp: &ExtentMetaPlane, bucket: &str) -> ExtentResult<()> {
    storage_port::kv_delete(&mp.port, META_CF, &bucket_key(bucket)).map_err(map_port)
}
pub fn list_buckets(mp: &ExtentMetaPlane) -> ExtentResult<Vec<BucketMeta>> {
    let rows = storage_port::kv_scan_prefix(&mp.port, META_CF, &bucket_prefix(), 0).map_err(map_port)?;
    rows.into_iter().map(|(_, v)| dec(&v)).collect()
}

// --- S3 Objects with CAS versioning, Inline <= 16 KiB & Extent refcount/dead_bytes accounting ---

pub(crate) fn apply_chunk_ref_deltas_map(
    mp: &ExtentMetaPlane,
    wb: &mut PortWriteBatch,
    deltas: HashMap<ExtentId, (i64, u64, u64)>,
) -> ExtentResult<()> {
    for (eid, (ref_d, live_add, dead_add)) in deltas {
        let ek = extent_ledger_key(eid);
        let Some(raw) = storage_port::kv_get(&mp.port, META_CF, &ek).map_err(map_port)? else {
            continue;
        };
        let mut em: ExtentMeta = dec(&raw)?;
        if ref_d >= 0 {
            em.refcount = em.refcount.saturating_add(ref_d as u64);
        } else {
            em.refcount = em.refcount.saturating_sub(ref_d.unsigned_abs());
        }
        em.live_bytes = em.live_bytes.saturating_add(live_add).saturating_sub(dead_add);
        em.dead_bytes = em.dead_bytes.saturating_add(dead_add);
        em.size = em.size.max(em.live_bytes + em.dead_bytes);
        if em.refcount == 0 && em.state == ExtentState::Sealed {
            em.state = ExtentState::Deleting;
            let gc = GcQueueEntry {
                extent_id: eid,
                epoch: em.epoch,
                replicas: em.replicas.clone(),
                enqueued_ms: now_ms(),
                reason: "refcount_zero".to_string(),
            };
            batch_put(wb, META_CF, gc_queue_key(eid), enc(&gc)?);
        }
        batch_put(wb, META_CF, ek, enc(&em)?);
    }
    Ok(())
}

/// Account `dead_bytes` on chunks whose owning upload was aborted or rejected (`BadDigest`),
/// without decrementing `refcount` (since uncommitted chunks never incremented it).
pub fn mark_orphan_chunks_dead(
    mp: &ExtentMetaPlane,
    chunks: &[super::meta_schema::ChunkRef],
) -> ExtentResult<()> {
    if chunks.is_empty() {
        return Ok(());
    }
    let _g = mp.ledger_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut dead_by_ext: HashMap<ExtentId, u64> = HashMap::new();
    for c in chunks {
        *dead_by_ext.entry(c.extent_id).or_insert(0) += u64::from(c.len);
    }
    let mut wb = new_batch();
    for (eid, dead_add) in dead_by_ext {
        let ek = extent_ledger_key(eid);
        let Some(raw) = storage_port::kv_get(&mp.port, META_CF, &ek).map_err(map_port)? else {
            continue;
        };
        let mut em: ExtentMeta = dec(&raw)?;
        em.dead_bytes = em.dead_bytes.saturating_add(dead_add);
        em.size = em.size.max(em.live_bytes + em.dead_bytes);
        if em.refcount == 0 && em.state == ExtentState::Sealed {
            em.state = ExtentState::Deleting;
            let gc = GcQueueEntry {
                extent_id: eid,
                epoch: em.epoch,
                replicas: em.replicas.clone(),
                enqueued_ms: now_ms(),
                reason: "aborted_upload_reclaim".to_string(),
            };
            batch_put(&mut wb, META_CF, gc_queue_key(eid), enc(&gc)?);
        }
        batch_put(&mut wb, META_CF, ek, enc(&em)?);
    }
    storage_port::kv_write_batch(&mp.port, wb).map_err(map_port)
}
/// Async group-committed atomic snapshot commit via `MetaWriteCoalescer` (`27-1`, `RPO=0`).
pub async fn commit_snapshot_coalesced(
    mp: &Arc<ExtentMetaPlane>,
    sealed_em: ExtentMeta,
    snap: SnapshotManifest,
    old_obsolete: Vec<ExtentMeta>,
    gc_entries: Vec<GcQueueEntry>,
) -> ExtentResult<()> {
    mp.coalescer
        .submit_async(mp, MetaWriteOp::CommitSnapshot { sealed_em, snap, old_obsolete, gc_entries })
        .await
        .map(|_| ())
}

/// Atomically write/overwrite an S3 [`ObjectManifest`] with 256-stripe CAS & 1-wave group-commit (`RPO=0`).
pub fn put_object_cas(
    mp: &ExtentMetaPlane,
    bucket: &str,
    manifest: ObjectManifest,
    expected_version_id: Option<u64>,
) -> ExtentResult<u64> {
    match mp.coalescer.submit_sync(
        mp,
        MetaWriteOp::PutObjectCas { bucket: bucket.to_string(), manifest, expected_version_id },
    )? {
        MetaWriteOutcome::PutVersion(v) => Ok(v),
        _ => Err(ExtentError::Protocol("unexpected meta put outcome".into())),
    }
}

/// Batch CAS-update multiple S3 [`ObjectManifest`]s in 1 atomic coalesced wave (`27-2`, `RPO=0`).
pub fn put_objects_cas_batch(
    mp: &ExtentMetaPlane,
    bucket: &str,
    updates: Vec<(ObjectManifest, Option<u64>)>,
) -> ExtentResult<Vec<ExtentResult<u64>>> {
    let ops: Vec<MetaWriteOp> = updates
        .into_iter()
        .map(|(manifest, expected_version_id)| MetaWriteOp::PutObjectCas {
            bucket: bucket.to_string(),
            manifest,
            expected_version_id,
        })
        .collect();
    let outcomes = mp.coalescer.submit_batch_sync(mp, ops)?;
    Ok(outcomes
        .into_iter()
        .map(|r| match r? {
            MetaWriteOutcome::PutVersion(v) => Ok(v),
            _ => Err(ExtentError::Protocol("unexpected meta put outcome".into())),
        })
        .collect())
}

/// Non-blocking async 1-wave group-commit `put_object_cas` (`24-2`, `RPO=0`).
pub async fn put_object_cas_async(
    mp: &Arc<ExtentMetaPlane>,
    bucket: &str,
    manifest: ObjectManifest,
    expected_version_id: Option<u64>,
) -> ExtentResult<u64> {
    match mp.coalescer.submit_async(
        mp,
        MetaWriteOp::PutObjectCas { bucket: bucket.to_string(), manifest, expected_version_id },
    ).await? {
        MetaWriteOutcome::PutVersion(v) => Ok(v),
        _ => Err(ExtentError::Protocol("unexpected meta put outcome".into())),
    }
}

pub fn get_object(mp: &ExtentMetaPlane, bucket: &str, key: &str) -> ExtentResult<Option<ObjectManifest>> {
    match storage_port::kv_get(&mp.port, META_CF, &object_key(bucket, key)).map_err(map_port)? {
        Some(raw) => Ok(Some(decode_object_manifest(&raw)?)),
        None => Ok(None),
    }
}

/// Atomically delete an S3 object manifest and account dead bytes / orphan GC (`RPO=0`).
pub fn delete_object_cas(
    mp: &ExtentMetaPlane,
    bucket: &str,
    key: &str,
    expected_version_id: Option<u64>,
) -> ExtentResult<bool> {
    match mp.coalescer.submit_sync(
        mp,
        MetaWriteOp::DeleteObjectCas {
            bucket: bucket.to_string(),
            key: key.to_string(),
            expected_version_id,
        },
    )? {
        MetaWriteOutcome::Deleted(b) => Ok(b),
        _ => Err(ExtentError::Protocol("unexpected meta delete outcome".into())),
    }
}

/// Non-blocking async 1-wave group-commit `delete_object_cas` (`24-2`, `RPO=0`).
pub async fn delete_object_cas_async(
    mp: &Arc<ExtentMetaPlane>,
    bucket: &str,
    key: &str,
    expected_version_id: Option<u64>,
) -> ExtentResult<bool> {
    match mp.coalescer.submit_async(
        mp,
        MetaWriteOp::DeleteObjectCas {
            bucket: bucket.to_string(),
            key: key.to_string(),
            expected_version_id,
        },
    ).await? {
        MetaWriteOutcome::Deleted(b) => Ok(b),
        _ => Err(ExtentError::Protocol("unexpected meta delete outcome".into())),
    }
}

/// Non-blocking async 1-wave group-commit `put_mp_part` (`24-2`, `RPO=0`).
pub async fn put_mp_part_async(
    mp: &Arc<ExtentMetaPlane>,
    bucket: &str,
    upload_id: &str,
    part: MultipartPartMeta,
) -> ExtentResult<()> {
    let _ = mp.coalescer.submit_async(
        mp,
        MetaWriteOp::PutMpPart {
            bucket: bucket.to_string(),
            upload_id: upload_id.to_string(),
            part,
        },
    ).await?;
    Ok(())
}

/// Atomically commit `ObjectManifest`, update Extent refcounts, and clean up multipart session
/// + parts in ONE ORkv `PortWriteBatch` (`1x fdatasync`, `RPO=0`).
pub async fn complete_multipart_commit_async(
    mp: &Arc<ExtentMetaPlane>,
    bucket: &str,
    upload_id: &str,
    manifest: ObjectManifest,
    part_numbers: Vec<u32>,
) -> ExtentResult<u64> {
    match mp.coalescer.submit_async(
        mp,
        MetaWriteOp::CompleteMultipart {
            bucket: bucket.to_string(),
            upload_id: upload_id.to_string(),
            manifest,
            part_numbers,
        },
    ).await? {
        MetaWriteOutcome::PutVersion(v) => Ok(v),
        _ => Err(ExtentError::Protocol("unexpected complete_multipart outcome".into())),
    }
}

/// Snapshot `(waves_committed, ops_committed)` from the Meta Plane group-commit coalescer.
pub fn meta_coalescer_stats(mp: &ExtentMetaPlane) -> (u64, u64) {
    mp.coalescer.stats()
}

/// Cluster-wide `O(log N + K)` ordered `ListObjectsV2` with delimiter prefix jumping via ORkv range scan.
pub fn list_objects_ordered(
    mp: &ExtentMetaPlane,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    start_after: &str,
    max_keys: usize,
) -> ExtentResult<MetaListPage> {
    let b_pfx = object_bucket_prefix(bucket);
    let mut scan_pfx = b_pfx.clone();
    scan_pfx.extend_from_slice(prefix.as_bytes());
    let Some(end_key) = meta_prefix_upper_bound(&scan_pfx) else {
        return Ok(MetaListPage { objects: Vec::new(), common_prefixes: Vec::new(), truncated: false, next_after: None });
    };
    let mut cursor = if !start_after.is_empty() && start_after >= prefix {
        let mut c = object_key(bucket, start_after);
        c.push(0); // strictly greater than `start_after`
        c
    } else {
        scan_pfx
    };

    let limit = max_keys.max(1);
    let mut objects = Vec::new();
    let mut common_prefixes = Vec::new();
    let mut last_token: Option<String> = None;
    let mut truncated = false;

    while cursor < end_key {
        let want_more = (limit + 1).saturating_sub(objects.len() + common_prefixes.len());
        let batch = storage_port::kv_scan_range(&mp.port, META_CF, &cursor, &end_key, want_more.max(1))
            .map_err(map_port)?;
        if batch.is_empty() {
            break;
        }
        let mut jumped = false;
        for (raw_k, raw_v) in &batch {
            let key_str = std::str::from_utf8(&raw_k[b_pfx.len()..])
                .map_err(|e| ExtentError::Protocol(format!("non-utf8 meta key: {e}")))?;
            if !delimiter.is_empty() {
                if let Some(rel) = key_str.get(prefix.len()..).and_then(|rest| rest.find(delimiter)) {
                    let cp = key_str[..prefix.len() + rel + delimiter.len()].to_string();
                    if objects.len() + common_prefixes.len() >= limit {
                        truncated = true;
                        return Ok(MetaListPage { objects, common_prefixes, truncated, next_after: last_token });
                    }
                    last_token = Some(cp.clone());
                    common_prefixes.push(cp.clone());
                    let mut cp_key = b_pfx.clone();
                    cp_key.extend_from_slice(cp.as_bytes());
                    match meta_prefix_upper_bound(&cp_key) {
                        Some(next_c) if next_c < end_key => {
                            cursor = next_c;
                            jumped = true;
                            break;
                        }
                        _ => return Ok(MetaListPage { objects, common_prefixes, truncated: false, next_after: None }),
                    }
                }
            }
            if objects.len() + common_prefixes.len() >= limit {
                truncated = true;
                return Ok(MetaListPage { objects, common_prefixes, truncated, next_after: last_token });
            }
            let manifest: ObjectManifest = decode_object_manifest(raw_v)?;
            last_token = Some(manifest.key.clone());
            objects.push(manifest);
        }
        if !jumped {
            if let Some((last_k, _)) = batch.last() {
                let mut next_c = last_k.clone();
                next_c.push(0);
                cursor = next_c;
            } else {
                break;
            }
        }
    }
    Ok(MetaListPage { objects, common_prefixes, truncated, next_after: if truncated { last_token } else { None } })
}

// --- Multipart, Kafka/AMQP & Extent Ledger / GC Queue CRUD ---

pub fn put_mp_session(mp: &ExtentMetaPlane, s: &MultipartSessionMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &mp_session_key(&s.bucket, &s.upload_id), &enc(s)?).map_err(map_port)
}
pub fn get_mp_session(mp: &ExtentMetaPlane, bucket: &str, upload_id: &str) -> ExtentResult<Option<MultipartSessionMeta>> {
    match storage_port::kv_get(&mp.port, META_CF, &mp_session_key(bucket, upload_id)).map_err(map_port)? {
        Some(v) => Ok(Some(dec(&v)?)), None => Ok(None),
    }
}
pub fn put_mp_part(mp: &ExtentMetaPlane, bucket: &str, upload_id: &str, p: &MultipartPartMeta) -> ExtentResult<()> {
    storage_port::kv_put(&mp.port, META_CF, &mp_part_key(bucket, upload_id, p.part_number), &enc(p)?).map_err(map_port)
}
pub fn list_mp_parts(mp: &ExtentMetaPlane, bucket: &str, upload_id: &str) -> ExtentResult<Vec<MultipartPartMeta>> {
    let mut pfx = mp_session_prefix(bucket, upload_id);
    pfx.push(b'p');
    let rows = storage_port::kv_scan_prefix(&mp.port, META_CF, &pfx, 0).map_err(map_port)?;
    rows.into_iter().map(|(_, v)| dec(&v)).collect()
}
pub fn delete_mp_session(mp: &ExtentMetaPlane, bucket: &str, upload_id: &str) -> ExtentResult<()> {
    let pfx = mp_session_prefix(bucket, upload_id);
    if let Some(end) = meta_prefix_upper_bound(&pfx) {
        storage_port::kv_delete_range(&mp.port, META_CF, &pfx, &end).map_err(map_port)?;
    }
    Ok(())
}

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
