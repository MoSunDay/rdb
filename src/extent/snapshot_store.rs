//! Immutable large-snapshot Extent Store bridge for HNSW & Columnar segments (`22-4` / `27-1`).
//!
//! Keeps large immutable binary blobs (HNSW vector graphs, SQL columnar segments) completely
//! out of ORkv LSM KV compaction: ORkv Meta Plane holds only a compact `SnapshotManifest`,
//! while payloads stream in `<= 4 MiB` `OP_APPEND_BATCH_AT` waves with 4-thread adaptive
//! per-chunk LZ4 (auto-bypassed when incompressible), phase-aligned 3-replica `fdatasync`
//! (`RPO=0`), and coalesced atomic Meta commit.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use futures::stream::{self, StreamExt};

use crate::search::ann::hnsw::HnswIndex;
use crate::search::ann::hnsw_persist::{decode_hnsw, encode_hnsw};

use super::local_store::local_read_into_slice;
use super::meta_plane::{
    commit_snapshot_coalesced, delete_snapshot_and_enqueue_gc, enqueue_gc, get_extent_meta,
    get_snapshot_manifest, list_snapshot_manifests, now_ms, put_extent_meta, ExtentMetaPlane,
};
use super::meta_schema::{ChunkRef, GcQueueEntry, SnapshotManifest};
use super::placement::{plan_new_extent, PlacementRegistry};
use super::read_router::smart_read_range;
use super::repl_client::{
    replicated_append_prebuilt_batch_ret, replicated_seal_quorum, replicated_unlink,
    ReplicatedExtentCluster,
};
use super::repl_proto::BATCH_WIRE_PREFIX_LEN;
use super::segment_codec::{encode_chunk_header, CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN};
use super::types::{
    extent_crc32c, extent_crc32c_combine, ExtentError, ExtentId, ExtentResult, ExtentState,
    DEFAULT_STREAM_CHUNK_BYTES,
};
use super::par_pool::run_par_mut;
use super::wire_lz4::{decompress_snap_chunk_into, local_read_snap_chunk_lz4, pack_snapshot_chunks_par};

/// Single-wave wire payload cap (`<= 4.0005 MiB <= 4.5 MiB` framed wire buffer).
const SNAPSHOT_WAVE_BYTES: usize = 4 * 1024 * 1024;
/// Minimum snapshot size to enable adaptive per-chunk LZ4 (keeps small <1 MiB EC extents raw).
const SNAPSHOT_LZ4_MIN_BYTES: usize = 1024 * 1024;
/// Bounded concurrency for remote / EC parallel chunk prefetch in `load_snapshot`.
const SNAPSHOT_LOAD_CONCURRENCY: usize = 8;

/// Shared handle for reading/writing immutable large snapshots onto Extent Store.
pub struct ExtentSnapshotStore {
    pub cluster: Arc<ReplicatedExtentCluster>,
    pub meta: Arc<ExtentMetaPlane>,
    pub registry: Arc<PlacementRegistry>,
    pub replication_factor: usize,
    pub chunk_bytes: usize,
    pub epoch: u64,
    wire_pool: Mutex<Vec<Vec<u8>>>,
}

pub fn new_extent_snapshot_store(
    cluster: Arc<ReplicatedExtentCluster>, meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>, replication_factor: usize, epoch: u64,
) -> Arc<ExtentSnapshotStore> {
    Arc::new(ExtentSnapshotStore {
        cluster, meta, registry,
        replication_factor: replication_factor.max(1),
        chunk_bytes: DEFAULT_STREAM_CHUNK_BYTES,
        epoch,
        wire_pool: Mutex::new(Vec::new()),
    })
}

async fn abort_failed_snapshot_extent(store: &ExtentSnapshotStore, extent_id: ExtentId, replicas: &[super::types::ReplicaTarget]) {
    if let Ok(Some(mut em)) = get_extent_meta(&store.meta, extent_id) {
        em.refcount = 0;
        em.state = ExtentState::Deleting;
        let _ = put_extent_meta(&store.meta, &em);
    }
    let _ = replicated_unlink(&store.cluster, extent_id, store.epoch, replicas).await;
    let _ = enqueue_gc(&store.meta, &GcQueueEntry {
        extent_id, epoch: store.epoch, replicas: replicas.to_vec(),
        enqueued_ms: now_ms(), reason: "snapshot_write_abort".into(),
    });
}

