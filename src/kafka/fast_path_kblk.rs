//! Kafka Fetch hot-batch / KBLK cold-log / anchor-seek collector (`18-4` split).

use super::*;

/// Zero-copy vectored Fetch collector (`17-3`): serves `HotBatch`, `FetchChunk`,
/// and cold `KBLK` LSM blocks with zero decode/encode/CRC/memcpy.
#[allow(clippy::too_many_arguments)]
pub fn collect_records_vectored(
    store: &Store,
    port: &StoragePort,
    topic: &str,
    partition: i32,
    prefix: &[u8],
    stream: &[u8],
    meta_len: u64,
    meta_last_id: EntryId,
    from_ordinal: u64,
    base_offset: i64,
    codec_id: u8,
    budget: usize,
) -> Result<Vec<Bytes>, String> {
    if from_ordinal >= meta_len {
        return Ok(Vec::new());
    }
    let cell = get_or_create_part(store, topic, partition);
    let (seek_after, start_ord, align_stop_ord, kblk_cold) = {
        let g = cell.read();
        let has_kblk_log = g.kblk_first_ord.is_some() && g.kblk_log_end > g.kblk_log_start;
        if has_kblk_log || (g.indexed_len == meta_len && g.indexed_last_id == meta_last_id) {
            if let Some(chunks) =
                try_collect_hot_batches(&g, from_ordinal, base_offset, codec_id, budget)
            {
                return Ok(chunks);
            }
            if let Some(hit) = g.fetch_chunks.iter().find(|c| {
                c.from_ord == from_ordinal
                    && c.base_offset == base_offset
                    && c.codec_id == codec_id
                    && c.budget == budget
            }) {
                return Ok(hit.chunks.clone());
            }
            if let Some(kfirst) = g.kblk_first_ord {
                if has_kblk_log && from_ordinal >= kfirst && codec_id == 0 {
                    let start_off = match g.kblk_log_cursor {
                        Some((cord, coff)) if cord <= from_ordinal => coff,
                        _ => g.kblk_log_start,
                    };
                    (model::MIN_ID, 0, None, Some((start_off, g.kblk_log_end)))
                } else {
                    let stop = (from_ordinal < kfirst).then_some(kfirst);
                    let a = match g.cursor {
                        Some(c) if c.next_ord == from_ordinal => c,
                        _ => best_anchor(&g.anchors, from_ordinal),
                    };
                    (a.after_id, a.next_ord, stop, None)
                }
            } else {
                let stop = g
                    .hot_batches
                    .front()
                    .filter(|hb| from_ordinal < hb.base_ord && hb.count >= MIN_MULTI_BATCH_RECORDS)
                    .map(|hb| hb.base_ord);
                let a = match g.cursor {
                    Some(c) if c.next_ord == from_ordinal => c,
                    _ => best_anchor(&g.anchors, from_ordinal),
                };
                (a.after_id, a.next_ord, stop, None)
            }
        } else {
            drop(g);
            cell.write().reset_scan_state(meta_len, meta_last_id);
            (model::MIN_ID, 0, None, None)
        }
    };
    if let Some((start_log_off, end_log_off)) = kblk_cold {
        let abs_off = base_offset.max(0) as u64;
        let lwm = abs_off.saturating_sub(from_ordinal);
        let (chunks, next_cursor) = kblk_log::fetch_kblk_log_chunks(
            port, topic, partition, abs_off, lwm, budget, start_log_off, end_log_off,
        );
        if let Some(nc) = next_cursor {
            cell.write().kblk_log_cursor = Some(nc);
        }
        if !chunks.is_empty() {
            return Ok(chunks);
        }
    }

    let base = model::entry_base(prefix, stream);
    let from_key = model::entry_key(prefix, stream, seek_after);
    let (mut ordinal, mut used, mut count, mut base_ms, mut max_ts) = (start_ord, 0usize, 0usize, 0i64, 0i64);
    let mut rec_bytes = Vec::new();
    let mut kblk_chunks: Vec<Bytes> = Vec::new();
    let mut kblk_records: u64 = 0;
    let mut scratch = Vec::with_capacity(256);
    let mut new_anchors: Vec<Anchor> = Vec::new();
    let mut last_taken: Option<Anchor> = None;
    let mut pending_kblc: Option<(u16, u64, Vec<u8>)> = None;

    ops::for_each_from(store, &from_key, true, &mut |k, v| {
        if !k.starts_with(&base) {
            return false;
        }
        let Some(id) = id_from_entry_key(&base, k) else {
            return true;
        };
        if let Some(stop_ord) = align_stop_ord {
            if pending_kblc.is_none() && ordinal >= stop_ord && (count > 0 || !kblk_chunks.is_empty()) {
                return false;
            }
        }
        // Reassemble multi-KV inline KBLC+KSEG block without Titan blob overhead.
        let owned_blk: Option<(u64, Vec<u8>)> = if let Some((rem, bcnt, mut buf)) = pending_kblc.take() {
            if let Some(seg) = decode_kseg_slice(v) {
                buf.extend_from_slice(seg);
                if rem > 1 {
                    pending_kblc = Some((rem - 1, bcnt, buf));
                    return true;
                }
                Some((bcnt, buf))
            } else {
                None
            }
        } else if let Some((chunks, bcnt, first_seg)) = decode_kblc_header(v) {
            if count > 0 && ordinal >= from_ordinal {
                return false;
            }
            let mut buf = Vec::with_capacity(first_seg.len() * chunks as usize);
            buf.extend_from_slice(first_seg);
            pending_kblc = Some((chunks - 1, bcnt, buf));
            return true;
        } else {
            None
        };
        let blk_opt = match (&owned_blk, decode_kblk_slice(v)) {
            (Some((bcnt, buf)), _) => Some((*bcnt, buf.as_slice())),
            (None, Some(pair)) => Some(pair),
            (None, None) => None,
        };
        if let Some((blk_cnt, blk_raw)) = blk_opt {
            let next_ord = ordinal + blk_cnt;
            new_anchors.push(Anchor { next_ord, after_id: id });
            if next_ord <= from_ordinal {
                ordinal = next_ord;
                return true;
            }
            // Stop single-entry prefix right before first KBLK block so next Fetch aligns!
            if count > 0 {
                return false;
            }
            if ordinal == from_ordinal
                && codec_id == 0
                && blk_raw.len() >= 8
                && i64::from_be_bytes([
                    blk_raw[0], blk_raw[1], blk_raw[2], blk_raw[3],
                    blk_raw[4], blk_raw[5], blk_raw[6], blk_raw[7],
                ])
                    == base_offset + kblk_records as i64
            {
                let sz = blk_raw.len();
                if !kblk_chunks.is_empty() && used + sz > budget {
                    return false;
                }
                kblk_chunks.push(Bytes::copy_from_slice(blk_raw));
                used += sz;
                kblk_records += blk_cnt;
                last_taken = Some(Anchor { next_ord, after_id: id });
                ordinal = next_ord;
                return true;
            }
            // Mid-block seek or codec re-encode fallback: parse this single block.
            if !kblk_chunks.is_empty() {
                return false;
            }
            if let Ok(pb) = parse_batch(blk_raw) {
                let skip = from_ordinal.saturating_sub(ordinal) as usize;
                for rec in pb.records.iter().skip(skip) {
                    let sz = 64
                        + rec.key.as_deref().map_or(0, <[u8]>::len)
                        + rec.value.as_deref().map_or(0, <[u8]>::len);
                    if count > 0 && used + sz > budget {
                        return false;
                    }
                    if count == 0 { base_ms = id.ms as i64; max_ts = base_ms; }
                    append_v2_record(
                        &mut rec_bytes,
                        &mut scratch,
                        count,
                        0,
                        rec.key.as_deref(),
                        rec.value.as_deref(),
                        &rec.headers,
                    );
                    used += sz;
                    count += 1;
                }
                if skip + count == pb.records.len() {
                    last_taken = Some(Anchor { next_ord, after_id: id });
                }
            }
            ordinal = next_ord;
            return false;
        }

        if !kblk_chunks.is_empty() {
            return false;
        }
        let next_ord = ordinal + 1;
        if ordinal.is_multiple_of(ANCHOR_STRIDE) {
            new_anchors.push(Anchor { next_ord, after_id: id });
        }
        if ordinal >= from_ordinal {
            if let Some((key, val)) = decode_borrowed_fast(v) {
                let sz = 64 + key.map_or(0, <[u8]>::len) + val.map_or(0, <[u8]>::len);
                if count > 0 && used + sz > budget {
                    return false;
                }
                if count == 0 { base_ms = id.ms as i64; max_ts = base_ms; }
                let ts = id.ms as i64;
                if ts > max_ts { max_ts = ts; }
                append_v2_record(&mut rec_bytes, &mut scratch, count, ts - base_ms, key, val, &[]);
                used += sz;
                count += 1;
                last_taken = Some(Anchor { next_ord, after_id: id });
            } else if let Some(fields) = model::decode_entry(v) {
                let (key, val, headers) = decode_fields_into(fields);
                let sz = 64
                    + key.as_deref().map_or(0, <[u8]>::len)
                    + val.as_deref().map_or(0, <[u8]>::len)
                    + headers.iter().map(|(n, b)| n.len() + b.as_deref().map_or(0, <[u8]>::len) + 8).sum::<usize>();
                if count > 0 && used + sz > budget {
                    return false;
                }
                if count == 0 { base_ms = id.ms as i64; max_ts = base_ms; }
                let ts = id.ms as i64;
                if ts > max_ts { max_ts = ts; }
                append_v2_record(&mut rec_bytes, &mut scratch, count, ts - base_ms, key.as_deref(), val.as_deref(), &headers);
                used += sz;
                count += 1;
                last_taken = Some(Anchor { next_ord, after_id: id });
            }
        }
        ordinal = next_ord;
        true
    })?;

    let result_chunks = if !kblk_chunks.is_empty() {
        kblk_chunks
    } else if count > 0 {
        vec![Bytes::from(finish_batch_from_records(
            base_offset, base_ms, max_ts, count, codec_id, rec_bytes,
        ))]
    } else {
        return Ok(Vec::new());
    };

    let total_bytes: usize = result_chunks.iter().map(Bytes::len).sum();
    let mut g = cell.write();
    if g.indexed_len == meta_len && g.indexed_last_id == meta_last_id {
        for a in new_anchors {
            g.push_anchor(a.next_ord, a.after_id);
        }
        if let Some(lt) = last_taken {
            g.cursor = Some(lt);
        }
        g.insert_fetch_chunk(CachedFetchChunk {
            from_ord: from_ordinal,
            base_offset,
            codec_id,
            budget,
            chunks: result_chunks.clone(),
            total_bytes,
        });
    }
    Ok(result_chunks)
}

