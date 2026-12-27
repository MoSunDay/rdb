//! Local extent batch I/O, seal, fence, lock-free range read & unlink split from `extent::local_store` (`29-3`).

use std::fs;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::super::dir_sync::{trigger_dir_sync, wait_dir_sync};
use super::super::segment_codec::{
    encode_file_header, extent_path, map_io, validate_packed_frames, FILE_HEADER_LEN,
};
use super::super::types::{
    extent_crc32c, ExtentError, ExtentId, ExtentResult, ExtentStat, ExtentState, SyncMode,
    MAX_EXTENT_FRAME_BYTES,
};
use super::{
    check_write_fence, coalesce_sync, get_or_create_extent, wait_earlier_writes, LocalExtentStore,
    PendingWriteToken,
};

/// Single-shot create + write + seal for a brand-new leader extent (called after flushing
/// remote TCP sockets so Leader & Followers enter `open+pwrite+fdatasync+dir_sync` in lockstep, `27-1`).
pub(crate) fn local_has_extent(store: &LocalExtentStore, extent_id: ExtentId) -> bool { store.extents.contains_key(&extent_id) }

pub(crate) fn local_create_and_seal_batch(
    store: &LocalExtentStore,
    extent_id: ExtentId,
    epoch: u64,
    chunk_count: u32,
    raw_frames: &[u8],
    sync: bool,
) -> ExtentResult<()> {
    let handle = get_or_create_extent(store, extent_id, epoch)?;
    check_write_fence(&handle, epoch)?;
    let end_off = FILE_HEADER_LEN + raw_frames.len() as u64;
    {
        let mut cur = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if end_off > cur.write_off { cur.write_off = end_off; }
        cur.chunk_count += u64::from(chunk_count);
    }
    handle.file.write_all_at(raw_frames, FILE_HEADER_LEN).map_err(map_io)?;
    let eff_ep = handle.epoch.fetch_max(epoch, Ordering::AcqRel).max(epoch);
    handle.state.store(ExtentState::Sealed as u8, Ordering::Release);
    handle.file.write_all_at(&encode_file_header(extent_id, eff_ep, ExtentState::Sealed), 0).map_err(map_io)?;
    if sync {
        coalesce_sync(store, &handle)?;
    }
    handle.durable_len.fetch_max(end_off, Ordering::AcqRel);
    Ok(())
}

/// Follower batch append at exact `base_frame_off` with optional deferred sync (`24-2`).
#[allow(clippy::too_many_arguments)]
pub fn local_append_batch_at_opts(
    store: &LocalExtentStore, extent_id: ExtentId, epoch: u64, base_frame_off: u64,
    chunk_count: u32, raw_frames: &[u8], sync: bool, seal_after: bool,
) -> ExtentResult<()> {
    if base_frame_off < FILE_HEADER_LEN || raw_frames.is_empty() || raw_frames.len() > MAX_EXTENT_FRAME_BYTES {
        return Err(ExtentError::InvalidArg("invalid append_batch_at bounds".into()));
    }
    validate_packed_frames(extent_id, base_frame_off, chunk_count, raw_frames)?;
    let handle = get_or_create_extent(store, extent_id, epoch)?;
    check_write_fence(&handle, epoch)?;
    let end_off = base_frame_off + raw_frames.len() as u64;
    let token = {
        let mut cur = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        check_write_fence(&handle, epoch)?;
        if end_off > cur.write_off { cur.write_off = end_off; }
        cur.chunk_count += u64::from(chunk_count);
        handle.pending_writes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(base_frame_off);
        PendingWriteToken { handle: Arc::clone(&handle), off: base_frame_off }
    };
    let wres = handle.file.write_all_at(raw_frames, base_frame_off).map_err(map_io);
    drop(token);
    wres?;
    if sync || seal_after {
        wait_earlier_writes(&handle, end_off);
        if seal_after {
            let eff_ep = handle.epoch.fetch_max(epoch, Ordering::AcqRel).max(epoch);
            handle.state.store(ExtentState::Sealed as u8, Ordering::Release);
            handle.file.write_all_at(&encode_file_header(extent_id, eff_ep, ExtentState::Sealed), 0).map_err(map_io)?;
        }
        coalesce_sync(store, &handle)?;
        handle.durable_len.fetch_max(end_off, Ordering::AcqRel);
    }
    Ok(())
}