fn take_wire_buf(store: &ExtentSnapshotStore) -> Vec<u8> {
    store.wire_pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop().unwrap_or_default()
}

fn return_wire_buf(store: &ExtentSnapshotStore, buf: Vec<u8>) {
    if buf.capacity() > 0 && buf.capacity() <= 5 * 1024 * 1024 {
        let mut g = store.wire_pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.len() < 8 { g.push(buf); }
    }
}

fn reset_wire_buf(wire: &mut Vec<u8>) {
    wire.clear();
    wire.resize(BATCH_WIRE_PREFIX_LEN, 0);
}

fn append_frame_to_wire(wire: &mut Vec<u8>, epoch: u64, payload: &[u8], pcrc: u32) {
    let chdr = encode_chunk_header(epoch, payload.len() as u32, pcrc);
    let hcrc = extent_crc32c(&chdr);
    wire.extend_from_slice(&chdr);
    wire.extend_from_slice(payload);
    wire.extend_from_slice(&hcrc.to_le_bytes());
}

/// Write an immutable large snapshot in `<= 4 MiB` `OP_APPEND_BATCH_AT` waves (`<= 4.5 MiB` cap),
/// 3-replica `SyncMode::Full fdatasync` (`RPO=0`), and coalesced atomic ORkv Meta commit.
pub async fn write_snapshot(
    store: &ExtentSnapshotStore, namespace: &str, name: &str, kind: &str,
    version: u64, fingerprint: u64, payload: &[u8],
) -> ExtentResult<SnapshotManifest> {
    let old = get_snapshot_manifest(&store.meta, namespace, name)?;
    let mut em = plan_new_extent(&store.meta, &store.registry, store.replication_factor, store.cluster.local_node_id, store.epoch)?;
    em.refcount = 1;

    let step = store.chunk_bytes.max(4096);
    let required_acks = em.replicas.len().min(store.replication_factor);
    let total_chunks = payload.len().div_ceil(step);
    let mut chunks = Vec::with_capacity(total_chunks.max(1));
    let mut raw_chunk_lens = Vec::with_capacity(total_chunks);
    let mut any_compressed = false;
    let mut whole_crc = 0u32;
    let mut final_size = FILE_HEADER_LEN;
    let mut physical_bytes = 0u64;

    if payload.is_empty() {
        let stat = match replicated_seal_quorum(&store.cluster, em.extent_id, store.epoch, &em.replicas, required_acks).await {
            Ok(s) => s,
            Err(e) => { abort_failed_snapshot_extent(store, em.extent_id, &em.replicas).await; return Err(e); }
        };
        final_size = stat.len;
    } else {
        let try_lz4 = store.cluster.cfg.lz4_enabled && payload.len() >= SNAPSHOT_LZ4_MIN_BYTES;
        let mut wire = take_wire_buf(store);
        reset_wire_buf(&mut wire);
        let mut w_lens: Vec<u32> = Vec::with_capacity(16);
        let mut w_crcs: Vec<u32> = Vec::with_capacity(16);
        let mut sealed = false;

        let all_raw: Vec<&[u8]> = payload.chunks(step).collect();
        let batch_chunks = (SNAPSHOT_WAVE_BYTES / step).max(1);
        for grp in all_raw.chunks(batch_chunks) {
            let packed = pack_snapshot_chunks_par(grp, try_lz4);
            for (raw_src, pk) in grp.iter().zip(packed.iter()) {
                let bytes: &[u8] = pk.data.as_deref().unwrap_or(raw_src);
                let frame_len = CHUNK_HEADER_LEN + bytes.len() + CHUNK_TRAILER_LEN;
                if !w_lens.is_empty() && (wire.len() - BATCH_WIRE_PREFIX_LEN + frame_len) > SNAPSHOT_WAVE_BYTES {
                    let (res, rec) = replicated_append_prebuilt_batch_ret(
                        &store.cluster, em.extent_id, store.epoch, std::mem::take(&mut wire),
                        &w_lens, &w_crcs, &em.replicas, required_acks, false, false,
                    ).await;
                    wire = rec;
                    w_lens.clear();
                    w_crcs.clear();
                    reset_wire_buf(&mut wire);
                    let slices = match res {
                        Ok(s) => s,
                        Err(e) => { return_wire_buf(store, wire); abort_failed_snapshot_extent(store, em.extent_id, &em.replicas).await; return Err(e); }
                    };
                    for sl in slices {
                        final_size = final_size.max(sl.offset + u64::from(sl.len) + CHUNK_TRAILER_LEN as u64);
                        physical_bytes += u64::from(sl.len);
                        chunks.push(ChunkRef { extent_id: em.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: em.replicas.clone() });
                    }
                }
                append_frame_to_wire(&mut wire, store.epoch, bytes, pk.stored_crc);
                w_lens.push(pk.stored_len);
                w_crcs.push(pk.stored_crc);
                whole_crc = extent_crc32c_combine(whole_crc, pk.raw_crc, pk.raw_len as usize);
                if pk.compressed {
                    any_compressed = true;
                    raw_chunk_lens.push(pk.raw_len);
                } else {
                    raw_chunk_lens.push(0);
                }
            }
        }

        if !w_lens.is_empty() {
            // Compact final wave (<1 MiB): fuse sync+seal into 1 RPC; large multi-MiB raw wave:
            // align 3-replica fdatasync into 1 ZIL commit via a tiny 40B parallel Seal RPC.
            let fuse_seal = wire.len() < 2 * 1024 * 1024;
            let (res, rec) = replicated_append_prebuilt_batch_ret(
                &store.cluster, em.extent_id, store.epoch, std::mem::take(&mut wire),
                &w_lens, &w_crcs, &em.replicas, required_acks, fuse_seal, fuse_seal,
            ).await;
            return_wire_buf(store, rec);
            let slices = match res {
                Ok(s) => s,
                Err(e) => { abort_failed_snapshot_extent(store, em.extent_id, &em.replicas).await; return Err(e); }
            };
            for sl in slices {
                final_size = final_size.max(sl.offset + u64::from(sl.len) + CHUNK_TRAILER_LEN as u64);
                physical_bytes += u64::from(sl.len);
                chunks.push(ChunkRef { extent_id: em.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: em.replicas.clone() });
            }
            sealed = fuse_seal;
        } else {
            return_wire_buf(store, wire);
        }

        if !sealed {
            if let Err(e) = replicated_seal_quorum(&store.cluster, em.extent_id, store.epoch, &em.replicas, required_acks).await {
                abort_failed_snapshot_extent(store, em.extent_id, &em.replicas).await;
                return Err(e);
            }
        }
    }

    em.state = ExtentState::Sealed;
    em.size = final_size;
    em.live_bytes = physical_bytes;

    let manifest = SnapshotManifest {
        namespace: namespace.to_string(), name: name.to_string(), kind: kind.to_string(),
        version, fingerprint, total_bytes: payload.len() as u64, crc32c: whole_crc,
        created_ms: now_ms(), chunks,
        raw_chunk_lens: if any_compressed { raw_chunk_lens } else { Vec::new() },
    };

    let mut old_obsolete = Vec::new();
    let mut gc_entries = Vec::new();
    if let Some(prev) = old {
        let mut seen = HashSet::new();
        for c in &prev.chunks {
            if c.extent_id != em.extent_id && seen.insert(c.extent_id) {
                if let Some(mut old_em) = get_extent_meta(&store.meta, c.extent_id)? {
                    old_em.refcount = 0;
                    old_em.state = ExtentState::Deleting;
                    old_obsolete.push(old_em);
                }
                gc_entries.push(GcQueueEntry {
                    extent_id: c.extent_id, epoch: store.epoch, replicas: c.replicas.clone(),
                    enqueued_ms: now_ms(), reason: format!("snapshot_overwrite:{namespace}:{name}"),
                });
            }
        }
    }
    commit_snapshot_coalesced(&store.meta, em, manifest.clone(), old_obsolete, gc_entries).await?;
    Ok(manifest)
}

