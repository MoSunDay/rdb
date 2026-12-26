//! Leader-Follower wave flushing, segment rotation, and lazy sealed-segment
//! compaction for `s3::blob_pack` (`17-1`).

use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;

use super::super::blob_pack_index::segment_path;
use super::*;

#[inline]
fn desired_wave_size(bp: &BlobPackStore, now_inflight: usize) -> usize {
    let now = mono_us();
    let last_at = bp.last_wave_at_us.load(Ordering::Acquire);
    let prev = if now_inflight <= 1 && now.saturating_sub(last_at) > IDLE_DECAY_US {
        bp.last_wave_len.store(1, Ordering::Release);
        1
    } else {
        bp.last_wave_len.load(Ordering::Acquire)
    };
    let est = now_inflight.max(prev).min(MAX_WAVE_ITEMS);
    if est >= 8 { (est * 7) / 8 } else { est }
}

pub(super) async fn submit_item(
    bp: Arc<BlobPackStore>,
    op: PendingOp,
    frame: Vec<u8>,
) -> io::Result<Option<ObjectMeta>> {
    let (tx, rx) = oneshot::channel();
    let frame_len = frame.len();
    let now_inflight = bp.inflight.fetch_add(1, Ordering::AcqRel) + 1;
    let target_wave = desired_wave_size(&bp, now_inflight);

    let (become_leader, hit_threshold) = {
        let mut q = bp
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.pending_bytes += frame_len;
        q.pending.push(PendingItem { op, frame, tx });
        let threshold = q.pending.len() >= MAX_WAVE_ITEMS
            || q.pending_bytes >= MAX_WAVE_BYTES
            || (target_wave > 1 && q.pending.len() >= target_wave);
        if !q.flushing {
            q.flushing = true;
            (true, threshold)
        } else {
            (false, threshold)
        }
    };
    if hit_threshold {
        bp.threshold_wake.notify_one();
    }
    if become_leader {
        let bp_bg = Arc::clone(&bp);
        tokio::spawn(async move {
            run_flush_waves(bp_bg).await;
        });
    }
    let res = rx
        .await
        .map_err(|_| io::Error::other("blob_pack group commit cancelled"))?;
    bp.inflight.fetch_sub(1, Ordering::AcqRel);
    res
}

async fn run_flush_waves(bp: Arc<BlobPackStore>) {
    loop {
        // Check if we should briefly coalesce peers before issuing the next fdatasync wave.
        let need_wait = {
            let q = bp
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if q.pending.is_empty() {
                false
            } else {
                let target = desired_wave_size(&bp, bp.inflight.load(Ordering::Acquire));
                target > 1
                    && q.pending.len() < target
                    && q.pending.len() < MAX_WAVE_ITEMS
                    && q.pending_bytes < MAX_WAVE_BYTES
            }
        };
        if need_wait {
            let notified = bp.threshold_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let still_short = {
                let q = bp
                    .queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let target = desired_wave_size(&bp, bp.inflight.load(Ordering::Acquire));
                !q.pending.is_empty()
                    && target > 1
                    && q.pending.len() < target
                    && q.pending.len() < MAX_WAVE_ITEMS
                    && q.pending_bytes < MAX_WAVE_BYTES
            };
            if still_short {
                let _ = tokio::time::timeout(ADAPTIVE_COALESCE_WINDOW, notified).await;
            }
        }

        let wave = {
            let mut q = bp
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if q.pending.is_empty() {
                q.flushing = false;
                return;
            }
            q.pending_bytes = 0;
            std::mem::take(&mut q.pending)
        };
        let wave_len = wave.len();
        let bp_c = Arc::clone(&bp);
        let _ = tokio::task::spawn_blocking(move || flush_wave_sync(&bp_c, wave)).await;
        let cur_inflight = bp.inflight.load(Ordering::Acquire);
        let prev = bp.last_wave_len.load(Ordering::Acquire);
        let next_est = if wave_len >= 2 {
            wave_len.max(cur_inflight).min(MAX_WAVE_ITEMS)
        } else if prev > 1 {
            (prev / 2).max(cur_inflight).max(1)
        } else {
            cur_inflight.max(1)
        };
        bp.last_wave_len.store(next_est, Ordering::Release);
        bp.last_wave_at_us.store(mono_us(), Ordering::Release);
    }
}

