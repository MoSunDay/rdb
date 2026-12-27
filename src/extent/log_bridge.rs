//! Partition/queue segmented append-only log bridge over Multi-Node Extent Store (`22-4`).
//!
//! Stores zero payload in ORkv KV: payloads append directly to 3-replica Extent Store
//! segments (`SyncMode::Full` `fdatasync`, `RPO=0`), while ORkv Meta Plane holds only tiny
//! `LogSegmentMeta` descriptors. Supports automatic segment rollover + `seal`, sparse
//! offset indexing with failover hydration, EpochFence promotion, and O(1) truncation.

use std::sync::{Arc, Mutex};

use bytes::Bytes;

use super::log_codec::{encode_loge_frame, encode_loge_header, LOGE_HDR_LEN};
pub use super::log_codec::{stat_extent_any_replica, SparseIndexEntry};
use super::meta_plane::{get_extent_meta, put_extent_meta, ExtentMetaPlane};
use super::meta_schema::LogSegmentMeta;
use super::placement::{allocate_open_extent, PlacementRegistry};
use super::repl_client::{
    replicated_append, replicated_append_prebuilt_batch_ret, replicated_seal, replicated_unlink,
    ReplicatedExtentCluster,
};
use super::repl_proto::BATCH_WIRE_PREFIX_LEN;
use super::segment_codec::{encode_chunk_header, CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN};
use super::types::{
    extent_crc32c, ExtentError, ExtentId, ExtentResult, ExtentState,
    DEFAULT_SEGMENT_MAX_BYTES, MAX_EXTENT_FRAME_BYTES,
};

const META_CHECKPOINT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
struct LiveSegment {
    meta: LogSegmentMeta,
    bytes_written: u64,
    last_ckpt_bytes: u64,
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
    wire_pool: Mutex<Vec<Vec<u8>>>,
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
        .map(|meta| LiveSegment { meta, bytes_written: 0, last_ckpt_bytes: 0, hydrated: false, entries: Vec::new() })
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
        wire_pool: Mutex::new(Vec::new()),
    }
}