fn can_use_local_direct_read(store: &ExtentSnapshotStore, chunks: &[ChunkRef]) -> bool {
    let mut checked: HashMap<ExtentId, bool> = HashMap::new();
    for c in chunks {
        let ok = *checked.entry(c.extent_id).or_insert_with(|| {
            if !c.replicas.iter().any(|r| r.node_id == store.cluster.local_node_id) {
                return false;
            }
            match get_extent_meta(&store.meta, c.extent_id) {
                Ok(Some(em)) => em.ec_stripe.is_none(),
                Ok(None) => true,
                Err(_) => false,
            }
        });
        if !ok { return false; }
    }
    true
}

/// Parallel load & double CRC32C-verify a snapshot straight from Extent Store replicas
/// (local multi-threaded zero-copy `pread` + transparent LZ4 decode + remote/EC failover).
pub async fn load_snapshot(
    store: &ExtentSnapshotStore, namespace: &str, name: &str, expected_fingerprint: Option<u64>,
) -> ExtentResult<Option<(SnapshotManifest, Vec<u8>)>> {
    let Some(manifest) = get_snapshot_manifest(&store.meta, namespace, name)? else {
        return Ok(None);
    };
    if let Some(want) = expected_fingerprint {
        if manifest.fingerprint != want { return Ok(None); }
    }
    let total = manifest.total_bytes as usize;
    let n = manifest.chunks.len();
    let mut offsets = Vec::with_capacity(n);
    let mut uncomp_lens = Vec::with_capacity(n);
    let mut is_comp = Vec::with_capacity(n);
    let mut cursor = 0usize;
    for (i, c) in manifest.chunks.iter().enumerate() {
        let raw_l = manifest.raw_chunk_lens.get(i).copied().unwrap_or(0);
        let ulen = if raw_l > 0 { raw_l as usize } else { c.len as usize };
        offsets.push(cursor);
        uncomp_lens.push(ulen);
        is_comp.push(raw_l > 0);
        cursor = cursor.saturating_add(ulen);
    }
    if cursor != total {
        return Err(ExtentError::Protocol(format!("snapshot manifest chunk sum {cursor} != total_bytes {total}")));
    }
    let mut out = vec![0u8; total];
    let mut chunk_raw_crcs = vec![0u32; n];
    let mut fallback_indices: Vec<usize> = Vec::new();

    if n > 0 && can_use_local_direct_read(store, &manifest.chunks) {
        let mut jobs: Vec<(usize, &ChunkRef, bool, &mut [u8], &mut u32)> = Vec::with_capacity(n);
        let mut rest = out.as_mut_slice();
        for (i, ((c, &ulen), (&comp, crc_slot))) in manifest.chunks.iter().zip(uncomp_lens.iter()).zip(is_comp.iter().zip(chunk_raw_crcs.iter_mut())).enumerate() {
            let (head, tail) = rest.split_at_mut(ulen);
            jobs.push((i, c, comp, head, crc_slot));
            rest = tail;
        }
        let local_store = &store.cluster.local_store;
        let run_one = |(idx, c, comp, dst, crc_slot): &mut (usize, &ChunkRef, bool, &mut [u8], &mut u32)| -> Option<usize> {
            let r = if *comp {
                local_read_snap_chunk_lz4(local_store, c.extent_id, c.offset, c.len as usize, c.crc32c, dst)
            } else {
                local_read_into_slice(local_store, c.extent_id, c.offset, dst, Some(c.crc32c)).map(|()| c.crc32c)
            };
            match r {
                Ok(rcrc) => { **crc_slot = rcrc; None }
                Err(_) => Some(*idx),
            }
        };
        let mut failed: Vec<usize> = run_par_mut(&mut jobs, run_one).into_iter().flatten().collect();
        failed.sort_unstable();
        fallback_indices = failed;
    } else {
        fallback_indices.extend(0..n);
    }

    if !fallback_indices.is_empty() {
        let fetched: Vec<ExtentResult<(usize, Vec<u8>)>> = stream::iter(fallback_indices)
            .map(|idx| {
                let c = &manifest.chunks[idx];
                async move {
                    let part = smart_read_range(&store.cluster, &store.meta, c.extent_id, c.offset, c.len as usize, Some(c.crc32c), &c.replicas).await?;
                    Ok((idx, part))
                }
            })
            .buffer_unordered(SNAPSHOT_LOAD_CONCURRENCY)
            .collect()
            .await;
        for item in fetched {
            let (idx, part) = item?;
            let off = offsets[idx];
            let ulen = uncomp_lens[idx];
            if off + ulen > out.len() {
                return Err(ExtentError::Protocol("snapshot chunk length overflow".into()));
            }
            if is_comp[idx] {
                chunk_raw_crcs[idx] = decompress_snap_chunk_into(&part, &mut out[off..off + ulen])?;
            } else {
                if part.len() != ulen {
                    return Err(ExtentError::Protocol("snapshot raw chunk length mismatch".into()));
                }
                out[off..off + ulen].copy_from_slice(&part);
                chunk_raw_crcs[idx] = manifest.chunks[idx].crc32c;
            }
        }
    }

    let mut actual_crc = 0u32;
    for (&rcrc, &ulen) in chunk_raw_crcs.iter().zip(uncomp_lens.iter()) {
        actual_crc = extent_crc32c_combine(actual_crc, rcrc, ulen);
    }
    if actual_crc != manifest.crc32c {
        return Err(ExtentError::ChecksumMismatch {
            extent_id: manifest.chunks.first().map_or(0, |c| c.extent_id),
            offset: 0, expected: manifest.crc32c, actual: actual_crc,
        });
    }
    Ok(Some((manifest, out)))
}

