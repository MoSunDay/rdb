//! Immutable large-snapshot Extent Store bridge for HNSW & Columnar segments (`22-4`).
//!
//! Keeps large immutable binary blobs (HNSW vector graphs, SQL columnar segments)
//! completely out of ORkv LSM KV compaction: ORkv Meta Plane holds only a compact
//! `SnapshotManifest` (fingerprint, version, CRC32C, `Vec<ChunkRef>`), while the
//! payload streams in 256 KiB chunks to sealed 3-replica Extent segments (`RPO=0`).

use std::sync::Arc;

use crate::search::ann::hnsw::HnswIndex;
use crate::search::ann::hnsw_persist::{decode_hnsw, encode_hnsw};

use super::meta_plane::{
    delete_snapshot_and_enqueue_gc, enqueue_gc, get_extent_meta, get_snapshot_manifest,
    list_snapshot_manifests, now_ms, put_extent_meta, put_snapshot_manifest, ExtentMetaPlane,
};
use super::meta_schema::{ChunkRef, GcQueueEntry, SnapshotManifest};
use super::placement::{allocate_open_extent, PlacementRegistry};
use super::read_router::smart_read_range;
use super::repl_client::{replicated_append, replicated_seal, ReplicatedExtentCluster};
use super::types::{
    extent_crc32c, ExtentError, ExtentResult, ExtentState, DEFAULT_STREAM_CHUNK_BYTES,
};

/// Shared handle for reading/writing immutable large snapshots onto Extent Store.
pub struct ExtentSnapshotStore {
    pub cluster: Arc<ReplicatedExtentCluster>,
    pub meta: Arc<ExtentMetaPlane>,
    pub registry: Arc<PlacementRegistry>,
    pub replication_factor: usize,
    pub chunk_bytes: usize,
    pub epoch: u64,
}

pub fn new_extent_snapshot_store(
    cluster: Arc<ReplicatedExtentCluster>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    replication_factor: usize,
    epoch: u64,
) -> Arc<ExtentSnapshotStore> {
    Arc::new(ExtentSnapshotStore {
        cluster,
        meta,
        registry,
        replication_factor: replication_factor.max(1),
        chunk_bytes: DEFAULT_STREAM_CHUNK_BYTES,
        epoch,
    })
}

/// Write an immutable large snapshot in 256 KiB chunks to a fresh sealed 3-replica Extent.
/// Replaces any previous manifest for `(namespace, name)` and enqueues obsolete extents for O(1) GC.
pub async fn write_snapshot(
    store: &ExtentSnapshotStore,
    namespace: &str,
    name: &str,
    kind: &str,
    version: u64,
    fingerprint: u64,
    payload: &[u8],
) -> ExtentResult<SnapshotManifest> {
    let old = get_snapshot_manifest(&store.meta, namespace, name)?;
    let mut em = allocate_open_extent(
        &store.meta,
        &store.registry,
        store.replication_factor,
        store.cluster.local_node_id,
        store.epoch,
    )?;
    em.refcount = 1;
    put_extent_meta(&store.meta, &em)?;

    let step = store.chunk_bytes.max(4096);
    let required_acks = em.replicas.len().min(store.replication_factor);
    let mut chunks = Vec::with_capacity(payload.len().div_ceil(step).max(1));
    let mut pos = 0usize;
    while pos < payload.len() {
        let end = (pos + step).min(payload.len());
        let slice = replicated_append(
            &store.cluster,
            em.extent_id,
            store.epoch,
            &payload[pos..end],
            &em.replicas,
            required_acks,
        )
        .await?;
        chunks.push(ChunkRef {
            extent_id: em.extent_id,
            offset: slice.offset,
            len: slice.len,
            crc32c: slice.crc32c,
            replicas: em.replicas.clone(),
        });
        pos = end;
    }

    let stat = replicated_seal(&store.cluster, em.extent_id, store.epoch, &em.replicas).await?;
    em.state = ExtentState::Sealed;
    em.size = stat.len;
    em.live_bytes = payload.len() as u64;
    put_extent_meta(&store.meta, &em)?;

    let manifest = SnapshotManifest {
        namespace: namespace.to_string(),
        name: name.to_string(),
        kind: kind.to_string(),
        version,
        fingerprint,
        total_bytes: payload.len() as u64,
        crc32c: extent_crc32c(payload),
        created_ms: now_ms(),
        chunks,
    };
    put_snapshot_manifest(&store.meta, &manifest)?;

    if let Some(prev) = old {
        let mut seen = std::collections::HashSet::new();
        for c in &prev.chunks {
            if c.extent_id != em.extent_id && seen.insert(c.extent_id) {
                if let Some(mut old_em) = get_extent_meta(&store.meta, c.extent_id)? {
                    old_em.refcount = 0;
                    old_em.state = ExtentState::Deleting;
                    put_extent_meta(&store.meta, &old_em)?;
                }
                enqueue_gc(
                    &store.meta,
                    &GcQueueEntry {
                        extent_id: c.extent_id,
                        epoch: store.epoch,
                        replicas: c.replicas.clone(),
                        enqueued_ms: now_ms(),
                        reason: format!("snapshot_overwrite:{namespace}:{name}"),
                    },
                )?;
            }
        }
    }
    Ok(manifest)
}

