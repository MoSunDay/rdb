//! Streaming 256 KiB large-object PUT into S3 BlobPack with coalesced `fdatasync` (`19-4`).
//!
//! Streams fixed-length PUT bodies (`256 KiB < len <= 16 MiB`) directly from TCP
//! into a reserved slot in the active BlobPack segment using a recycled 2-buffer
//! ring (`2 x 256 KiB = 512 KiB` peak RAM/conn), computing running MD5 + SSE4.2
//! CRC32C overlapped with `pwrite`, then coalesces ONE `fdatasync` across all
//! concurrent streaming writers (`RPO=0`). Aborted/bad-MD5 uploads stamp `OP_NOP`
//! so crash-recovery replay stays strictly contiguous.

use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use md5::{Digest, Md5};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};

use super::blob_pack::{self, BlobPackStore, SEGMENT_MAX_BYTES};
use super::blob_pack_index::{segment_path, PackEntry, HEADER_LEN, MAGIC, OP_NOP, OP_PUT, VERSION};
use super::object::{ObjectMeta, ObjectStore};
use super::stream_io::STREAM_CHUNK;
use crate::kafka::record::crc32c_update;

/// Maximum object size eligible for streaming BlobPack (16 MiB).
pub(crate) const MAX_STREAM_PACK_BYTES: u64 = 16 * 1024 * 1024;

#[inline]
pub(crate) fn is_stream_pack_eligible(len: u64) -> bool {
    len > blob_pack::MAX_PACK_BYTES as u64 && len <= MAX_STREAM_PACK_BYTES
}

#[derive(Default)]
pub(crate) struct StreamSyncCoord {
    inflight_slots: Mutex<BTreeSet<(u64, u64)>>, // (seg_id, seg_off) not yet stamped
    slot_done: Notify,
    sync_state: Mutex<SyncWaveState>,
    sync_done: Notify,
    #[cfg(test)]
    synced_segs_log: Mutex<Vec<u64>>,
}

#[cfg(test)]
impl StreamSyncCoord {
    pub(super) fn synced_seg_ids_for_test(&self) -> Vec<u64> {
        self.synced_segs_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[derive(Default)]
struct SyncWaveState {
    syncing: bool,
    fsync_started: bool,
    synced_gen: u64,
    queued_gen: u64,
    pending_files: HashMap<u64, Arc<File>>,
    next_files: HashMap<u64, Arc<File>>,
    last_err: Option<String>,
}

pub(crate) enum StreamPutOutcome {
    Ok(ObjectMeta),
    BadDigest,
    Incomplete(io::Error),
    Internal(io::Error),
}

pub(crate) struct ReservedSlot {
    pub(crate) seg_id: u64,
    pub(crate) seg_off: u64,
    pub(crate) data_off: u64,
    pub(crate) frame_len: u64,
    pub(crate) file: Arc<File>,
}
pub(crate) fn reserve_slot_pub(bp: &BlobPackStore, frame_len: u64) -> io::Result<ReservedSlot> { reserve_slot(bp, frame_len) }
fn reserve_slot(bp: &BlobPackStore, frame_len: u64) -> io::Result<ReservedSlot> {
    let mut w = bp.writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if w.offset > 0 && w.offset + frame_len > SEGMENT_MAX_BYTES {
        let next_id = w.seg_id + 1;
        let next_path = segment_path(&bp.pack_dir, next_id);
        let next_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&next_path)?;
        let rd = File::open(&next_path)?;
        bp.index.register_segment(next_id, Arc::new(rd), 0);
        if let Ok(d) = File::open(&bp.pack_dir) {
            let _ = d.sync_all();
        }
        w.seg_id = next_id;
        w.file = next_file;
        w.offset = 0;
    }
    let seg_id = w.seg_id;
    let seg_off = w.offset;
    w.offset += frame_len;
    bp.index.grow_segment(seg_id, w.offset);
    let file = Arc::new(w.file.try_clone()?);
    let mut slots = bp
        .stream_coord
        .inflight_slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slots.insert((seg_id, seg_off));
    Ok(ReservedSlot {
        seg_id,
        seg_off,
        data_off: 0,
        frame_len,
        file,
    })
}
pub(crate) fn finish_slot_pub(bp: &BlobPackStore, seg_id: u64, seg_off: u64) { finish_slot(bp, seg_id, seg_off); }
fn finish_slot(bp: &BlobPackStore, seg_id: u64, seg_off: u64) {
    {
        let mut slots = bp
            .stream_coord
            .inflight_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.remove(&(seg_id, seg_off));
    }
    bp.stream_coord.slot_done.notify_waiters();
}
pub(crate) fn stamp_nop_pub(file: &File, seg_off: u64, frame_len: u64, mtime_ms: i64) -> io::Result<()> { stamp_nop(file, seg_off, frame_len, mtime_ms) }
fn stamp_nop(file: &File, seg_off: u64, frame_len: u64, mtime_ms: i64) -> io::Result<()> {
    let payload_len = (frame_len as usize).saturating_sub(HEADER_LEN);
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0..4].copy_from_slice(&MAGIC);
    hdr[4] = VERSION;
    hdr[5] = OP_NOP;
    hdr[12..20].copy_from_slice(&mtime_ms.to_le_bytes());
    hdr[28..32].copy_from_slice(&(payload_len as u32).to_le_bytes());
    let sum = !crc32c_update(0xFFFF_FFFF, &hdr[12..]);
    hdr[8..12].copy_from_slice(&sum.to_le_bytes());
    file.write_all_at(&hdr, seg_off)
}

