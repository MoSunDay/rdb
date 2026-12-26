//! Online crash-safe (`RPO=0`) segment compaction & space reclamation for S3
//! Append-Only BlobPack WAL (`18-3`).
//!
//! Tracks each segment's `dead_bytes / size` ratio. When a segment reaches
//! `size >= DEFAULT_GC_MIN_SEG_BYTES` (4 MiB) and `dead_bytes / size >= 50%`,
//! live objects are read outside the writer lock, rewritten as CRC32C-framed
//! `OP_PUT` entries into a fresh segment with strict `fdatasync`, atomically
//! swapped into `BlobPackIndex` (with CAS check so concurrent overwrites/deletes
//! are never clobbered), and the obsolete segment file is unlinked.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::blob_pack::{BlobPackStore, SEGMENT_MAX_BYTES};
use super::blob_pack_index::{encode_frame, segment_path, PackEntry, OP_PUT};

pub(crate) const DEFAULT_GC_MIN_SEG_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const DEFAULT_GC_DEAD_PCT: u64 = 50;

/// Summary of one BlobPack online compaction pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GcStats {
    pub(crate) segments_removed: usize,
    pub(crate) objects_moved: usize,
    pub(crate) bytes_reclaimed: u64,
}

#[inline]
fn is_gc_candidate(size: u64, dead_bytes: u64, min_seg_bytes: u64, dead_pct: u64) -> bool {
    size >= min_seg_bytes && dead_bytes.saturating_mul(100) >= size.saturating_mul(dead_pct)
}

/// Fast non-blocking check whether any segment currently meets online GC thresholds.
pub(crate) fn needs_compaction(bp: &BlobPackStore, min_seg_bytes: u64, dead_pct: u64) -> bool {
    bp.index
        .segments
        .iter()
        .any(|s| is_gc_candidate(s.size, s.dead_bytes, min_seg_bytes, dead_pct))
}

/// Trigger default online GC (`>= 4 MiB` & `>= 50%` dead) if not already running.
pub(crate) fn maybe_compact_sync(bp: &BlobPackStore) -> GcStats {
    if !needs_compaction(bp, DEFAULT_GC_MIN_SEG_BYTES, DEFAULT_GC_DEAD_PCT) {
        return GcStats::default();
    }
    compact_with_thresholds(bp, DEFAULT_GC_MIN_SEG_BYTES, DEFAULT_GC_DEAD_PCT, true)
        .unwrap_or_default()
}

