//! Single-node Append-Only Segment/Chunk persistence engine (`22-1`).
//!
//! Strictly append-only (`Open` -> `Sealed` -> `unlink`), per-extent `EpochFence`,
//! coalesced `fdatasync` wave barrier (`SyncMode::Full`, `RPO=0`), lock-free
//! `FileExt::read_at` Range Read, and crash-recovery torn-tail truncation.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use dashmap::DashMap;

use super::segment_codec::{
    encode_file_header, extent_path, map_io, pack_chunk_frames_with_prefix, parse_extent_filename,
    replay_segment, validate_packed_frames, write_chunk_frame, CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN,
};
use super::dir_sync::{open_dir_syncer, trigger_dir_sync, wait_dir_sync, DirSyncer};
use super::repl_proto::BATCH_WIRE_PREFIX_LEN;
use super::types::{
    extent_crc32c, ChunkSlice, ExtentConfig, ExtentError, ExtentId, ExtentResult, ExtentStat,
    ExtentState, SyncMode, MAX_EXTENT_FRAME_BYTES,
};

struct SyncState {
    in_progress: bool,
    synced_gen: u64,
    queued_gen: u64,
    last_err: Option<String>,
}

struct ExtentCursor {
    write_off: u64,
    chunk_count: u64,
}

struct ExtentHandle {
    extent_id: ExtentId,
    file: Arc<File>,
    state: AtomicU8,
    epoch: AtomicU64,
    durable_len: AtomicU64,
    dir_synced: AtomicBool,
    cursor: Mutex<ExtentCursor>,
    sync_mu: Mutex<SyncState>,
    sync_cv: Condvar,
    pending_writes: Mutex<Vec<u64>>,
    pending_cv: Condvar,
}

/// Process-local Append-Only Extent Store managing segment files under `root`.
pub struct LocalExtentStore {
    pub(crate) root: PathBuf,
    pub(crate) cfg: ExtentConfig,
    extents: DashMap<ExtentId, Arc<ExtentHandle>>,
    open_mu: Mutex<()>,
    dir_syncer: Arc<DirSyncer>,
}

fn new_handle(
    extent_id: ExtentId,
    file: File,
    state: ExtentState,
    epoch: u64,
    valid_len: u64,
    chunk_count: u64,
    dir_synced: bool,
) -> ExtentHandle {
    ExtentHandle {
        extent_id,
        file: Arc::new(file),
        state: AtomicU8::new(state as u8),
        epoch: AtomicU64::new(epoch),
        durable_len: AtomicU64::new(valid_len),
        dir_synced: AtomicBool::new(dir_synced),
        cursor: Mutex::new(ExtentCursor { write_off: valid_len, chunk_count }),
        sync_mu: Mutex::new(SyncState {
            in_progress: false,
            synced_gen: 0,
            queued_gen: 0,
            last_err: None,
        }),
        sync_cv: Condvar::new(),
        pending_writes: Mutex::new(Vec::new()),
        pending_cv: Condvar::new(),
    }
}