pub fn local_append_batch_at(
    store: &LocalExtentStore, extent_id: ExtentId, epoch: u64, base_frame_off: u64, chunk_count: u32, raw_frames: &[u8],
) -> ExtentResult<()> {
    local_append_batch_at_opts(store, extent_id, epoch, base_frame_off, chunk_count, raw_frames, true, false)
}

/// Explicit zero-hole `fdatasync` barrier for an extent segment (`OP_SYNC`, `RPO=0`).
pub fn local_sync_extent(store: &LocalExtentStore, extent_id: ExtentId, epoch: u64) -> ExtentResult<()> {
    let handle = store.extents.get(&extent_id).map(|e| Arc::clone(e.value())).ok_or(ExtentError::NotFound(extent_id))?;
    check_write_fence(&handle, epoch)?;
    let cur_off = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner).write_off;
    wait_earlier_writes(&handle, cur_off);
    coalesce_sync(store, &handle)?;
    handle.durable_len.fetch_max(cur_off, Ordering::AcqRel);
    Ok(())
}

/// Advance `EpochFence` floor on `extent_id` (fencing out stale leaders).
pub fn local_fence_epoch(store: &LocalExtentStore, extent_id: ExtentId, new_epoch: u64) -> ExtentResult<u64> {
    let handle = get_or_create_extent(store, extent_id, new_epoch)?;
    let eff = handle.epoch.fetch_max(new_epoch, Ordering::AcqRel).max(new_epoch);
    let st = ExtentState::from_u8(handle.state.load(Ordering::Acquire)).unwrap_or(ExtentState::Open);
    let hdr = encode_file_header(extent_id, eff, st);
    handle.file.write_all_at(&hdr, 0).map_err(map_io)?;
    coalesce_sync(store, &handle)?;
    Ok(eff)
}

/// Seal `extent_id` permanently (rejects all future appends; safe for immutable reads & EC).
pub fn local_seal(store: &LocalExtentStore, extent_id: ExtentId, epoch: u64) -> ExtentResult<ExtentStat> {
    let handle = store.extents.get(&extent_id).map(|e| Arc::clone(e.value())).ok_or(ExtentError::NotFound(extent_id))?;
    let cur_ep = handle.epoch.load(Ordering::Acquire);
    if epoch < cur_ep {
        return Err(ExtentError::StaleEpoch { current_epoch: cur_ep, req_epoch: epoch });
    }
    let eff_ep = cur_ep.max(epoch);
    handle.epoch.store(eff_ep, Ordering::Release);
    handle.state.store(ExtentState::Sealed as u8, Ordering::Release);
    let cur_off = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner).write_off;
    wait_earlier_writes(&handle, cur_off);
    let hdr = encode_file_header(extent_id, eff_ep, ExtentState::Sealed);
    handle.file.write_all_at(&hdr, 0).map_err(map_io)?;
    coalesce_sync(store, &handle)?;
    handle.durable_len.fetch_max(cur_off, Ordering::AcqRel);
    local_stat(store, extent_id)
}