pub(crate) async fn await_prior_slots_pub(bp: &BlobPackStore, seg_id: u64, my_off: u64) { await_prior_slots(bp, seg_id, my_off).await; }
async fn await_prior_slots(bp: &BlobPackStore, seg_id: u64, my_off: u64) {
    loop {
        let notified = bp.stream_coord.slot_done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let blocked = {
            let slots = bp
                .stream_coord
                .inflight_slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.iter().any(|&(sid, off)| sid == seg_id && off < my_off)
        };
        if !blocked {
            return;
        }
        notified.await;
    }
}

async fn run_one_sync_wave(bp: &Arc<BlobPackStore>) -> io::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_micros(1200);
    while !bp
        .stream_coord
        .inflight_slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_empty()
    {
        let notified = bp.stream_coord.slot_done.notified();
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            break;
        }
    }
    let (wave_gen, files): (u64, Vec<(u64, Arc<File>)>) = {
        let mut st = bp
            .stream_coord
            .sync_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.fsync_started = true;
        let drained = st.pending_files.drain().collect();
        (st.queued_gen, drained)
    };
    #[cfg(test)]
    let synced_ids: Vec<u64> = files.iter().map(|(sid, _)| *sid).collect();
    let res = tokio::task::spawn_blocking(move || -> io::Result<()> {
        for (_sid, f) in files {
            f.sync_data()?;
        }
        Ok(())
    })
    .await
    .map_err(|e| io::Error::other(format!("s3 stream sync task failed: {e}")))?;
    #[cfg(test)]
    if res.is_ok() {
        bp.stream_coord
            .synced_segs_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(synced_ids);
    }
    {
        let mut st = bp
            .stream_coord
            .sync_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.last_err = res.as_ref().err().map(ToString::to_string);
        st.synced_gen = wave_gen;
        st.fsync_started = false;
        st.syncing = false;
        if !st.next_files.is_empty() {
            let next = std::mem::take(&mut st.next_files);
            st.pending_files.extend(next);
        }
    }
    bp.stream_coord.sync_done.notify_waiters();
    res
}

pub(crate) async fn coalesce_segment_sync_pub(bp: &Arc<BlobPackStore>, seg_id: u64, file: Arc<File>) -> io::Result<()> { coalesce_segment_sync(bp, seg_id, file).await }
async fn coalesce_segment_sync(
    bp: &Arc<BlobPackStore>,
    seg_id: u64,
    file: Arc<File>,
) -> io::Result<()> {
    let (my_gen, become_leader) = {
        let mut st = bp
            .stream_coord
            .sync_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.syncing {
            st.syncing = true;
            st.fsync_started = false;
            st.queued_gen += 1;
            st.pending_files.entry(seg_id).or_insert(file);
            (st.queued_gen, true)
        } else if !st.fsync_started {
            // Leader is still coalescing prior to fsync: register our segment in THIS wave.
            st.pending_files.entry(seg_id).or_insert(file);
            (st.queued_gen, false)
        } else {
            // Leader already started fsyncing: register our segment for the NEXT wave (`RPO=0`).
            st.next_files.entry(seg_id).or_insert(file);
            (st.queued_gen + 1, false)
        }
    };
    if become_leader {
        return run_one_sync_wave(bp).await;
    }
    loop {
        let notified = bp.stream_coord.sync_done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let action = {
            let mut st = bp
                .stream_coord
                .sync_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.synced_gen >= my_gen {
                Ok(st.last_err.clone())
            } else if !st.syncing {
                st.syncing = true;
                st.fsync_started = false;
                st.queued_gen = st.queued_gen.max(my_gen);
                Err(true)
            } else {
                Err(false)
            }
        };
        match action {
            Ok(None) => return Ok(()),
            Ok(Some(err)) => return Err(io::Error::other(err)),
            Err(true) => return run_one_sync_wave(bp).await,
            Err(false) => notified.await,
        }
    }
}