/// Run one crash-safe online compaction pass with explicit size/ratio thresholds.
pub(crate) fn compact_with_thresholds(
    bp: &BlobPackStore,
    min_seg_bytes: u64,
    dead_pct: u64,
    rotate_active_if_eligible: bool,
) -> io::Result<GcStats> {
    if bp
        .gc_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(GcStats::default());
    }
    struct Guard<'a>(&'a BlobPackStore);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.gc_running.store(false, Ordering::Release);
        }
    }
    let _guard = Guard(bp);

    // 1. If the active segment itself meets GC thresholds, rotate it so it becomes sealed.
    let active_seg = {
        let mut w = bp
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cur_id = w.seg_id;
        let should_rotate = rotate_active_if_eligible
            && w.offset > 0
            && bp.index.segments.get(&cur_id).is_some_and(|s| {
                is_gc_candidate(s.size, s.dead_bytes, min_seg_bytes, dead_pct)
            });
        if should_rotate {
            let next_id = cur_id + 1;
            let next_path = segment_path(&bp.pack_dir, next_id);
            let next_file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&next_path)?;
            let rd = File::open(&next_path)?;
            bp.index.register_segment(next_id, Arc::new(rd), 0);
            w.seg_id = next_id;
            w.file = next_file;
            w.offset = 0;
            next_id
        } else {
            cur_id
        }
    };

    // 2. Collect sealed candidate segments (`sid < active_seg`) meeting dead-space threshold.
    let mut candidates: Vec<(u64, u64)> = bp
        .index
        .segments
        .iter()
        .filter(|s| {
            *s.key() < active_seg
                && is_gc_candidate(s.size, s.dead_bytes, min_seg_bytes, dead_pct)
        })
        .map(|s| (*s.key(), s.size))
        .collect();
    candidates.sort_by_key(|&(sid, _)| sid);

    let mut stats = GcStats::default();
    for (sid, seg_size) in candidates {
        let Some(seg_file) = bp.index.segments.get(&sid).map(|s| Arc::clone(&s.file)) else {
            continue;
        };

        // Snapshot live entries referencing `sid` outside writer lock.
        let mut live: Vec<(String, String, PackEntry)> = Vec::new();
        for b in bp.index.buckets.iter() {
            let bname = b.key().clone();
            for e in b.value().iter() {
                if e.value().seg_id == sid {
                    live.push((bname.clone(), e.key().clone(), e.value().clone()));
                }
            }
        }

        // Read payloads via pread + encode CRC32C PUT frames outside writer lock.
        let mut prepared: Vec<(String, String, PackEntry, Vec<u8>, u64)> =
            Vec::with_capacity(live.len());
        let mut total_bytes: usize = 0;
        for (bucket, key, entry) in live {
            let mut data = vec![0u8; entry.data_len as usize];
            if seg_file.read_exact_at(&mut data, entry.data_off).is_err() {
                continue;
            }
            let (frame, data_off_in_frame) = encode_frame(
                OP_PUT,
                entry.meta.last_modified_ms,
                &bucket,
                &key,
                &entry.meta.etag,
                &entry.meta.content_type,
                &data,
            )?;
            total_bytes += frame.len();
            prepared.push((bucket, key, entry, frame, data_off_in_frame));
        }

        // Append all live frames into the active segment + strict fdatasync (`RPO=0`).
        if !prepared.is_empty() {
            let (dst_seg_id, mut cur_off) = {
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
                    w.seg_id = next_id;
                    w.file = next_file;
                    w.offset = 0;
                }
                w.buf.clear();
                let cap = w.buf.capacity();
                if cap < total_bytes {
                    w.buf.reserve(total_bytes - cap);
                }
                for (_, _, _, ref frame, _) in &prepared {
                    w.buf.extend_from_slice(frame);
                }
                let start_off = w.offset;
                let dst_id = w.seg_id;
                let mut tmp = std::mem::take(&mut w.buf);
                let res = w.file.write_all(&tmp).and_then(|()| w.file.sync_data());
                w.buf = {
                    tmp.clear();
                    tmp
                };
                res?;
                w.offset = start_off + total_bytes as u64;
                bp.index.grow_segment(dst_id, w.offset);
                (dst_id, start_off)
            };

            // Atomic CAS update of BlobPackIndex: never overwrite a concurrent newer PUT/DEL!
            for (bucket, key, old_entry, frame, data_off_in_frame) in prepared {
                let flen = frame.len() as u64;
                let new_entry = PackEntry {
                    seg_id: dst_seg_id,
                    data_off: cur_off + data_off_in_frame,
                    data_len: old_entry.data_len,
                    frame_len: flen,
                    meta: old_entry.meta,
                };
                let swapped = bp.index.buckets.get(&bucket).is_some_and(|bmap| {
                    if let Some(mut slot) = bmap.get_mut(&key) {
                        if slot.seg_id == sid && slot.data_off == old_entry.data_off {
                            *slot = new_entry;
                            return true;
                        }
                    }
                    false
                });
                if swapped {
                    bp.index.mark_dead(sid, old_entry.frame_len);
                    stats.objects_moved += 1;
                } else {
                    bp.index.mark_dead(dst_seg_id, flen);
                }
                cur_off += flen;
            }
        }

        // Only unlink `sid` if zero live index entries still point into it.
        let still_live = bp
            .index
            .buckets
            .iter()
            .any(|b| b.iter().any(|e| e.value().seg_id == sid));
        if !still_live {
            bp.index.segments.remove(&sid);
            drop(seg_file);
            let _ = fs::remove_file(segment_path(&bp.pack_dir, sid));
            stats.segments_removed += 1;
            stats.bytes_reclaimed = stats.bytes_reclaimed.saturating_add(seg_size);
        }
    }
    Ok(stats)
}
