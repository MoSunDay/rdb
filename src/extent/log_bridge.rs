//! Partition/queue segmented append-only log bridge over Multi-Node Extent Store (`22-4`).
//!
//! Stores zero payload in ORkv KV: payloads append directly to 3-replica Extent Store
//! segments (`SyncMode::Full` `fdatasync`, `RPO=0`), while ORkv Meta Plane holds only tiny
//! `LogSegmentMeta` descriptors. Supports automatic segment rollover + `seal`, sparse
//! offset indexing with failover hydration, EpochFence promotion, and O(1) truncation.

use std::sync::{Arc, Mutex};

use bytes::Bytes;

use super::log_codec::{
    encode_loge_frame, hydrate_segment_index, parse_loge_header, LOGE_HDR_LEN,
};
pub use super::log_codec::{stat_extent_any_replica, SparseIndexEntry};
use super::meta_plane::{get_extent_meta, put_extent_meta, ExtentMetaPlane};
use super::meta_schema::LogSegmentMeta;
use super::placement::{allocate_open_extent, PlacementRegistry};
use super::read_router::smart_read_range;
use super::repl_client::{
    replicated_append, replicated_fence_epoch, replicated_seal, replicated_unlink,
    ReplicatedExtentCluster,
};
use super::segment_codec::{CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN};
use super::types::{
    ExtentError, ExtentId, ExtentResult, ExtentState, ReplicaTarget, DEFAULT_SEGMENT_MAX_BYTES,
};

#[derive(Debug, Clone)]
struct LiveSegment {
    meta: LogSegmentMeta,
    bytes_written: u64,
    hydrated: bool,
    entries: Vec<SparseIndexEntry>,
}

struct LogBridgeState {
    epoch: u64,
    next_offset: u64,
    log_start_offset: u64,
    segments: Vec<LiveSegment>,
}

/// Result of one replicated batch append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendedEntry {
    pub extent_id: ExtentId,
    pub base_offset: u64,
    pub end_offset: u64,
    pub data_offset: u64,
    pub rolled_segment: bool,
}

/// One fetched raw payload batch straight from the Extent Store (zero KV read).
#[derive(Debug, Clone)]
pub struct FetchedBatch {
    pub base_offset: u64,
    pub end_offset: u64,
    pub ts_min: i64,
    pub ts_max: i64,
    pub payload: Bytes,
}

#[derive(Debug, Clone)]
pub struct FetchRangeResult {
    pub batches: Vec<FetchedBatch>,
    pub hwm: u64,
    pub log_start_offset: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TruncateReport {
    pub deleted_segments: usize,
    pub deleted_extents: Vec<ExtentId>,
    pub log_start_offset: u64,
}

/// Multi-node segmented log backed by `ReplicatedExtentCluster` + `ExtentMetaPlane`.
pub struct ExtentSegmentedLog {
    pub stream_id: String,
    pub cluster: Arc<ReplicatedExtentCluster>,
    pub meta: Arc<ExtentMetaPlane>,
    pub registry: Arc<PlacementRegistry>,
    pub replication_factor: usize,
    pub segment_max_bytes: u64,
    state: Mutex<LogBridgeState>,
}

/// Construct an [`ExtentSegmentedLog`] initialized from ORkv Meta Plane segments.
#[allow(clippy::too_many_arguments)]
pub fn open_segmented_log(
    stream_id: impl Into<String>,
    cluster: Arc<ReplicatedExtentCluster>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    replication_factor: usize,
    epoch: u64,
    segment_max_bytes: u64,
    mut initial_segments: Vec<LogSegmentMeta>,
) -> ExtentSegmentedLog {
    initial_segments.sort_by_key(|s| s.base_offset);
    let log_start_offset = initial_segments.first().map_or(0, |s| s.base_offset);
    let next_offset = initial_segments.last().map_or(0, |s| s.end_offset);
    let segments = initial_segments
        .into_iter()
        .map(|meta| LiveSegment { meta, bytes_written: 0, hydrated: false, entries: Vec::new() })
        .collect();
    ExtentSegmentedLog {
        stream_id: stream_id.into(),
        cluster,
        meta,
        registry,
        replication_factor: replication_factor.max(1),
        segment_max_bytes: if segment_max_bytes == 0 {
            DEFAULT_SEGMENT_MAX_BYTES
        } else {
            segment_max_bytes
        },
        state: Mutex::new(LogBridgeState { epoch, next_offset, log_start_offset, segments }),
    }
}

pub fn log_bounds_snapshot(log: &ExtentSegmentedLog) -> (u64, u64, u64, usize) {
    let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    (st.log_start_offset, st.next_offset, st.epoch, st.segments.len())
}

/// Append one batch (`record_count >= 1`) to 3-replica Extent Store (`RPO=0`), rolling & sealing on limit.
pub async fn append_batch<F>(
    log: &ExtentSegmentedLog,
    record_count: u32,
    ts_min: i64,
    ts_max: i64,
    payload: &[u8],
    persist_seg_meta: F,
) -> ExtentResult<AppendedEntry>
where
    F: Fn(&LogSegmentMeta) -> ExtentResult<()>,
{
    if record_count == 0 {
        return Err(ExtentError::InvalidArg("record_count must be >= 1".into()));
    }
    let frame_overhead = (CHUNK_HEADER_LEN + LOGE_HDR_LEN + CHUNK_TRAILER_LEN) as u64;
    let need_bytes = frame_overhead + payload.len() as u64;
    let (epoch, base_offset, need_roll, old_active) = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = st.segments.last();
        let roll = match active {
            None => true,
            Some(s) if s.meta.sealed => true,
            Some(s) => s.bytes_written > 0 && s.bytes_written + need_bytes > log.segment_max_bytes,
        };
        let old = if roll { active.filter(|s| !s.meta.sealed).map(|s| s.meta.clone()) } else { None };
        (st.epoch, st.next_offset, roll, old)
    };

