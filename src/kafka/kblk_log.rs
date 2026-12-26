//! Cold-start recovery and zero-decode scatter-gather Fetch over `StoragePort::LogPort`
//! for contiguous Kafka `KBLK` RecordSet entries (`17-3`).

use bytes::Bytes;

use crate::kafka::elr_coalescer::kblk_log_topic;
use crate::storage_port::multimodel::{log_bounds, log_fetch};
use crate::storage_port::StoragePort;

/// Decoded cold-start bounds of a partition's `kblk:{topic}` `LogPort` stream.
#[derive(Clone, Copy, Debug, Default)]
pub struct KblkLogBounds {
    pub first_ord: Option<u64>,
    pub total_len: u64,
    pub log_start: u64,
    pub log_end: u64,
}

#[inline]
pub fn decode_kblk_log_key(key: &[u8]) -> Option<(u64, u64)> {
    if key.len() < 12 {
        return None;
    }
    let base_ord = u64::from_be_bytes(key[0..8].try_into().ok()?);
    let cnt = u32::from_be_bytes(key[8..12].try_into().ok()?) as u64;
    Some((base_ord, cnt))
}

/// Probe `LogPort` bounds once after open/restart to recover exact `KBLK` offsets (`RPO=0`).
pub fn probe_kblk_log_bounds(port: &StoragePort, topic: &str, partition: i32) -> KblkLogBounds {
    let ktopic = kblk_log_topic(topic);
    let part_u32 = partition.max(0) as u32;
    let Ok(b) = log_bounds(port, &ktopic, part_u32) else {
        return KblkLogBounds::default();
    };
    let mut out = KblkLogBounds {
        first_ord: None,
        total_len: 0,
        log_start: b.earliest_offset,
        log_end: b.next_offset,
    };
    if b.next_offset > b.earliest_offset {
        if let Ok(first_recs) = log_fetch(port, &ktopic, part_u32, b.earliest_offset, 1) {
            if let Some(r0) = first_recs.first() {
                if let Some((bo, _)) = decode_kblk_log_key(&r0.key) {
                    out.first_ord = Some(bo);
                }
            }
        }
        if let Ok(tail_recs) = log_fetch(port, &ktopic, part_u32, b.next_offset - 1, 1) {
            if let Some(rt) = tail_recs.first() {
                if let Some((bo, cnt)) = decode_kblk_log_key(&rt.key) {
                    out.total_len = bo.saturating_add(cnt);
                }
            }
        }
    }
    out
}

/// Zero-decode sequential/seek Fetch directly from `StoragePort::LogPort` `kblk:{topic}`.
/// Returns `(chunks, next_cursor)` where `next_cursor = Some((next_ord, next_log_offset))`.
#[allow(clippy::too_many_arguments)]
pub fn fetch_kblk_log_chunks(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    from_ordinal: u64,
    budget: usize,
    mut cur_off: u64,
    end_off: u64,
) -> (Vec<Bytes>, Option<(u64, u64)>) {
    let ktopic = kblk_log_topic(topic);
    let part_u32 = partition.max(0) as u32;
    let budget = budget.min(1024 * 1024);
    let mut out = Vec::with_capacity(64);
    let mut used = 0usize;
    let mut next_cursor: Option<(u64, u64)> = None;
    while cur_off < end_off {
        let Ok(batch) = log_fetch(port, &ktopic, part_u32, cur_off, 128) else {
            break;
        };
        if batch.is_empty() {
            break;
        }
        for rec in batch {
            cur_off = rec.offset.saturating_add(1);
            let Some((bo, cnt)) = decode_kblk_log_key(&rec.key) else {
                continue;
            };
            let end_ord = bo.saturating_add(cnt);
            if end_ord <= from_ordinal {
                continue;
            }
            if bo < from_ordinal {
                let mut pos = 0usize;
                let mut sub_ord = bo;
                while pos + 61 <= rec.value.len() {
                    let blen = i32::from_be_bytes(rec.value[pos + 8..pos + 12].try_into().unwrap()) as usize;
                    let sub_cnt = i32::from_be_bytes(rec.value[pos + 57..pos + 61].try_into().unwrap()) as u64;
                    let end = pos + 12 + blen;
                    if end > rec.value.len() {
                        break;
                    }
                    if sub_ord >= from_ordinal {
                        let sz = end - pos;
                        if !out.is_empty() && used + sz > budget {
                            break;
                        }
                        out.push(Bytes::copy_from_slice(&rec.value[pos..end]));
                        used += sz;
                    }
                    sub_ord += sub_cnt;
                    pos = end;
                }
                next_cursor = Some((end_ord, cur_off));
                continue;
            }
            let sz = rec.value.len();
            if !out.is_empty() && used + sz > budget {
                cur_off = end_off;
                break;
            }
            out.push(Bytes::from(rec.value));
            used += sz;
            next_cursor = Some((end_ord, cur_off));
            if used >= budget {
                cur_off = end_off;
                break;
            }
        }
    }
    (out, next_cursor)
}
