//! Segmented log read, hydration, truncation & leader fence helpers split from `extent::log_bridge` (`29-3`).

use bytes::Bytes;

use super::super::log_codec::{
    hydrate_segment_index, parse_loge_header, SparseIndexEntry, LOGE_HDR_LEN,
};
use super::super::meta_plane::{get_extent_meta, put_extent_meta};
use super::super::meta_schema::LogSegmentMeta;
use super::super::read_router::smart_read_range;
use super::super::repl_client::replicated_fence_epoch;
use super::super::types::{ExtentError, ExtentId, ExtentResult, ExtentState, ReplicaTarget};
use super::{ExtentSegmentedLog, FetchRangeResult, FetchedBatch, LiveSegment, TruncateReport};

pub fn log_bounds_snapshot(log: &ExtentSegmentedLog) -> (u64, u64, u64, usize) {
    let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    (st.log_start_offset, st.next_offset, st.epoch, st.segments.len())
}

/// Hydrate an unhydrated tail segment from `.ext` replicas after crash/restart (`RPO=0`).
/// Steady-state fast path does only a single in-memory boolean check with zero I/O.
pub async fn ensure_tail_hydrated(log: &ExtentSegmentedLog) -> ExtentResult<u64> {
    let tail_meta = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match st.segments.last() {
            Some(last) if !last.hydrated => Some((st.segments.len() - 1, last.meta.clone())),
            _ => return Ok(st.next_offset),
        }
    };
    if let Some((idx, meta)) = tail_meta {
        let (sz, entries) = hydrate_segment_index(&log.cluster, &log.meta, &meta).await?;
        let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut bumped = None;
        if let Some(seg) = st.segments.get_mut(idx).filter(|s| s.meta.extent_id == meta.extent_id) {
            if let Some(first_e) = entries.first() {
                if seg.meta.min_ts == 0 {
                    seg.meta.min_ts = first_e.ts_min;
                }
            }
            if let Some(last_e) = entries.last() {
                seg.meta.end_offset = seg.meta.end_offset.max(last_e.end_offset);
                seg.meta.max_ts = seg.meta.max_ts.max(last_e.ts_max);
                bumped = Some(seg.meta.end_offset);
            }
            seg.bytes_written = sz;
            seg.last_ckpt_bytes = sz;
            seg.entries = entries;
            seg.hydrated = true;
        }
        if let Some(n) = bumped {
            st.next_offset = st.next_offset.max(n);
        }
        return Ok(st.next_offset);
    }
    Ok(log_bounds_snapshot(log).1)
}

/// Fetch raw batches starting at `from_offset` directly from Extent Store (bypassing KV cache).
pub async fn fetch_range(
    log: &ExtentSegmentedLog,
    from_offset: u64,
    max_bytes: usize,
) -> ExtentResult<FetchRangeResult> {
    let budget = max_bytes.max(1);
    ensure_tail_hydrated(log).await?;
    let (hwm, log_start, candidates): (u64, u64, Vec<(usize, LogSegmentMeta, bool)>) = {
        let st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cands = st
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.hydrated || s.meta.end_offset > from_offset)
            .map(|(i, s)| (i, s.meta.clone(), s.hydrated))
            .collect();
        (st.next_offset, st.log_start_offset, cands)
    };
    for (idx, meta, hydrated) in &candidates {
        if !*hydrated {
            let (sz, entries) = hydrate_segment_index(&log.cluster, &log.meta, meta).await?;
            let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut bumped = None;
            if let Some(seg) = st.segments.get_mut(*idx).filter(|s| s.meta.extent_id == meta.extent_id) {
                if let Some(last_e) = entries.last() {
                    seg.meta.end_offset = seg.meta.end_offset.max(last_e.end_offset);
                    bumped = Some(seg.meta.end_offset);
                }
                seg.bytes_written = sz;
                seg.entries = entries;
                seg.hydrated = true;
            }
            if let Some(n) = bumped {
                st.next_offset = st.next_offset.max(n);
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
    let start_off = reloaded_segments.first().map_or(0, |s| s.base_offset);
    let mut hydrated = Vec::with_capacity(reloaded_segments.len());
    for mut seg in reloaded_segments {
        seg.epoch = new_epoch;
        let (sz, entries) = hydrate_segment_index(&log.cluster, &log.meta, &seg).await?;
        if let Some(last_e) = entries.last() {
            seg.end_offset = seg.end_offset.max(last_e.end_offset);
            seg.max_ts = seg.max_ts.max(last_e.ts_max);
        }
        if let Some(first_e) = entries.first() {
            if seg.min_ts == 0 {
                seg.min_ts = first_e.ts_min;
            }
        }
        hydrated.push(LiveSegment { meta: seg, bytes_written: sz, last_ckpt_bytes: sz, hydrated: true, entries });
    }
    let next_off = hydrated.last().map_or(0, |s| s.meta.end_offset);
    let mut st = log.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    st.epoch = new_epoch;
    st.log_start_offset = start_off;
    st.next_offset = next_off;
    st.segments = hydrated;
    Ok(next_off)
}