    let mut rolled_segment = false;
    if let Some(mut seal_meta) = old_active {
        let st_seal = replicated_seal(&log.cluster, seal_meta.extent_id, epoch, &seal_meta.replicas).await?;
        seal_meta.sealed = true;
        if let Some(mut em) = get_extent_meta(&log.meta, seal_meta.extent_id)? {
            em.state = ExtentState::Sealed;
            em.size = st_seal.len;
            put_extent_meta(&log.meta, &em)?;
        }
        persist_seg_meta(&seal_meta)?;
        let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last) = st.segments.last_mut().filter(|s| s.meta.extent_id == seal_meta.extent_id) {
            last.meta.sealed = true;
        }
        rolled_segment = true;
    }

    let (extent_id, replicas, pending_seg) = if need_roll {
        let mut em = allocate_open_extent(
            &log.meta, &log.registry, log.replication_factor, log.cluster.local_node_id, epoch,
        )?;
        em.refcount = 1;
        put_extent_meta(&log.meta, &em)?;
        let seg_meta = LogSegmentMeta {
            extent_id: em.extent_id,
            replicas: em.replicas.clone(),
            base_offset,
            end_offset: base_offset,
            min_ts: ts_min,
            max_ts: ts_max,
            sealed: false,
            epoch,
        };
        let live = LiveSegment {
            meta: seg_meta,
            bytes_written: FILE_HEADER_LEN,
            hydrated: true,
            entries: Vec::new(),
        };
        (em.extent_id, em.replicas, Some(live))
    } else {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let last = st.segments.last().ok_or_else(|| ExtentError::Io("missing active segment".into()))?;
        (last.meta.extent_id, last.meta.replicas.clone(), None)
    };

    let wire = encode_loge_frame(base_offset, record_count, ts_min, ts_max, payload);
    let required_acks = replicas.len().min(log.replication_factor);
    let slice = match replicated_append(&log.cluster, extent_id, epoch, &wire, &replicas, required_acks).await {
        Ok(s) => s,
        Err(e) => {
            if pending_seg.is_some() {
                if let Some(mut em) = get_extent_meta(&log.meta, extent_id).ok().flatten() {
                    em.refcount = 0;
                    em.state = ExtentState::Deleting;
                    let _ = put_extent_meta(&log.meta, &em);
                }
                let _ = replicated_unlink(&log.cluster, extent_id, epoch, &replicas).await;
            }
            return Err(e);
        }
    };
    let end_offset = base_offset.saturating_add(u64::from(record_count));

    let updated_meta = {
        let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(fresh) = pending_seg {
            st.segments.push(fresh);
        }
        st.next_offset = end_offset;
        let last = st.segments.last_mut().ok_or_else(|| ExtentError::Io("missing active segment".into()))?;
        if last.meta.end_offset == last.meta.base_offset {
            last.meta.min_ts = ts_min;
        } else {
            last.meta.min_ts = last.meta.min_ts.min(ts_min);
        }
        last.meta.max_ts = last.meta.max_ts.max(ts_max);
        last.meta.end_offset = end_offset;
        last.bytes_written = slice.offset + u64::from(slice.len) + CHUNK_TRAILER_LEN as u64;
        last.entries.push(SparseIndexEntry {
            base_offset,
            end_offset,
            data_offset: slice.offset,
            frame_len: slice.len,
            crc32c: slice.crc32c,
            ts_min,
            ts_max,
        });
        last.meta.clone()
    };
    persist_seg_meta(&updated_meta)?;
    Ok(AppendedEntry { extent_id, base_offset, end_offset, data_offset: slice.offset, rolled_segment })
}