pub fn delete_snapshot(store: &ExtentSnapshotStore, namespace: &str, name: &str) -> ExtentResult<bool> {
    if let Some(old) = get_snapshot_manifest(&store.meta, namespace, name)? {
        for c in &old.chunks {
            if let Some(mut em) = get_extent_meta(&store.meta, c.extent_id)? {
                em.refcount = 0;
                em.state = ExtentState::Deleting;
                put_extent_meta(&store.meta, &em)?;
            }
        }
    }
    delete_snapshot_and_enqueue_gc(&store.meta, namespace, name, store.epoch)
}

pub fn list_snapshots(store: &ExtentSnapshotStore, namespace: &str) -> ExtentResult<Vec<SnapshotManifest>> {
    list_snapshot_manifests(&store.meta, namespace)
}

/// Persist a full `HnswIndex` graph snapshot (`RDBHNSW1`) onto Extent Store.
pub async fn save_hnsw_snapshot(
    store: &ExtentSnapshotStore, index_name: &str, field: &str, idx: &HnswIndex, corpus_hash: u64, version: u64,
) -> ExtentResult<SnapshotManifest> {
    let raw = encode_hnsw(idx, corpus_hash);
    write_snapshot(store, &format!("hnsw:{index_name}"), field, "hnsw", version, corpus_hash, &raw).await
}