/// Stream & CRC32C-verify a snapshot straight from Extent Store replicas (auto-failover).
pub async fn load_snapshot(
    store: &ExtentSnapshotStore,
    namespace: &str,
    name: &str,
    expected_fingerprint: Option<u64>,
) -> ExtentResult<Option<(SnapshotManifest, Vec<u8>)>> {
    let Some(manifest) = get_snapshot_manifest(&store.meta, namespace, name)? else {
        return Ok(None);
    };
    if let Some(want) = expected_fingerprint {
        if manifest.fingerprint != want {
            return Ok(None);
        }
    }
    let mut out = Vec::with_capacity(manifest.total_bytes as usize);
    for c in &manifest.chunks {
        let part = smart_read_range(
            &store.cluster,
            &store.meta,
            c.extent_id,
            c.offset,
            c.len as usize,
            Some(c.crc32c),
            &c.replicas,
        )
        .await?;
        out.extend_from_slice(&part);
    }
    let actual_crc = extent_crc32c(&out);
    if actual_crc != manifest.crc32c {
        return Err(ExtentError::ChecksumMismatch {
            extent_id: manifest.chunks.first().map_or(0, |c| c.extent_id),
            offset: 0,
            expected: manifest.crc32c,
            actual: actual_crc,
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
    store: &ExtentSnapshotStore,
    index_name: &str,
    field: &str,
    idx: &HnswIndex,
    corpus_hash: u64,
    version: u64,
) -> ExtentResult<SnapshotManifest> {
    let raw = encode_hnsw(idx, corpus_hash);
    write_snapshot(store, &format!("hnsw:{index_name}"), field, "hnsw", version, corpus_hash, &raw).await
}

/// Load & verify a persisted `HnswIndex` graph snapshot from Extent Store replicas.
pub async fn load_hnsw_snapshot(
    store: &ExtentSnapshotStore,
    index_name: &str,
    field: &str,
    expected_corpus_hash: Option<u64>,
) -> ExtentResult<Option<HnswIndex>> {
    let Some((_, raw)) = load_snapshot(store, &format!("hnsw:{index_name}"), field, expected_corpus_hash).await?
    else {
        return Ok(None);
    };
    let idx = decode_hnsw(&raw, expected_corpus_hash).map_err(ExtentError::Protocol)?;
    Ok(Some(idx))
}

/// Persist one immutable SQL columnar segment blob onto Extent Store.
pub async fn save_columnar_segment_snapshot(
    store: &ExtentSnapshotStore,
    table_id: u32,
    segment_id: u64,
    segment_bytes: &[u8],
) -> ExtentResult<SnapshotManifest> {
    let fp = u64::from(extent_crc32c(segment_bytes));
    write_snapshot(
        store,
        &format!("col:{table_id}"),
        &format!("seg_{segment_id:016x}"),
        "columnar",
        segment_id,
        fp,
        segment_bytes,
    )
    .await
}

/// Load one immutable SQL columnar segment blob from Extent Store replicas.
pub async fn load_columnar_segment_snapshot(
    store: &ExtentSnapshotStore,
    table_id: u32,
    segment_id: u64,
) -> ExtentResult<Option<Vec<u8>>> {
    let loaded = load_snapshot(store, &format!("col:{table_id}"), &format!("seg_{segment_id:016x}"), None).await?;
    Ok(loaded.map(|(_, bytes)| bytes))
}
