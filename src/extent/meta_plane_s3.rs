//! S3 Bucket/Object/Multipart CAS Meta Plane helpers split from `extent::meta_plane` (`29-3`).

use std::collections::HashMap;
use std::sync::Arc;

use crate::storage_port;
use crate::storage_port::types::{batch_put, new_batch, PortWriteBatch};

use super::super::meta_coalesce::{MetaWriteOp, MetaWriteOutcome};
use super::super::meta_schema::{
    bucket_key, bucket_prefix, decode_object_manifest, extent_ledger_key, gc_queue_key,
    meta_prefix_upper_bound, mp_part_key, mp_session_key, mp_session_prefix, object_bucket_prefix,
    object_key, BucketMeta, ExtentMeta, GcQueueEntry, MetaListPage, MultipartPartMeta,
    MultipartSessionMeta, ObjectManifest, SnapshotManifest, META_CF,
};
use super::super::types::{ExtentError, ExtentId, ExtentResult, ExtentState};
use super::{dec, enc, map_port, now_ms, ExtentMetaPlane};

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
    updated: &mut HashMap<ExtentId, ExtentMeta>,
) -> ExtentResult<()> {
    for (eid, (ref_d, live_add, dead_add)) in deltas {
        let ek = extent_ledger_key(eid);
        let Some(raw) = storage_port::kv_get(&mp.port, META_CF, &ek).map_err(map_port)? else { continue; };
        let mut em: ExtentMeta = dec(&raw)?;
        em.refcount = if ref_d >= 0 { em.refcount.saturating_add(ref_d as u64) } else { em.refcount.saturating_sub(ref_d.unsigned_abs()) };
        em.live_bytes = em.live_bytes.saturating_add(live_add).saturating_sub(dead_add);
        em.dead_bytes = em.dead_bytes.saturating_add(dead_add);
        em.size = em.size.max(em.live_bytes + em.dead_bytes);
        if em.refcount == 0 && em.state == ExtentState::Sealed {
            em.state = ExtentState::Deleting;
            let gc = GcQueueEntry { extent_id: eid, epoch: em.epoch, replicas: em.replicas.clone(), enqueued_ms: now_ms(), reason: "refcount_zero".to_string() };
            batch_put(wb, META_CF, gc_queue_key(eid), enc(&gc)?);
        }
        batch_put(wb, META_CF, ek, enc(&em)?);
        updated.insert(eid, em);
    }
    Ok(())
}

/// Account `dead_bytes` on chunks whose owning upload was aborted or rejected (`BadDigest`),
/// without decrementing `refcount` (since uncommitted chunks never incremented it).
pub fn mark_orphan_chunks_dead(
    mp: &ExtentMetaPlane,
    chunks: &[super::super::meta_schema::ChunkRef],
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
/// Batch-delete up to 1,000 S3 objects in 1 atomic coalesced `WriteBatch` + `1x fdatasync` (`30-1`, `RPO=0`).
pub fn delete_objects_cas_batch(
    mp: &ExtentMetaPlane,
    bucket: &str,
    keys: Vec<String>,
) -> ExtentResult<Vec<ExtentResult<bool>>> {
    let ops: Vec<MetaWriteOp> = keys
        .into_iter()
        .map(|key| MetaWriteOp::DeleteObjectCas { bucket: bucket.to_string(), key, expected_version_id: None })
        .collect();
    let outcomes = mp.coalescer.submit_batch_sync(mp, ops)?;
    Ok(outcomes
        .into_iter()
        .map(|r| match r? {
            MetaWriteOutcome::Deleted(b) => Ok(b),
            _ => Err(ExtentError::Protocol("unexpected batch delete outcome".into())),
        })
        .collect())
}

/// Async batch-delete up to 1,000 S3 objects in 1 atomic coalesced wave (`30-1`, `RPO=0`).
pub async fn delete_objects_cas_batch_async(
    mp: &Arc<ExtentMetaPlane>,
    bucket: &str,
    keys: Vec<String>,
) -> ExtentResult<Vec<ExtentResult<bool>>> {
    let ops: Vec<MetaWriteOp> = keys
        .into_iter()
        .map(|key| MetaWriteOp::DeleteObjectCas { bucket: bucket.to_string(), key, expected_version_id: None })
        .collect();
    let outcomes = mp.coalescer.submit_batch_async(mp, ops).await?;
    Ok(outcomes
        .into_iter()
        .map(|r| match r? {
            MetaWriteOutcome::Deleted(b) => Ok(b),
            _ => Err(ExtentError::Protocol("unexpected batch delete outcome".into())),
        })
        .collect())
}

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

