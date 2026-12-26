//! Streaming 256 KiB S3 Multipart `UploadPart` & direct-to-BlobPack `CompleteMultipartUpload` (`21-4`).
//!
//! - `stream_upload_part_fixed`: overlaps TCP 256 KiB double-buffer reads (`<= 512 KiB/conn` RAM)
//!   with running MD5 + disk write + `sync_data()` (`RPO=0`).
//! - `complete_into_blobpack`: for completed objects `<= 16 MiB`, streams all parts directly into
//!   ONE reserved `BlobPack` segment slot using a single 256 KiB buffer, stamps `OP_PUT` (`flags=1`)
//!   with the exact S3 composite ETag (`"<md5>-<n>"`), runs coalesced `fdatasync` (`RPO=0`),
//!   and updates `BlobPackIndex` + `prefix_index` immediately while asynchronously removing the
//!   staging directory (after unlinking `meta.json` synchronously so replay never sees it).

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use md5::{Digest, Md5};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::blob_pack;
use super::blob_pack_index::{PackEntry, HEADER_LEN, MAGIC, OP_PUT, VERSION};
use super::blob_pack_stream::{
    await_prior_slots_pub, coalesce_segment_sync_pub, finish_slot_pub, reserve_slot_pub,
    stamp_nop_pub, MAX_STREAM_PACK_BYTES,
};
use super::object::{ObjectMeta, ObjectStore};
use super::stream_io::STREAM_CHUNK;
use crate::kafka::record::crc32c_update;

/// Stream a fixed-length `UploadPart` body directly from TCP into `tmp_path` with
/// `2 x 256 KiB = 512 KiB` peak RAM/conn, running MD5 overlapped with disk writes + `sync_data()`.
pub(crate) async fn stream_upload_part_fixed(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    len: u64,
    tmp_path: &Path,
    timeout: Duration,
) -> io::Result<(String, [u8; 16])> {
    let deadline = tokio::time::Instant::now() + timeout;
    let (data_tx, mut data_rx) = mpsc::channel::<(Vec<u8>, usize)>(1);
    let (free_tx, mut free_rx) = mpsc::channel::<Vec<u8>>(2);
    let _ = free_tx.try_send(vec![0u8; STREAM_CHUNK]);
    let _ = free_tx.try_send(vec![0u8; STREAM_CHUNK]);
    let path_owned = tmp_path.to_path_buf();
    let writer = tokio::task::spawn_blocking(move || -> io::Result<[u8; 16]> {
        let mut f = File::create(&path_owned)?;
        let mut hasher = Md5::new();
        while let Some((buf, n)) = data_rx.blocking_recv() {
            let slice = &buf[..n];
            hasher.update(slice);
            f.write_all(slice)?;
            let _ = free_tx.try_send(buf);
        }
        f.sync_data()?;
        Ok(hasher.finalize().into())
    });

    let mut remaining = len;
    let mut read_err: Option<io::Error> = None;
    if !leftover.is_empty() && remaining > 0 {
        let take = leftover.len().min(remaining as usize);
        let mut off = 0usize;
        while off < take {
            let Some(mut buf) = free_rx.recv().await else {
                read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "part writer aborted"));
                break;
            };
            let n = (take - off).min(STREAM_CHUNK);
            buf[..n].copy_from_slice(&leftover[off..off + n]);
            off += n;
            remaining -= n as u64;
            if data_tx.send((buf, n)).await.is_err() {
                read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "part writer aborted"));
                break;
            }
        }
        leftover.drain(..take);
    }
    while remaining > 0 && read_err.is_none() {
        let Some(mut buf) = free_rx.recv().await else {
            read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "part writer aborted"));
            break;
        };
        let target = (STREAM_CHUNK as u64).min(remaining) as usize;
        let mut filled = 0usize;
        while filled < target {
            match tokio::time::timeout_at(deadline, sock.read(&mut buf[filled..target])).await {
                Ok(Ok(0)) => {
                    read_err = Some(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated part"));
                    break;
                }
                Ok(Ok(n)) => filled += n,
                Ok(Err(e)) => {
                    read_err = Some(e);
                    break;
                }
                Err(_) => {
                    read_err = Some(io::Error::new(io::ErrorKind::TimedOut, "part read timeout"));
                    break;
                }
            }
        }
        if read_err.is_some() {
            break;
        }
        remaining -= filled as u64;
        if data_tx.send((buf, filled)).await.is_err() {
            read_err = Some(io::Error::new(io::ErrorKind::BrokenPipe, "part writer aborted"));
            break;
        }
    }
    drop(data_tx);
    let wres = match writer.await {
        Ok(r) => r,
        Err(e) => Err(io::Error::other(format!("part writer join failed: {e}"))),
    };
    if let Some(e) = read_err {
        return Err(e);
    }
    let digest = wres?;
    let etag = format!("\"{}\"", hex::encode(digest));
    Ok((etag, digest))
}