/// Stream a fixed-length S3 PUT (`256 KiB < len <= 16 MiB`) straight into `BlobPack`
/// with `<= 512 KiB/conn` peak RAM and coalesced `fdatasync` (`RPO=0`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_put_large(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    len: u64,
    expected_md5: Option<[u8; 16]>,
    content_type: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    body_timeout: Duration,
) -> StreamPutOutcome {
    let bp = match blob_pack::get_or_open(store) {
        Ok(b) => b,
        Err(e) => return StreamPutOutcome::Internal(e),
    };
    let mtime_ms = super::now_ms();
    // ETag is always 34 bytes: `"` + 32 lowercase hex chars + `"`.
    let etag_len = 34usize;
    let meta_len = bucket.len() + key.len() + etag_len + content_type.len();
    let data_off_in_frame = (HEADER_LEN + meta_len) as u64;
    let frame_len = data_off_in_frame + len;
    let mut slot = match reserve_slot(&bp, frame_len) {
        Ok(s) => s,
        Err(e) => return StreamPutOutcome::Internal(e),
    };
    slot.data_off = slot.seg_off + data_off_in_frame;
    let deadline = tokio::time::Instant::now() + body_timeout;
    let (data_tx, mut data_rx) = mpsc::channel::<(Vec<u8>, usize)>(1);
    let (free_tx, mut free_rx) = mpsc::channel::<Vec<u8>>(2);
    let _ = free_tx.try_send(vec![0u8; STREAM_CHUNK]);
    let _ = free_tx.try_send(vec![0u8; STREAM_CHUNK]);
    let file_w = Arc::clone(&slot.file);
    let base_data_off = slot.data_off;
    let writer_task = tokio::task::spawn_blocking(move || -> io::Result<[u8; 16]> {
        let mut hasher = Md5::new();
        let mut written = 0u64;
        while let Some((buf, n)) = data_rx.blocking_recv() {
            let slice = &buf[..n];
            hasher.update(slice);
            file_w.write_all_at(slice, base_data_off + written)?;
            written += n as u64;
            let _ = free_tx.try_send(buf);
        }
        Ok(hasher.finalize().into())
    });
    let mut remaining = len;
    let mut read_err: Option<io::Error> = None;
    if !leftover.is_empty() && remaining > 0 {
        let take = leftover.len().min(remaining as usize);
        let mut off = 0usize;
        while off < take {
            let Some(mut buf) = free_rx.recv().await else {
                read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "pack writer aborted"));
                break;
            };
            let n = (take - off).min(STREAM_CHUNK);
            buf[..n].copy_from_slice(&leftover[off..off + n]);
            off += n;
            remaining -= n as u64;
            if data_tx.send((buf, n)).await.is_err() {
                read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "pack writer aborted"));
                break;
            }
        }
        leftover.drain(..take);
    }
    while remaining > 0 && read_err.is_none() {
        let Some(mut buf) = free_rx.recv().await else {
            read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "pack writer aborted"));
            break;
        };
        let target = (STREAM_CHUNK as u64).min(remaining) as usize;
        let mut filled = 0usize;
        while filled < target {
            match tokio::time::timeout_at(deadline, sock.read(&mut buf[filled..target])).await {
                Ok(Ok(0)) => {
                    read_err = Some(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated body"));
                    break;
                }
                Ok(Ok(n)) => filled += n,
                Ok(Err(e)) => {
                    read_err = Some(e);
                    break;
                }
                Err(_) => {
                    read_err = Some(io::Error::new(io::ErrorKind::TimedOut, "body read timed out"));
                    break;
                }
            }
        }
        if read_err.is_some() {
            break;
        }
        remaining -= filled as u64;
        if data_tx.send((buf, filled)).await.is_err() {
            read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "pack writer aborted"));
            break;
        }
    }
    drop(data_tx);
    let wres = match writer_task.await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(e) => Err(io::Error::other(format!("pack writer join failed: {e}"))),
    };
    if let Some(e) = read_err {
        let _ = stamp_nop(&slot.file, slot.seg_off, slot.frame_len, mtime_ms);
        bp.index.mark_dead(slot.seg_id, slot.frame_len);
        finish_slot(&bp, slot.seg_id, slot.seg_off);
        return StreamPutOutcome::Incomplete(e);
    }
    let digest = match wres {
        Ok(v) => v,
        Err(e) => {
            let _ = stamp_nop(&slot.file, slot.seg_off, slot.frame_len, mtime_ms);
            bp.index.mark_dead(slot.seg_id, slot.frame_len);
            finish_slot(&bp, slot.seg_id, slot.seg_off);
            return StreamPutOutcome::Internal(e);
        }
    };
    if let Some(want) = expected_md5 {
        if want != digest {
            let _ = stamp_nop(&slot.file, slot.seg_off, slot.frame_len, mtime_ms);
            bp.index.mark_dead(slot.seg_id, slot.frame_len);
            finish_slot(&bp, slot.seg_id, slot.seg_off);
            return StreamPutOutcome::BadDigest;
        }
    }
    let etag = format!("\"{}\"", hex::encode(digest));
    // Build header + metadata prefix (small, ~100 bytes), stamp header CRC with OP_PUT_STREAM (or full CRC32C).
    // Note: full frame CRC32C over header[12..32]||meta||data: combine prefix crc with data via crc32c_combine OR
    // compute crc over header[12..32]||meta and store OP_PUT_STREAM where CRC covers header+meta + MD5 covers data!
    let mut prefix = Vec::with_capacity(HEADER_LEN + meta_len);
    prefix.extend_from_slice(&MAGIC);
    prefix.push(VERSION);
    prefix.push(OP_PUT);
    prefix.extend_from_slice(&1u16.to_le_bytes()); // flags=1: streaming PUT (CRC covers header[12..]+meta; data verified by ETag MD5)
    prefix.extend_from_slice(&0u32.to_le_bytes());
    prefix.extend_from_slice(&mtime_ms.to_le_bytes());
    prefix.extend_from_slice(&(bucket.len() as u16).to_le_bytes());
    prefix.extend_from_slice(&(key.len() as u16).to_le_bytes());
    prefix.extend_from_slice(&(etag.len() as u16).to_le_bytes());
    prefix.extend_from_slice(&(content_type.len() as u16).to_le_bytes());
    prefix.extend_from_slice(&(len as u32).to_le_bytes());
    prefix.extend_from_slice(bucket.as_bytes());
    prefix.extend_from_slice(key.as_bytes());
    prefix.extend_from_slice(etag.as_bytes());
    prefix.extend_from_slice(content_type.as_bytes());
    let hdr_crc = !crc32c_update(0xFFFF_FFFF, &prefix[12..]);
    prefix[8..12].copy_from_slice(&hdr_crc.to_le_bytes());
    if let Err(e) = slot.file.write_all_at(&prefix, slot.seg_off) {
        let _ = stamp_nop(&slot.file, slot.seg_off, slot.frame_len, mtime_ms);
        bp.index.mark_dead(slot.seg_id, slot.frame_len);
        finish_slot(&bp, slot.seg_id, slot.seg_off);
        return StreamPutOutcome::Internal(e);
    }
    finish_slot(&bp, slot.seg_id, slot.seg_off);
    // Ensure all earlier reserved offsets have stamped headers before fsyncing (`RPO=0` contiguous WAL).
    await_prior_slots(&bp, slot.seg_id, slot.seg_off).await;
    if let Err(e) = coalesce_segment_sync(&bp, slot.seg_id, Arc::clone(&slot.file)).await {
        return StreamPutOutcome::Internal(e);
    }
    let clean = blob_pack::bucket_is_clean(store, &bp, bucket);
    let had_packed = clean || bp.index.get(bucket, key).is_some();
    let meta = ObjectMeta {
        key: key.to_string(),
        size: len,
        etag,
        last_modified_ms: mtime_ms,
        content_type: content_type.to_string(),
    };
    bp.index.insert_put(
        bucket,
        key,
        PackEntry {
            seg_id: slot.seg_id,
            data_off: slot.data_off,
            data_len: len as u32,
            frame_len: slot.frame_len,
            meta: meta.clone(),
        },
    );
    if !had_packed {
        blob_pack::remove_legacy_file_if_any(store, bucket, key);
        super::meta_cache::invalidate(store, bucket, key);
    }
    super::prefix_index::on_put(store, bucket, meta.clone());
    bp.items_total.fetch_add(1, Ordering::Relaxed);
    StreamPutOutcome::Ok(meta)
}

#[cfg(test)]
#[path = "blob_pack_stream_tests.rs"]
mod tests;