pub(super) fn flush_wave_sync(bp: &BlobPackStore, wave: Vec<PendingItem>) -> io::Result<()> {
    let total_bytes: usize = wave.iter().map(|i| i.frame.len()).sum();
    let mut rotated = false;

    let write_res: io::Result<(u64, u64)> = {
        let mut w = bp
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if w.offset > 0 && w.offset + total_bytes as u64 > SEGMENT_MAX_BYTES {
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
            rotated = true;
        }
        w.buf.clear();
        let cap = w.buf.capacity();
        if cap < total_bytes {
            w.buf.reserve(total_bytes - cap);
        }
        for item in &wave {
            w.buf.extend_from_slice(&item.frame);
        }
        let base_off = w.offset;
        let write_buf = std::mem::take(&mut w.buf);
        let res = w.file.write_all_at(&write_buf, base_off).and_then(|()| w.file.sync_data());
        w.buf = write_buf;
        if let Err(e) = res {
            let _ = w.file.seek(SeekFrom::Start(base_off));
            Err(e)
        } else {
            w.offset = base_off + total_bytes as u64;
            bp.index.grow_segment(w.seg_id, w.offset);
            Ok((w.seg_id, base_off))
        }
    };

    let wave_len = wave.len() as u64;
    match write_res {
        Ok((seg_id, mut cur_off)) => {
            bp.waves_total.fetch_add(1, Ordering::Relaxed);
            bp.items_total.fetch_add(wave_len, Ordering::Relaxed);
            for item in wave {
                let flen = item.frame.len() as u64;
                let reply = match item.op {
                    PendingOp::Put {
                        bucket,
                        key,
                        meta,
                        data_off_in_frame,
                        data_len,
                    } => {
                        bp.index.insert_put(
                            &bucket,
                            &key,
                            PackEntry {
                                seg_id,
                                data_off: cur_off + data_off_in_frame,
                                data_len,
                                frame_len: flen,
                                meta: meta.clone(),
                            },
                        );
                        Ok(Some(meta))
                    }
                    PendingOp::Del { bucket, key } => {
                        bp.index.remove_key(&bucket, &key);
                        bp.index.mark_dead(seg_id, flen);
                        Ok(None)
                    }
                    PendingOp::DelBucket { bucket } => {
                        bp.index.remove_bucket(&bucket);
                        bp.index.mark_dead(seg_id, flen);
                        Ok(None)
                    }
                };
                cur_off += flen;
                let _ = item.tx.send(reply);
            }
            if rotated {
                reclaim_fully_dead_sealed_segments(bp, seg_id);
            }
            if rotated || bp.waves_total.load(Ordering::Relaxed).is_multiple_of(128) {
                let _ = super::super::blob_pack_gc::maybe_compact_sync(bp);
            }
            Ok(())
        }
        Err(e) => {
            let msg = e.to_string();
            for item in wave {
                let _ = item.tx.send(Err(io::Error::other(msg.clone())));
            }
            Err(e)
        }
    }
}

/// Remove sealed segments whose entries have all been superseded or deleted.
fn reclaim_fully_dead_sealed_segments(bp: &BlobPackStore, active_seg: u64) {
    let mut dead_segs = Vec::new();
    for s in bp.index.segments.iter() {
        let sid = *s.key();
        if sid < active_seg && s.size > 0 && s.dead_bytes >= s.size {
            dead_segs.push(sid);
        }
    }
    for sid in dead_segs {
        let still_live = bp
            .index
            .buckets
            .iter()
            .any(|b| b.iter().any(|e| e.value().seg_id == sid));
        if !still_live {
            bp.index.segments.remove(&sid);
            let _ = fs::remove_file(segment_path(&bp.pack_dir, sid));
        }
    }
}

pub(super) fn put_sync_impl(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    data: &[u8],
    etag: &str,
    content_type: &str,
) -> io::Result<ObjectMeta> {
    let bp = get_or_open(store)?;
    if let Some(bdir) = object::bucket_path(store, bucket) {
        crate::s3::meta_cache::ensure_dir_cached(&bdir)?;
    }
    let clean = bucket_is_clean(store, &bp, bucket);
    let mtime_ms = crate::s3::now_ms();
    let (frame, data_off_in_frame) =
        encode_frame(OP_PUT, mtime_ms, bucket, key, etag, content_type, data)?;
    let meta = ObjectMeta {
        key: key.to_string(),
        size: data.len() as u64,
        etag: etag.to_string(),
        last_modified_ms: mtime_ms,
        content_type: content_type.to_string(),
    };
    let (tx, _rx) = oneshot::channel();
    let had_packed = clean || bp.index.get(bucket, key).is_some();
    flush_wave_sync(
        &bp,
        vec![PendingItem {
            op: PendingOp::Put {
                bucket: bucket.to_string(),
                key: key.to_string(),
                meta: meta.clone(),
                data_off_in_frame,
                data_len: data.len() as u32,
            },
            frame,
            tx,
        }],
    )?;
    if !had_packed {
        remove_legacy_file_if_any(store, bucket, key);
        crate::s3::meta_cache::invalidate(store, bucket, key);
    }
    Ok(meta)
}