/// Lock-free `FileExt::read_at` Range Read directly from segment file (optional CRC32C check).
pub fn local_read_range(store: &LocalExtentStore, extent_id: ExtentId, offset: u64, len: usize, expected_crc: Option<u32>) -> ExtentResult<Vec<u8>> {
    if len > MAX_EXTENT_FRAME_BYTES {
        return Err(ExtentError::InvalidArg("read_range exceeds 32 MiB".into()));
    }
    let handle = store.extents.get(&extent_id).map(|e| Arc::clone(e.value())).ok_or(ExtentError::NotFound(extent_id))?;
    let avail = handle.durable_len.load(Ordering::Acquire);
    if offset.saturating_add(len as u64) > avail {
        return Err(ExtentError::OutOfRange { extent_id, offset, len: len as u64, avail });
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        handle.file.read_exact_at(&mut buf, offset).map_err(map_io)?;
    }
    if let Some(want) = expected_crc {
        let actual = extent_crc32c(&buf);
        if actual != want {
            return Err(ExtentError::ChecksumMismatch { extent_id, offset, expected: want, actual });
        }
    }
    Ok(buf)
}

/// Zero-allocation `FileExt::read_exact_at` straight into caller's pre-allocated slice (`27-1`).
pub fn local_read_into_slice(
    store: &LocalExtentStore,
    extent_id: ExtentId,
    offset: u64,
    dst: &mut [u8],
    expected_crc: Option<u32>,
) -> ExtentResult<()> {
    if dst.len() > MAX_EXTENT_FRAME_BYTES {
        return Err(ExtentError::InvalidArg("read_range exceeds 32 MiB".into()));
    }
    let handle = store.extents.get(&extent_id).map(|e| Arc::clone(e.value())).ok_or(ExtentError::NotFound(extent_id))?;
    let avail = handle.durable_len.load(Ordering::Acquire);
    if offset.saturating_add(dst.len() as u64) > avail {
        return Err(ExtentError::OutOfRange { extent_id, offset, len: dst.len() as u64, avail });
    }
    if !dst.is_empty() {
        handle.file.read_exact_at(dst, offset).map_err(map_io)?;
    }
    if let Some(want) = expected_crc {
        let actual = extent_crc32c(dst);
        if actual != want {
            return Err(ExtentError::ChecksumMismatch { extent_id, offset, expected: want, actual });
        }
    }
    Ok(())
}

/// O(1) whole-segment deletion (`unlink` + dir fsync).
pub fn local_unlink(store: &LocalExtentStore, extent_id: ExtentId, epoch: u64) -> ExtentResult<()> {
    if let Some(entry) = store.extents.get(&extent_id) {
        let cur = entry.value().epoch.load(Ordering::Acquire);
        if epoch < cur {
            return Err(ExtentError::StaleEpoch { current_epoch: cur, req_epoch: epoch });
        }
        entry.value().state.store(ExtentState::Deleting as u8, Ordering::Release);
    }
    store.extents.remove(&extent_id);
    let path = extent_path(&store.root, extent_id);
    if path.exists() {
        fs::remove_file(&path).map_err(map_io)?;
        if store.cfg.sync_mode == SyncMode::Full {
            let _ = wait_dir_sync(&store.dir_syncer, trigger_dir_sync(&store.dir_syncer));
        }
    }
    Ok(())
}

/// Query metadata stat for one local Extent segment.
pub fn local_stat(store: &LocalExtentStore, extent_id: ExtentId) -> ExtentResult<ExtentStat> {
    let handle = store.extents.get(&extent_id).map(|e| Arc::clone(e.value())).ok_or(ExtentError::NotFound(extent_id))?;
    let cur = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(ExtentStat {
        extent_id,
        state: ExtentState::from_u8(handle.state.load(Ordering::Acquire)).unwrap_or(ExtentState::Open),
        epoch: handle.epoch.load(Ordering::Acquire),
        len: handle.durable_len.load(Ordering::Acquire),
        chunk_count: cur.chunk_count,
    })
}

/// List all live `ExtentId`s currently tracked by `store`.
pub fn local_list_extents(store: &LocalExtentStore) -> Vec<ExtentId> {
    let mut ids: Vec<ExtentId> = store.extents.iter().map(|e| *e.key()).collect();
    ids.sort_unstable();
    ids
}

/// Segment file path helper for diagnostics & crash-injection tests.
pub fn local_extent_file_path(store: &LocalExtentStore, extent_id: ExtentId) -> PathBuf {
    extent_path(&store.root, extent_id)
}