/// Open (or recover) a [`LocalExtentStore`] rooted at `root`.
pub fn open_local_extent_store(root: &Path, cfg: ExtentConfig) -> ExtentResult<Arc<LocalExtentStore>> {
    fs::create_dir_all(root).map_err(map_io)?;
    let extents = DashMap::new();
    for entry in fs::read_dir(root).map_err(map_io)? {
        let entry = entry.map_err(map_io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(id) = parse_extent_filename(&name) {
            if let Some(seg) = replay_segment(&entry.path())? {
                let h = new_handle(seg.extent_id, seg.file, seg.state, seg.epoch, seg.valid_len, seg.chunk_count, true);
                extents.insert(id, Arc::new(h));
            }
        }
    }
    Ok(Arc::new(LocalExtentStore {
        root: root.to_path_buf(),
        cfg,
        extents,
        open_mu: Mutex::new(()),
        dir_syncer: open_dir_syncer(root)?,
    }))
}

fn get_or_create_extent(
    store: &LocalExtentStore,
    extent_id: ExtentId,
    epoch: u64,
) -> ExtentResult<Arc<ExtentHandle>> {
    if let Some(h) = store.extents.get(&extent_id) {
        return Ok(Arc::clone(h.value()));
    }
    let _g = store.open_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(h) = store.extents.get(&extent_id) {
        return Ok(Arc::clone(h.value()));
    }
    let path = extent_path(&store.root, extent_id);
    let f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(map_io)?;
    let hdr = encode_file_header(extent_id, epoch, ExtentState::Open);
    f.write_all_at(&hdr, 0).map_err(map_io)?;
    let handle = Arc::new(new_handle(extent_id, f, ExtentState::Open, epoch, FILE_HEADER_LEN, 0, false));
    store.extents.insert(extent_id, Arc::clone(&handle));
    Ok(handle)
}

fn check_write_fence(handle: &ExtentHandle, req_epoch: u64) -> ExtentResult<()> {
    let cur = handle.epoch.load(Ordering::Acquire);
    if req_epoch < cur {
        return Err(ExtentError::StaleEpoch { current_epoch: cur, req_epoch });
    }
    if req_epoch > cur {
        let _ = handle.epoch.fetch_max(req_epoch, Ordering::AcqRel);
    }
    let st = ExtentState::from_u8(handle.state.load(Ordering::Acquire)).unwrap_or(ExtentState::Deleting);
    match st {
        ExtentState::Open => Ok(()),
        ExtentState::Sealed => Err(ExtentError::Sealed(handle.extent_id)),
        ExtentState::Deleting => Err(ExtentError::NotFound(handle.extent_id)),
    }
}

/// Coalesced `fdatasync` wave barrier per extent (`SyncMode::Full` -> `RPO=0`).
fn coalesce_sync(store: &LocalExtentStore, handle: &ExtentHandle) -> ExtentResult<()> {
    if store.cfg.sync_mode != SyncMode::Full {
        return Ok(());
    }
    let my_gen = {
        let mut s = handle.sync_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        s.queued_gen += 1;
        let gen = s.queued_gen;
        if s.in_progress {
            while s.synced_gen < gen {
                s = handle.sync_cv.wait(s).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            return match &s.last_err {
                Some(e) => Err(ExtentError::Io(e.clone())),
                None => Ok(()),
            };
        }
        s.in_progress = true;
        gen
    };

    loop {
        let target_gen = handle.sync_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner).queued_gen;
        let dir_gen = if !handle.dir_synced.swap(true, Ordering::AcqRel) {
            Some(trigger_dir_sync(&store.dir_syncer))
        } else {
            None
        };
        let mut res = handle.file.sync_data().map_err(|e| e.to_string());
        if let Some(g) = dir_gen {
            if let Err(e) = wait_dir_sync(&store.dir_syncer, g) {
                if res.is_ok() {
                    res = Err(e.to_string());
                }
            }
        }
        let mut s = handle.sync_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        s.last_err = res.err();
        s.synced_gen = target_gen;
        handle.sync_cv.notify_all();
        if s.queued_gen == target_gen {
            s.in_progress = false;
            return match &s.last_err {
                Some(e) if target_gen >= my_gen => Err(ExtentError::Io(e.clone())),
                _ => Ok(()),
            };
        }
    }
}

/// Append one payload sequentially to `extent_id`, persisting via coalesced `fdatasync` (`RPO=0`).
pub fn local_append(
    store: &LocalExtentStore,
    extent_id: ExtentId,
    epoch: u64,
    payload: &[u8],
) -> ExtentResult<ChunkSlice> {
    if payload.len() > MAX_EXTENT_FRAME_BYTES {
        return Err(ExtentError::InvalidArg("payload exceeds 32 MiB frame limit".into()));
    }
    let handle = get_or_create_extent(store, extent_id, epoch)?;
    check_write_fence(&handle, epoch)?;
    let crc = extent_crc32c(payload);
    let frame_len = (CHUNK_HEADER_LEN + payload.len() + CHUNK_TRAILER_LEN) as u64;
    let (frame_off, end_off) = {
        let mut cur = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        check_write_fence(&handle, epoch)?;
        if cur.write_off + frame_len > store.cfg.segment_max_bytes && cur.write_off > FILE_HEADER_LEN {
            return Err(ExtentError::Sealed(extent_id));
        }
        let start = cur.write_off;
        cur.write_off += frame_len;
        cur.chunk_count += 1;
        (start, cur.write_off)
    };
    write_chunk_frame(&handle.file, frame_off, epoch, payload, crc)?;
    coalesce_sync(store, &handle)?;
    handle.durable_len.fetch_max(end_off, Ordering::AcqRel);
    Ok(ChunkSlice {
        extent_id,
        offset: frame_off + CHUNK_HEADER_LEN as u64,
        len: payload.len() as u32,
        crc32c: crc,
    })
}

/// Replicated follower append at an exact payload `data_offset` (identical offsets across 3 replicas).
pub fn local_append_at(
    store: &LocalExtentStore,
    extent_id: ExtentId,
    epoch: u64,
    data_offset: u64,
    payload: &[u8],
    expected_crc: u32,
) -> ExtentResult<ChunkSlice> {
    if data_offset < FILE_HEADER_LEN + CHUNK_HEADER_LEN as u64 || payload.len() > MAX_EXTENT_FRAME_BYTES {
        return Err(ExtentError::InvalidArg("invalid append_at offset or length".into()));
    }
    let actual_crc = extent_crc32c(payload);
    if actual_crc != expected_crc {
        return Err(ExtentError::ChecksumMismatch {
            extent_id,
            offset: data_offset,
            expected: expected_crc,
            actual: actual_crc,
        });
    }
    let handle = get_or_create_extent(store, extent_id, epoch)?;
    check_write_fence(&handle, epoch)?;
    let frame_off = data_offset - CHUNK_HEADER_LEN as u64;
    let end_off = frame_off + (CHUNK_HEADER_LEN + payload.len() + CHUNK_TRAILER_LEN) as u64;
    {
        let mut cur = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        check_write_fence(&handle, epoch)?;
        if end_off > cur.write_off {
            cur.write_off = end_off;
        }
        cur.chunk_count += 1;
    }
    write_chunk_frame(&handle.file, frame_off, epoch, payload, actual_crc)?;
    coalesce_sync(store, &handle)?;
    handle.durable_len.fetch_max(end_off, Ordering::AcqRel);
    Ok(ChunkSlice { extent_id, offset: data_offset, len: payload.len() as u32, crc32c: actual_crc })
}

/// Prepared contiguous multi-frame wave ready for parallel Leader + Follower commit (`24-1`).
/// Drop-safe token tracking an in-flight `pwrite` offset so `fdatasync` never commits past a hole.
pub(crate) struct PendingWriteToken {
    handle: Arc<ExtentHandle>,
    off: u64,
}

impl Drop for PendingWriteToken {
    fn drop(&mut self) {
        let mut pw = self.handle.pending_writes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = pw.iter().position(|&x| x == self.off) {
            pw.swap_remove(pos);
        }
        self.handle.pending_cv.notify_all();
    }
}

fn wait_earlier_writes(handle: &ExtentHandle, end_off: u64) {
    let mut pw = handle.pending_writes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while pw.iter().any(|&o| o < end_off) {
        pw = handle.pending_cv.wait(pw).unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

pub(crate) struct PreparedBatchWrite {
    pub(crate) base_frame_off: u64,
    pub(crate) end_off: u64,
    pub(crate) chunk_count: u32,
    pub(crate) raw_frames: Vec<u8>,
    pub(crate) slices: Vec<ChunkSlice>,
    pub(crate) token: PendingWriteToken,
}

/// Reserve contiguous offsets & pack `payloads` into one `XCHK` buffer on the Leader.
pub(crate) fn local_prepare_batch(
    store: &LocalExtentStore,
    extent_id: ExtentId,
    epoch: u64,
    payloads: &[&[u8]],
) -> ExtentResult<PreparedBatchWrite> {
    if payloads.is_empty() {
        return Err(ExtentError::InvalidArg("empty batch append".into()));
    }
    let handle = get_or_create_extent(store, extent_id, epoch)?;
    check_write_fence(&handle, epoch)?;
    let (raw_frames, crcs) = pack_chunk_frames_with_prefix(epoch, payloads, BATCH_WIRE_PREFIX_LEN, 4)?;
    let total_len = (raw_frames.len() - BATCH_WIRE_PREFIX_LEN) as u64;
    let (base_frame_off, end_off) = {
        let mut cur = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        check_write_fence(&handle, epoch)?;
        if cur.write_off + total_len > store.cfg.segment_max_bytes && cur.write_off > FILE_HEADER_LEN {
            return Err(ExtentError::Sealed(extent_id));
        }
        let start = cur.write_off;
        cur.write_off += total_len;
        cur.chunk_count += payloads.len() as u64;
        handle.pending_writes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(start);
        (start, cur.write_off)
    };
    let token = PendingWriteToken { handle: Arc::clone(&handle), off: base_frame_off };
    let mut slices = Vec::with_capacity(payloads.len());
    let mut off = base_frame_off;
    for (p, crc) in payloads.iter().zip(crcs) {
        slices.push(ChunkSlice {
            extent_id,
            offset: off + CHUNK_HEADER_LEN as u64,
            len: p.len() as u32,
            crc32c: crc,
        });
        off += (CHUNK_HEADER_LEN + p.len() + CHUNK_TRAILER_LEN) as u64;
    }
    Ok(PreparedBatchWrite {
        base_frame_off,
        end_off,
        chunk_count: payloads.len() as u32,
        raw_frames,
        slices,
        token,
    })
}

/// Reserve contiguous offsets on the Leader for a pre-packed `[56B prefix | XCHK frames]` buffer
/// with ZERO payload memcpy, returning `raw_frames` intact on error (`24-2`).
pub(crate) fn local_prepare_prebuilt_batch_ret(
    store: &LocalExtentStore, extent_id: ExtentId, epoch: u64, raw_frames: Vec<u8>, payload_lens: &[u32], crcs: &[u32],
) -> Result<PreparedBatchWrite, (ExtentError, Vec<u8>)> {
    if payload_lens.is_empty() || payload_lens.len() != crcs.len() || raw_frames.len() < BATCH_WIRE_PREFIX_LEN {
        return Err((ExtentError::InvalidArg("invalid prebuilt batch append".into()), raw_frames));
    }
    let handle = match get_or_create_extent(store, extent_id, epoch) {
        Ok(h) => h,
        Err(e) => return Err((e, raw_frames)),
    };
    if let Err(e) = check_write_fence(&handle, epoch) {
        return Err((e, raw_frames));
    }
    let total_len = (raw_frames.len() - BATCH_WIRE_PREFIX_LEN) as u64;
    let (base_frame_off, end_off) = {
        let mut cur = handle.cursor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(e) = check_write_fence(&handle, epoch) {
            return Err((e, raw_frames));
        }
        if cur.write_off + total_len > store.cfg.segment_max_bytes && cur.write_off > FILE_HEADER_LEN {
            return Err((ExtentError::Sealed(extent_id), raw_frames));
        }
        let start = cur.write_off;
        cur.write_off += total_len;
        cur.chunk_count += payload_lens.len() as u64;
        handle.pending_writes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(start);
        (start, cur.write_off)
    };
    let token = PendingWriteToken { handle: Arc::clone(&handle), off: base_frame_off };
    let mut slices = Vec::with_capacity(payload_lens.len());
    let mut off = base_frame_off;
    for (&plen, &crc) in payload_lens.iter().zip(crcs.iter()) {
        slices.push(ChunkSlice { extent_id, offset: off + CHUNK_HEADER_LEN as u64, len: plen, crc32c: crc });
        off += (CHUNK_HEADER_LEN + plen as usize + CHUNK_TRAILER_LEN) as u64;
    }
    Ok(PreparedBatchWrite {
        base_frame_off, end_off, chunk_count: payload_lens.len() as u32, raw_frames, slices, token,
    })
}

pub(crate) fn local_prepare_prebuilt_batch(
    store: &LocalExtentStore, extent_id: ExtentId, epoch: u64, raw_frames: Vec<u8>, payload_lens: &[u32], crcs: &[u32],
) -> ExtentResult<PreparedBatchWrite> {
    local_prepare_prebuilt_batch_ret(store, extent_id, epoch, raw_frames, payload_lens, crcs).map_err(|(e, _)| e)
}

/// Persist a previously prepared contiguous wave in ONE `write_all_at` + ONE coalesced `fdatasync`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn local_commit_prepared_batch_opts(
    store: &LocalExtentStore, extent_id: ExtentId, epoch: u64, base_frame_off: u64,
    end_off: u64, raw_frames: &[u8], token: PendingWriteToken, sync: bool, seal_after: bool,
) -> ExtentResult<()> {
    let handle = store.extents.get(&extent_id).map(|e| Arc::clone(e.value())).ok_or(ExtentError::NotFound(extent_id))?;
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
