//! Cold-start recovery, timestamp lookup, truncation, and zero-decode
//! scatter-gather Fetch over `StoragePort::LogPort` for contiguous Kafka
//! `KBLK` RecordSet entries (`17-3`, hardened `18-2`).

use bytes::Bytes;

use crate::kafka::elr_coalescer::kblk_log_topic;
use crate::storage_port::multimodel::{log_bounds, log_fetch, log_truncate_before};
use crate::storage_port::types::LogRecord;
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

/// Extract `(abs_base_offset, record_count)` from a stored `KBLK` LogRecord.
/// Reads exact Kafka `baseOffset` from RecordBatch v2 header bytes `0..8` when present.
#[inline]
pub fn decode_kblk_record_bounds(rec: &LogRecord) -> Option<(u64, u64)> {
    let (key_ord, cnt) = decode_kblk_log_key(&rec.key)?;
    let abs_base = if rec.value.len() >= 61 {
        let bo = i64::from_be_bytes(rec.value[0..8].try_into().ok()?);
        if bo >= 0 { bo as u64 } else { key_ord }
    } else {
        key_ord
    };
    Some((abs_base, cnt))
}

#[inline]
fn decode_kblk_timestamps(rec: &LogRecord) -> (i64, i64) {
    if rec.value.len() >= 61 {
        if let (Ok(f_arr), Ok(m_arr)) = (
            rec.value[27..35].try_into(),
            rec.value[35..43].try_into(),
        ) {
            let first_ts = i64::from_be_bytes(f_arr);
            let max_ts = i64::from_be_bytes(m_arr);
            return (first_ts, max_ts.max(first_ts));
        }
    }
    (rec.ts_ms, rec.ts_ms)
}

/// Probe `LogPort` bounds once after open/restart/DeleteRecords to recover exact
/// relative `[first_ord, total_len)` above `lwm` (`RPO=0`).
pub fn probe_kblk_log_bounds(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    lwm: u64,
) -> KblkLogBounds {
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
                if let Some((abs_bo, _)) = decode_kblk_record_bounds(r0) {
                    out.first_ord = Some(abs_bo.saturating_sub(lwm));
                }
            }
        }
        if let Ok(tail_recs) = log_fetch(port, &ktopic, part_u32, b.next_offset - 1, 1) {
            if let Some(rt) = tail_recs.first() {
                if let Some((abs_bo, cnt)) = decode_kblk_record_bounds(rt) {
                    out.total_len = abs_bo.saturating_add(cnt).saturating_sub(lwm);
                }
            }
        }
    }
    out
}

/// Find the first live (`offset >= lwm`) `KBLK` batch with `timestamp >= target_ts_ms`.
/// Returns `Some((abs_offset, timestamp_ms))`.
pub fn find_kblk_offset_by_timestamp(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    lwm: u64,
    target_ts_ms: i64,
) -> Option<(u64, i64)> {
    let ktopic = kblk_log_topic(topic);
    let part_u32 = partition.max(0) as u32;
    let b = log_bounds(port, &ktopic, part_u32).ok()?;
    let mut cur = b.earliest_offset;
    while cur < b.next_offset {
        let batch = log_fetch(port, &ktopic, part_u32, cur, 128).ok()?;
        if batch.is_empty() {
            break;
        }
        for rec in batch {
            cur = rec.offset.saturating_add(1);
            let Some((abs_bo, cnt)) = decode_kblk_record_bounds(&rec) else {
                continue;
            };
            if abs_bo.saturating_add(cnt) <= lwm {
                continue;
            }
            let (first_ts, max_ts) = decode_kblk_timestamps(&rec);
            if max_ts >= target_ts_ms || rec.ts_ms >= target_ts_ms {
                let ts_out = if first_ts >= target_ts_ms {
                    first_ts
                } else {
                    max_ts.max(rec.ts_ms)
                };
                return Some((abs_bo.max(lwm), ts_out.max(0)));
            }
        }
    }
    None
}