#[path = "log_bridge_read.rs"]
mod log_bridge_read;
pub use self::log_bridge_read::*;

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
    ensure_tail_hydrated(log).await?;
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
        persist_seg_meta(&seg_meta)?;
        let live = LiveSegment {
            meta: seg_meta,
            bytes_written: FILE_HEADER_LEN,
            last_ckpt_bytes: FILE_HEADER_LEN,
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

/// One item in a coalesced multi-batch wave (`24-1`).
pub struct WaveAppendItem {
    pub record_count: u32,
    pub ts_min: i64,
    pub ts_max: i64,
    pub payload: Vec<u8>,
}

/// Commit a wave of `items` into 3-replica Extent Store with ONE parallel `OP_APPEND_BATCH_AT`
/// (`1x fdatasync` across all 3 nodes, `RPO=0`) and ONE wave-end `LogSegmentMeta` checkpoint.
pub async fn append_batches_wave<F, S>(
    log: &ExtentSegmentedLog,
    items: Vec<WaveAppendItem>,
    stamp_payload: S,
    persist_seg_meta: F,
) -> ExtentResult<Vec<AppendedEntry>>
where
    S: Fn(&mut [u8], u64, u64),
    F: Fn(&LogSegmentMeta) -> ExtentResult<()>,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    ensure_tail_hydrated(log).await?;
    let frame_oh = (CHUNK_HEADER_LEN + LOGE_HDR_LEN + CHUNK_TRAILER_LEN) as u64;
    let wave_bytes: u64 = items.iter().map(|it| frame_oh + it.payload.len() as u64).sum();

    let (epoch, start_offset, need_roll, old_active) = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = st.segments.last();
        let roll = match active {
            None => true,
            Some(s) if s.meta.sealed => true,
            Some(s) => s.bytes_written > 0 && s.bytes_written + wave_bytes > log.segment_max_bytes,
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
            base_offset: start_offset,
            end_offset: start_offset,
            min_ts: items[0].ts_min,
            max_ts: items[0].ts_max,
            sealed: false,
            epoch,
        };
        persist_seg_meta(&seg_meta)?;
        (
            em.extent_id,
            em.replicas,
            Some(LiveSegment { meta: seg_meta, bytes_written: FILE_HEADER_LEN, last_ckpt_bytes: FILE_HEADER_LEN, hydrated: true, entries: Vec::new() }),
        )
    } else {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let last = st.segments.last().ok_or_else(|| ExtentError::Io("missing active segment".into()))?;
        (last.meta.extent_id, last.meta.replicas.clone(), None)
    };

    if wave_bytes as usize > MAX_EXTENT_FRAME_BYTES {
        return Err(ExtentError::InvalidArg("wave exceeds 32 MiB frame limit".into()));
    }
    let mut wire = log.wire_pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop().unwrap_or_default();
    wire.clear();
    let need_cap = BATCH_WIRE_PREFIX_LEN + wave_bytes as usize + 4;
    if wire.capacity() < need_cap { wire.reserve(need_cap); }
    wire.resize(BATCH_WIRE_PREFIX_LEN, 0);
    let mut payload_lens = Vec::with_capacity(items.len());
    let mut crcs = Vec::with_capacity(items.len());
    let mut bounds = Vec::with_capacity(items.len());
    let mut cur_off = start_offset;
    for it in &items {
        if it.record_count == 0 {
            return Err(ExtentError::InvalidArg("record_count must be >= 1".into()));
        }
        let xchk_start = wire.len();
        let loge_len = LOGE_HDR_LEN + it.payload.len();
        wire.resize(xchk_start + CHUNK_HEADER_LEN, 0);
        let loge_start = wire.len();
        let lhdr = encode_loge_header(cur_off, it.record_count, it.ts_min, it.ts_max, it.payload.len() as u32);
        wire.extend_from_slice(&lhdr);
        let pay_start = wire.len();
        wire.extend_from_slice(&it.payload);
        let pay_end = wire.len();
        stamp_payload(&mut wire[pay_start..pay_end], cur_off, epoch);
        let pcrc = extent_crc32c(&wire[loge_start..pay_end]);
        let chdr = encode_chunk_header(epoch, loge_len as u32, pcrc);
        let hcrc = extent_crc32c(&chdr);
        wire[xchk_start..loge_start].copy_from_slice(&chdr);
        wire.extend_from_slice(&hcrc.to_le_bytes());
        payload_lens.push(loge_len as u32);
        crcs.push(pcrc);
        let end_off = cur_off.saturating_add(u64::from(it.record_count));
        bounds.push((cur_off, end_off, it.ts_min, it.ts_max));
        cur_off = end_off;
    }

    let required_acks = replicas.len().min(log.replication_factor);
    let (res_w, rec_w) = replicated_append_prebuilt_batch_ret(
        &log.cluster, extent_id, epoch, wire, &payload_lens, &crcs, &replicas, required_acks, true, false,
    ).await;
    if rec_w.capacity() > 0 && rec_w.capacity() <= 8 * 1024 * 1024 {
        let mut wp = log.wire_pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if wp.len() < 4 { wp.push(rec_w); }
    }
    let slices = match res_w {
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

    let mut out = Vec::with_capacity(slices.len());
    let updated_meta = {
        let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(fresh) = pending_seg {
            st.segments.push(fresh);
        }
        st.next_offset = cur_off;
        let last = st.segments.last_mut().ok_or_else(|| ExtentError::Io("missing active segment".into()))?;
        for (idx, (sl, (bo, eo, tmin, tmax))) in slices.iter().zip(bounds.iter()).enumerate() {
            if last.meta.end_offset == last.meta.base_offset {
                last.meta.min_ts = *tmin;
            } else {
                last.meta.min_ts = last.meta.min_ts.min(*tmin);
            }
            last.meta.max_ts = last.meta.max_ts.max(*tmax);
            last.meta.end_offset = *eo;
            last.bytes_written = sl.offset + u64::from(sl.len) + CHUNK_TRAILER_LEN as u64;
            last.entries.push(SparseIndexEntry {
                base_offset: *bo,
                end_offset: *eo,
                data_offset: sl.offset,
                frame_len: sl.len,
                crc32c: sl.crc32c,
                ts_min: *tmin,
                ts_max: *tmax,
            });
            out.push(AppendedEntry {
                extent_id,
                base_offset: *bo,
                end_offset: *eo,
                data_offset: sl.offset,
                rolled_segment: rolled_segment && idx == 0,
            });
        }
        let need_ckpt = last.bytes_written.saturating_sub(last.last_ckpt_bytes) >= META_CHECKPOINT_BYTES;
        if need_ckpt {
            last.last_ckpt_bytes = last.bytes_written;
            Some(last.meta.clone())
        } else {
            None
        }
    };
    if let Some(m) = updated_meta {
        persist_seg_meta(&m)?;
    }
    Ok(out)
}

/// Seal the active unsealed tail segment (if any) so `Queue.Purge` / `Queue.Delete` can
/// immediately reclaim its `.ext` files via `truncate_before` + `drain_orphan_gc_queue` (`34-2`).
pub async fn seal_active_segment_for_purge(log: &ExtentSegmentedLog) -> ExtentResult<bool> {
    let active_opt = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.segments
            .last()
            .filter(|s| !s.meta.sealed)
            .map(|s| (st.epoch, s.meta.clone()))
    };
    let Some((epoch, seal_meta)) = active_opt else {
        return Ok(false);
    };
    let st_seal = replicated_seal(&log.cluster, seal_meta.extent_id, epoch, &seal_meta.replicas).await?;
    if let Some(mut em) = get_extent_meta(&log.meta, seal_meta.extent_id)? {
        em.state = ExtentState::Sealed;
        em.size = st_seal.len;
        put_extent_meta(&log.meta, &em)?;
    }
    let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(last) = st.segments.last_mut().filter(|s| s.meta.extent_id == seal_meta.extent_id) {
        last.meta.sealed = true;
    }
    Ok(true)
}