fn try_collect_hot_batches(
    g: &PartHotState,
    from_ordinal: u64,
    base_offset: i64,
    codec_id: u8,
    budget: usize,
) -> Option<Vec<Bytes>> {
    if g.hot_batches.is_empty() {
        return None;
    }
    let idx = g.hot_batches.partition_point(|b| b.base_ord + b.count <= from_ordinal);
    let first = g.hot_batches.get(idx)?;
    if first.base_ord != from_ordinal || first.codec_id != codec_id || first.encoded.len() < 8 {
        return None;
    }
    if i64::from_be_bytes(first.encoded[..8].try_into().ok()?) != base_offset {
        return None;
    }
    let eff_budget = budget.min(HOT_FETCH_SOFT_CAP);
    let mut out = Vec::with_capacity(64);
    let mut used = 0usize;
    let mut all_large = true;
    for b in g.hot_batches.iter().skip(idx) {
        if b.codec_id != codec_id {
            break;
        }
        let sz = b.encoded.len();
        if !out.is_empty() && used + sz > eff_budget {
            break;
        }
        if b.count < MIN_MULTI_BATCH_RECORDS {
            all_large = false;
        }
        out.push(b.encoded.clone());
        used += sz;
    }
    if out.len() > 1 && !all_large {
        return None;
    }
    (!out.is_empty()).then_some(out)
}

pub(super) fn best_anchor(anchors: &[Anchor], from_ordinal: u64) -> Anchor {
    if from_ordinal == 0 || anchors.is_empty() {
        return Anchor { next_ord: 0, after_id: model::MIN_ID };
    }
    let pos = anchors.partition_point(|a| a.next_ord <= from_ordinal);
    if pos == 0 {
        Anchor { next_ord: 0, after_id: model::MIN_ID }
    } else {
        anchors[pos - 1]
    }
}