/// Truncate every `kblk:{topic}` `LogPort` entry whose entire batch ends at or before
/// `target_abs_offset`, reclaiming disk segments on `DeleteRecords(21)` (`18-2`).
pub fn truncate_kblk_before_offset(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    target_abs_offset: u64,
) -> u64 {
    let ktopic = kblk_log_topic(topic);
    let part_u32 = partition.max(0) as u32;
    let Ok(b) = log_bounds(port, &ktopic, part_u32) else {
        return 0;
    };
    let mut trunc_seq = b.earliest_offset;
    let mut cur = b.earliest_offset;
    'scan: while cur < b.next_offset {
        let Ok(batch) = log_fetch(port, &ktopic, part_u32, cur, 128) else {
            break;
        };
        if batch.is_empty() {
            break;
        }
        for rec in batch {
            cur = rec.offset.saturating_add(1);
            let Some((abs_bo, cnt)) = decode_kblk_record_bounds(&rec) else {
                break 'scan;
            };
            if abs_bo.saturating_add(cnt) <= target_abs_offset {
                trunc_seq = cur;
            } else {
                break 'scan;
            }
        }
    }
    if trunc_seq > b.earliest_offset {
        let _ = log_truncate_before(port, &ktopic, part_u32, trunc_seq);
    }
    trunc_seq
}