/// Complete a multipart upload `<= 16 MiB` directly into a `BlobPack` segment slot
/// (`<= 256 KiB` copy buffer, coalesced `fdatasync` `RPO=0`, composite `<md5>-<n>` ETag).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn complete_into_blobpack(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    content_type: &str,
    composite_etag: &str,
    total_len: u64,
    part_files: Vec<PathBuf>,
    udir: PathBuf,
) -> io::Result<ObjectMeta> {
    if total_len > MAX_STREAM_PACK_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "exceeds stream pack limit"));
    }
    let bp = blob_pack::get_or_open(store)?;
    let mtime_ms = super::now_ms();
    let meta_len = bucket.len() + key.len() + composite_etag.len() + content_type.len();
    let data_off_in_frame = (HEADER_LEN + meta_len) as u64;
    let frame_len = data_off_in_frame + total_len;
    let slot = reserve_slot_pub(&bp, frame_len)?;
    let data_off = slot.seg_off + data_off_in_frame;

    let file_w = Arc::clone(&slot.file);
    let b_s = bucket.to_string();
    let k_s = key.to_string();
    let e_s = composite_etag.to_string();
    let ct_s = content_type.to_string();
    let seg_off = slot.seg_off;
    let copy_res = tokio::task::spawn_blocking(move || -> io::Result<()> {
        let mut buf = vec![0u8; STREAM_CHUNK];
        let mut written = 0u64;
        for p in &part_files {
            let mut inp = File::open(p)?;
            loop {
                let n = inp.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                file_w.write_all_at(&buf[..n], data_off + written)?;
                written += n as u64;
            }
        }
        if written != total_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("part size mismatch: wrote {written} expected {total_len}"),
            ));
        }
        let mut prefix = Vec::with_capacity(HEADER_LEN + meta_len);
        prefix.extend_from_slice(&MAGIC);
        prefix.push(VERSION);
        prefix.push(OP_PUT);
        prefix.extend_from_slice(&1u16.to_le_bytes()); // flags=1 streaming PUT (CRC covers header+meta)
        prefix.extend_from_slice(&0u32.to_le_bytes());
        prefix.extend_from_slice(&mtime_ms.to_le_bytes());
        prefix.extend_from_slice(&(b_s.len() as u16).to_le_bytes());
        prefix.extend_from_slice(&(k_s.len() as u16).to_le_bytes());
        prefix.extend_from_slice(&(e_s.len() as u16).to_le_bytes());
        prefix.extend_from_slice(&(ct_s.len() as u16).to_le_bytes());
        prefix.extend_from_slice(&(total_len as u32).to_le_bytes());
        prefix.extend_from_slice(b_s.as_bytes());
        prefix.extend_from_slice(k_s.as_bytes());
        prefix.extend_from_slice(e_s.as_bytes());
        prefix.extend_from_slice(ct_s.as_bytes());
        let hdr_crc = !crc32c_update(0xFFFF_FFFF, &prefix[12..]);
        prefix[8..12].copy_from_slice(&hdr_crc.to_le_bytes());
        file_w.write_all_at(&prefix, seg_off)
    })
    .await;

    match copy_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let _ = stamp_nop_pub(&slot.file, slot.seg_off, slot.frame_len, mtime_ms);
            bp.index.mark_dead(slot.seg_id, slot.frame_len);
            finish_slot_pub(&bp, slot.seg_id, slot.seg_off);
            return Err(e);
        }
        Err(e) => {
            let _ = stamp_nop_pub(&slot.file, slot.seg_off, slot.frame_len, mtime_ms);
            bp.index.mark_dead(slot.seg_id, slot.frame_len);
            finish_slot_pub(&bp, slot.seg_id, slot.seg_off);
            return Err(io::Error::other(e.to_string()));
        }
    }

    finish_slot_pub(&bp, slot.seg_id, slot.seg_off);
    await_prior_slots_pub(&bp, slot.seg_id, slot.seg_off).await;
    coalesce_segment_sync_pub(&bp, slot.seg_id, Arc::clone(&slot.file)).await?;

    let clean = blob_pack::bucket_is_clean(store, &bp, bucket);
    let had_packed = clean || bp.index.get(bucket, key).is_some();
    let meta = ObjectMeta {
        key: key.to_string(),
        size: total_len,
        etag: composite_etag.to_string(),
        last_modified_ms: mtime_ms,
        content_type: content_type.to_string(),
    };
    bp.index.insert_put(
        bucket,
        key,
        PackEntry {
            seg_id: slot.seg_id,
            data_off,
            data_len: total_len as u32,
            frame_len: slot.frame_len,
            meta: meta.clone(),
        },
    );
    super::prefix_index::on_put(store, bucket, meta.clone());
    if !had_packed {
        blob_pack::remove_legacy_file_if_any(store, bucket, key);
        super::meta_cache::invalidate(store, bucket, key);
    }
    bp.items_total.fetch_add(1, Ordering::Relaxed);
    // Unlink upload meta synchronously (immediately invisible), reclaim part files async.
    let _ = fs::remove_file(udir.join("meta.json"));
    tokio::task::spawn_blocking(move || {
        let _ = fs::remove_dir_all(&udir);
    });
    Ok(meta)
}