/// Fetch raw batches starting at `from_offset` directly from Extent Store (bypassing KV cache).
pub async fn fetch_range(
    log: &ExtentSegmentedLog,
    from_offset: u64,
    max_bytes: usize,
) -> ExtentResult<FetchRangeResult> {
    let budget = max_bytes.max(1);
    let (hwm, log_start, candidates): (u64, u64, Vec<(usize, LogSegmentMeta, bool)>) = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cands = st
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.meta.end_offset > from_offset)
            .map(|(i, s)| (i, s.meta.clone(), s.hydrated))
            .collect();
        (st.next_offset, st.log_start_offset, cands)
    };
    for (idx, meta, hydrated) in &candidates {
        if !*hydrated {
            let (sz, entries) = hydrate_segment_index(&log.cluster, &log.meta, meta).await?;
            let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(seg) = st.segments.get_mut(*idx).filter(|s| s.meta.extent_id == meta.extent_id) {
                seg.bytes_written = sz;
                seg.entries = entries;
                seg.hydrated = true;
            }
        }
    }
    let reads: Vec<(ExtentId, Vec<ReplicaTarget>, SparseIndexEntry)> = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut plan = Vec::new();
        let mut acc = 0usize;
        for seg in &st.segments {
            if seg.meta.end_offset <= from_offset {
                continue;
            }
            for e in &seg.entries {
                if e.end_offset <= from_offset {
                    continue;
                }
                let pl = (e.frame_len as usize).saturating_sub(LOGE_HDR_LEN);
                if !plan.is_empty() && acc + pl > budget {
                    break;
                }
                acc += pl;
                plan.push((seg.meta.extent_id, seg.meta.replicas.clone(), e.clone()));
            }
            if acc >= budget {
                break;
            }
        }
        plan
    };
    let mut batches = Vec::with_capacity(reads.len());
    for (eid, reps, e) in reads {
        let raw = smart_read_range(
            &log.cluster, &log.meta, eid, e.data_offset, e.frame_len as usize, Some(e.crc32c), &reps,
        )
        .await?;
        let (_, _, _, _, pl_len) = parse_loge_header(&raw)?;
        let end = LOGE_HDR_LEN + pl_len as usize;
        let slice = raw.get(LOGE_HDR_LEN..end).ok_or_else(|| ExtentError::Protocol("short LOGE body".into()))?;
        batches.push(FetchedBatch {
            base_offset: e.base_offset,
            end_offset: e.end_offset,
            ts_min: e.ts_min,
            ts_max: e.ts_max,
            payload: Bytes::copy_from_slice(slice),
        });
    }
    Ok(FetchRangeResult { batches, hwm, log_start_offset: log_start })
}

/// O(1) whole-segment truncation: deletes sealed segment Meta & enqueues async replica unlink.
pub async fn truncate_before<F>(
    log: &ExtentSegmentedLog,
    new_start_offset: u64,
    delete_seg_meta: F,
) -> ExtentResult<TruncateReport>
where
    F: Fn(&LogSegmentMeta) -> ExtentResult<()>,
{
    let to_drop: Vec<LogSegmentMeta> = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.segments
            .iter()
            .filter(|s| s.meta.sealed && s.meta.end_offset <= new_start_offset)
            .map(|s| s.meta.clone())
            .collect()
    };
    let mut deleted_extents = Vec::with_capacity(to_drop.len());
    for seg in &to_drop {
        if let Some(mut em) = get_extent_meta(&log.meta, seg.extent_id)? {
            em.refcount = 0;
            em.state = ExtentState::Deleting;
            put_extent_meta(&log.meta, &em)?;
        }
        delete_seg_meta(seg)?;
        deleted_extents.push(seg.extent_id);
    }
    let log_start_offset = {
        let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.segments.retain(|s| !deleted_extents.contains(&s.meta.extent_id));
        st.log_start_offset = st.log_start_offset.max(new_start_offset.min(st.next_offset));
        st.log_start_offset
    };
    Ok(TruncateReport { deleted_segments: deleted_extents.len(), deleted_extents, log_start_offset })
}

/// Fence all replicas at `new_epoch` and promote this node as authoritative leader (`RPO=0`).
pub async fn fence_and_promote_leader(
    log: &ExtentSegmentedLog,
    new_epoch: u64,
    mut reloaded_segments: Vec<LogSegmentMeta>,
) -> ExtentResult<u64> {
    reloaded_segments.sort_by_key(|s| s.base_offset);
    for seg in &reloaded_segments {
        let _ = replicated_fence_epoch(&log.cluster, seg.extent_id, new_epoch, &seg.replicas).await?;
    }
    let next_off = reloaded_segments.last().map_or(0, |s| s.end_offset);
    let start_off = reloaded_segments.first().map_or(0, |s| s.base_offset);
    let mut hydrated = Vec::with_capacity(reloaded_segments.len());
    for mut seg in reloaded_segments {
        seg.epoch = new_epoch;
        let (sz, entries) = hydrate_segment_index(&log.cluster, &log.meta, &seg).await?;
        hydrated.push(LiveSegment { meta: seg, bytes_written: sz, hydrated: true, entries });
    }
    let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    st.epoch = new_epoch;
    st.log_start_offset = start_off;
    st.next_offset = next_off;
    st.segments = hydrated;
    Ok(next_off)
}