/// Zero-decode sequential/seek Fetch directly from `StoragePort::LogPort` `kblk:{topic}`.
/// Returns `(chunks, next_cursor)` where `next_cursor = Some((next_rel_ord, next_log_offset))`.
#[allow(clippy::too_many_arguments)]
pub fn fetch_kblk_log_chunks(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    from_abs_offset: u64,
    lwm: u64,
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
            let Some((abs_bo, cnt)) = decode_kblk_record_bounds(&rec) else {
                continue;
            };
            let end_abs = abs_bo.saturating_add(cnt);
            if end_abs <= from_abs_offset {
                continue;
            }
            if abs_bo < from_abs_offset {
                let mut pos = 0usize;
                let mut sub_abs = abs_bo;
                while pos + 61 <= rec.value.len() {
                    let Some(blen_arr) = rec.value.get(pos + 8..pos + 12).and_then(|s| s.try_into().ok()) else {
                        break;
                    };
                    let Some(cnt_arr) = rec.value.get(pos + 57..pos + 61).and_then(|s| s.try_into().ok()) else {
                        break;
                    };
                    let blen = i32::from_be_bytes(blen_arr);
                    let sub_cnt = i32::from_be_bytes(cnt_arr);
                    if blen < 0 || sub_cnt <= 0 {
                        break;
                    }
                    let end = pos.saturating_add(12).saturating_add(blen as usize);
                    if end > rec.value.len() {
                        break;
                    }
                    let sub_end = sub_abs.saturating_add(sub_cnt as u64);
                    if sub_end > from_abs_offset {
                        let sz = end - pos;
                        if !out.is_empty() && used + sz > budget {
                            break;
                        }
                        out.push(Bytes::copy_from_slice(&rec.value[pos..end]));
                        used += sz;
                    }
                    sub_abs = sub_end;
                    pos = end;
                }
                next_cursor = Some((end_abs.saturating_sub(lwm), cur_off));
                continue;
            }
            let sz = rec.value.len();
            if !out.is_empty() && used + sz > budget {
                cur_off = end_off;
                break;
            }
            out.push(Bytes::from(rec.value));
            used += sz;
            next_cursor = Some((end_abs.saturating_sub(lwm), cur_off));
            if used >= budget {
                cur_off = end_off;
                break;
            }
        }
    }
    (out, next_cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kafka::frame::{put_array_len, put_i32, put_i64, put_string, Reader};
    use crate::kafka::{batch_codec, fast_path, log_adapter, offsets_query};
    use crate::lite::model;
    use crate::state;
    use crate::storage_port::multimodel::{log_append, log_bounds};
    use crate::storage_port::types::LogAppendInput;
    use crate::store::{ops, WriteBatch};

    fn push_uvarint(out: &mut Vec<u8>, mut z: u32) {
        loop {
            let mut b = (z & 0x7f) as u8;
            z >>= 7;
            if z != 0 {
                b |= 0x80;
            }
            out.push(b);
            if z == 0 {
                break;
            }
        }
    }

    fn make_kblk_batch(base_off: i64, count: i32, ts_ms: i64) -> Vec<u8> {
        let mut recs = Vec::new();
        for i in 0..count {
            let v = format!("v-{base_off}-{i}");
            let mut body = vec![0u8, 0u8]; // attributes, tsDelta=0
            push_uvarint(&mut body, (i as u32) << 1); // offsetDelta
            body.push(1); // keyLen = -1
            push_uvarint(&mut body, (v.len() as u32) << 1); // valueLen
            body.extend_from_slice(v.as_bytes());
            body.push(0); // headers = 0
            push_uvarint(&mut recs, (body.len() as u32) << 1);
            recs.extend_from_slice(&body);
        }
        let mut buf = Vec::with_capacity(61 + recs.len());
        buf.extend_from_slice(&base_off.to_be_bytes());
        buf.extend_from_slice(&((49 + recs.len()) as i32).to_be_bytes());
        buf.extend_from_slice(&0i32.to_be_bytes());
        buf.push(2);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0i16.to_be_bytes());
        buf.extend_from_slice(&(count - 1).to_be_bytes());
        buf.extend_from_slice(&ts_ms.to_be_bytes());
        buf.extend_from_slice(&ts_ms.to_be_bytes());
        buf.extend_from_slice(&(-1i64).to_be_bytes());
        buf.extend_from_slice(&(-1i16).to_be_bytes());
        buf.extend_from_slice(&(-1i32).to_be_bytes());
        buf.extend_from_slice(&count.to_be_bytes());
        buf.extend_from_slice(&recs);
        batch_codec::seal_hot_batch_template(buf, base_off, ts_ms, ts_ms, ts_ms).to_vec()
    }

    fn list_offsets_v1(sh: &state::Shared, topic: &str, ts: i64) -> (i16, i64, i64) {
        let mut req = Vec::new();
        put_i32(&mut req, -1);
        put_array_len(&mut req, 1);
        put_string(&mut req, topic);
        put_array_len(&mut req, 1);
        put_i32(&mut req, 0);
        put_i64(&mut req, ts);
        let resp = offsets_query::handle_list_offsets(&mut Reader::new(&req), 1, sh).unwrap();
        let mut r = Reader::new(&resp);
        assert_eq!(r.array_len(), Some(Some(1)));
        let _ = r.string().unwrap();
        assert_eq!(r.array_len(), Some(Some(1)));
        assert_eq!(r.i32(), Some(0));
        (r.i16().unwrap(), r.i64().unwrap(), r.i64().unwrap())
    }

    fn delete_records_req(topic: &str, partition: i32, offset: i64) -> Vec<u8> {
        let mut req = Vec::new();
        put_array_len(&mut req, 1);
        put_string(&mut req, topic);
        put_array_len(&mut req, 1);
        put_i32(&mut req, partition);
        put_i64(&mut req, offset);
        put_i32(&mut req, 5000);
        req
    }

    #[tokio::test]
    async fn kblk_list_offsets_delete_records_and_cold_fetch_consistency() {
        let sh = state::testutil::shared_with(state::testutil::test_config());
        let topic = "kblk_18_2";
        let parent = topic.as_bytes();
        let prefix = log_adapter::parent_prefix(&sh, parent);
        let stream = format!("{topic}/p0").into_bytes();
        let meta = model::MetaPayload { created_ms: 1, len: 0, ..Default::default() };
        let mut wb = WriteBatch::default();
        wb.put(model::meta_key(&prefix, &stream), model::encode_meta_at(&meta, 0));
        ops::batch_write(&sh.store, wb).unwrap();

        let port = state::storage_port(&sh);
        let ktopic = kblk_log_topic(topic);
        let mut entries = Vec::new();
        for (base_off, ts_ms) in [(0i64, 1000i64), (20, 2000), (40, 3000)] {
            let mut key = [0u8; 12];
            key[0..8].copy_from_slice(&(base_off as u64).to_be_bytes());
            key[8..12].copy_from_slice(&20u32.to_be_bytes());
            entries.push(LogAppendInput {
                ts_ms,
                flags: 0,
                key: key.to_vec(),
                value: make_kblk_batch(base_off, 20, ts_ms),
                headers: Vec::new(),
            });
        }
        log_append(&port, &ktopic, 0, &entries).unwrap();

        assert_eq!(list_offsets_v1(&sh, topic, -2), (0, -1, 0));
        assert_eq!(list_offsets_v1(&sh, topic, -1), (0, -1, 60));
        assert_eq!(list_offsets_v1(&sh, topic, -3), (0, -1, 60));
        assert_eq!(list_offsets_v1(&sh, topic, 1000), (0, 1000, 0));
        assert_eq!(list_offsets_v1(&sh, topic, 1500), (0, 2000, 20));
        assert_eq!(list_offsets_v1(&sh, topic, 2500), (0, 3000, 40));
        assert_eq!(list_offsets_v1(&sh, topic, 9999), (0, -1, -1));

        // DeleteRecords(25): advances lwm -> 25, truncates batch [0..20) on disk, keeps hwm=60.
        let dr = log_adapter::handle_delete_records(
            &mut Reader::new(&delete_records_req(topic, 0, 25)),
            0,
            &sh,
        )
        .await
        .unwrap();
        let mut r = Reader::new(&dr);
        assert_eq!(r.i32(), Some(0));
        assert_eq!(r.array_len(), Some(Some(1)));
        let _ = r.string().unwrap();
        assert_eq!(r.array_len(), Some(Some(1)));
        assert_eq!(r.i32(), Some(0));
        assert_eq!(r.i64(), Some(25));
        assert_eq!(r.i16(), Some(0));

        let b = log_bounds(&port, &ktopic, 0).unwrap();
        assert_eq!(b.earliest_offset, 1, "batch [0..20) must be truncated from LogPort");

        assert_eq!(list_offsets_v1(&sh, topic, -2), (0, -1, 25));
        assert_eq!(list_offsets_v1(&sh, topic, -1), (0, -1, 60));
        assert_eq!(list_offsets_v1(&sh, topic, 1000), (0, 2000, 25));
        assert_eq!(list_offsets_v1(&sh, topic, 2500), (0, 3000, 40));
        let eff_len = fast_path::ensure_kblk_state(&sh.store, &port, topic, 0, || 0).unwrap();
        assert_eq!(eff_len, 35);
        let (chunks, _) = fetch_kblk_log_chunks(&port, topic, 0, 40, 25, 65536, b.earliest_offset, b.next_offset);
        assert_eq!(chunks.len(), 1);
        assert_eq!(i64::from_be_bytes(chunks[0][0..8].try_into().unwrap()), 40);

        let bad = log_adapter::handle_delete_records(
            &mut Reader::new(&delete_records_req(topic, 0, 999)),
            0,
            &sh,
        )
        .await
        .unwrap();
        let mut r = Reader::new(&bad);
        let _ = (r.i32(), r.array_len(), r.string(), r.array_len(), r.i32(), r.i64());
        assert_eq!(r.i16(), Some(crate::kafka::errors::OFFSET_OUT_OF_RANGE));

        let all = log_adapter::handle_delete_records(
            &mut Reader::new(&delete_records_req(topic, 0, -1)),
            0,
            &sh,
        )
        .await
        .unwrap();
        let mut r = Reader::new(&all);
        let _ = (r.i32(), r.array_len(), r.string(), r.array_len(), r.i32());
        assert_eq!(r.i64(), Some(60));
        assert_eq!(r.i16(), Some(0));
        assert_eq!(list_offsets_v1(&sh, topic, -2), (0, -1, 60));
        assert_eq!(list_offsets_v1(&sh, topic, -1), (0, -1, 60));
        let b2 = log_bounds(&port, &ktopic, 0).unwrap();
        assert_eq!(b2.earliest_offset, b2.next_offset);
    }
}