/// Load & verify a persisted `HnswIndex` graph snapshot from Extent Store replicas.
pub async fn load_hnsw_snapshot(
    store: &ExtentSnapshotStore, index_name: &str, field: &str, expected_corpus_hash: Option<u64>,
) -> ExtentResult<Option<HnswIndex>> {
    let Some((_, raw)) = load_snapshot(store, &format!("hnsw:{index_name}"), field, expected_corpus_hash).await? else {
        return Ok(None);
    };
    Ok(Some(decode_hnsw(&raw, expected_corpus_hash).map_err(ExtentError::Protocol)?))
}

/// Persist one immutable SQL columnar segment blob onto Extent Store.
pub async fn save_columnar_segment_snapshot(
    store: &ExtentSnapshotStore, table_id: u32, segment_id: u64, segment_bytes: &[u8],
) -> ExtentResult<SnapshotManifest> {
    let fp = u64::from(extent_crc32c(segment_bytes));
    write_snapshot(store, &format!("col:{table_id}"), &format!("seg_{segment_id:016x}"), "columnar", segment_id, fp, segment_bytes).await
}

/// Load one immutable SQL columnar segment blob from Extent Store replicas.
pub async fn load_columnar_segment_snapshot(
    store: &ExtentSnapshotStore, table_id: u32, segment_id: u64,
) -> ExtentResult<Option<Vec<u8>>> {
    let loaded = load_snapshot(store, &format!("col:{table_id}"), &format!("seg_{segment_id:016x}"), None).await?;
    Ok(loaded.map(|(_, bytes)| bytes))
}
