//! Kafka hot-path acceleration (`15-4` & `17-3`): bounded per-partition
//! watermark/anchor/`HotBatch` zero-copy cache, cold `KBLK` direct block
//! pass-through, per-topic compression cache, and O(log A)-seek Fetch collector.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use dashmap::DashMap;
use parking_lot::RwLock;

use crate::kafka::batch_codec::{
    decode_kblc_header, decode_kblk_slice, decode_kseg_slice, HotBatch, KBLK_MIN_RECORDS,
};
use crate::kafka::fetch_records::{decode_borrowed_fast, decode_fields_into};
use crate::kafka::log_adapter::{PartitionLogMeta, TopicCompression};
use crate::kafka::produce::headers_json;
use crate::kafka::record::{append_v2_record, finish_batch_from_records, parse_batch, Record};
use crate::kafka::kblk_log;
use crate::lite::model::{self, EntryId};
use crate::storage_port::StoragePort;
use crate::store::{self, ops, Store};

const MAX_CACHED_PARTS: usize = 4096;
const ANCHOR_STRIDE: u64 = 64;
const HOT_BATCH_MEM_CAP: usize = 256 * 1024 * 1024;
const FETCH_CHUNK_SLOTS: usize = 16;
const FETCH_CHUNK_MEM_CAP: usize = 64 * 1024 * 1024;
const MIN_MULTI_BATCH_RECORDS: u64 = KBLK_MIN_RECORDS as u64;
const HOT_FETCH_SOFT_CAP: usize = 1024 * 1024;

#[derive(Hash, PartialEq, Eq, Clone)]
struct PartKey {
    store_ptr: usize,
    db_path: PathBuf,
    topic: String,
    partition: i32,
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct TopicKey {
    store_ptr: usize,
    db_path: PathBuf,
    topic: String,
}

/// Exact LSM seek point: scanning strictly AFTER `after_id` starts at `next_ord`.
#[derive(Clone, Copy)]
struct Anchor {
    next_ord: u64,
    after_id: EntryId,
}

#[derive(Clone)]
struct CachedFetchChunk {
    from_ord: u64,
    base_offset: i64,
    codec_id: u8,
    budget: usize,
    chunks: Vec<Bytes>,
    total_bytes: usize,
}

struct PartHotState {
    child_cache: Option<(i64, Vec<u8>)>,
    log_meta: Option<PartitionLogMeta>,
    indexed_len: u64,
    indexed_last_id: EntryId,
    anchors: Vec<Anchor>,
    cursor: Option<Anchor>,
    hot_batches: VecDeque<HotBatch>,
    hot_bytes: usize,
    fetch_chunks: VecDeque<CachedFetchChunk>,
    chunk_bytes: usize,
    kblk_probed: bool,
    kblk_first_ord: Option<u64>,
    kblk_staged_len: u64,
    kblk_total_len: u64,
    kblk_log_start: u64,
    kblk_log_end: u64,
    kblk_log_cursor: Option<(u64, u64)>,
}

impl PartHotState {
    fn new() -> Self {
        Self {
            child_cache: None, log_meta: None,
            indexed_len: 0, indexed_last_id: model::MIN_ID, anchors: Vec::new(), cursor: None,
            hot_batches: VecDeque::new(), hot_bytes: 0, fetch_chunks: VecDeque::new(), chunk_bytes: 0,
            kblk_probed: false, kblk_first_ord: None, kblk_staged_len: 0, kblk_total_len: 0,
            kblk_log_start: 0, kblk_log_end: 0, kblk_log_cursor: None,
        }
    }

    fn reset_scan_state(&mut self, len: u64, last_id: EntryId) {
        self.indexed_len = len;
        self.indexed_last_id = last_id;
        self.anchors.clear();
        self.cursor = None;
        self.hot_batches.clear();
        self.hot_bytes = 0;
        self.fetch_chunks.clear();
        self.chunk_bytes = 0;
        self.kblk_log_cursor = None;
    }

    fn push_anchor(&mut self, next_ord: u64, after_id: EntryId) {
        if let Some(last) = self.anchors.last() {
            if next_ord <= last.next_ord || next_ord - last.next_ord < ANCHOR_STRIDE {
                return;
            }
        } else if next_ord < ANCHOR_STRIDE {
            return;
        }
        self.anchors.push(Anchor { next_ord, after_id });
    }

    fn push_hot_batch(&mut self, batch: HotBatch) {
        let sz = batch.encoded.len();
        if sz > HOT_BATCH_MEM_CAP {
            self.hot_batches.clear();
            self.hot_bytes = 0;
            return;
        }
        while self.hot_bytes + sz > HOT_BATCH_MEM_CAP {
            let Some(old) = self.hot_batches.pop_front() else {
                self.hot_bytes = 0;
                break;
            };
            self.hot_bytes = self.hot_bytes.saturating_sub(old.encoded.len());
        }
        self.hot_bytes += sz;
        self.hot_batches.push_back(batch);
    }

    fn insert_fetch_chunk(&mut self, chunk: CachedFetchChunk) {
        let sz = chunk.total_bytes;
        if !(16 * 1024..=FETCH_CHUNK_MEM_CAP / 2).contains(&sz) {
            return;
        }
        if self.fetch_chunks.iter().any(|c| {
            c.from_ord == chunk.from_ord
                && c.base_offset == chunk.base_offset
                && c.codec_id == chunk.codec_id
                && c.budget == chunk.budget
        }) {
            return;
        }
        while self.fetch_chunks.len() >= FETCH_CHUNK_SLOTS
            || self.chunk_bytes + sz > FETCH_CHUNK_MEM_CAP
        {
            let Some(old) = self.fetch_chunks.pop_front() else {
                self.chunk_bytes = 0;
                break;
            };
            self.chunk_bytes = self.chunk_bytes.saturating_sub(old.total_bytes);
        }
        self.chunk_bytes += sz;
        self.fetch_chunks.push_back(chunk);
    }
}

fn part_cache() -> &'static DashMap<PartKey, Arc<RwLock<PartHotState>>> {
    static CACHE: OnceLock<DashMap<PartKey, Arc<RwLock<PartHotState>>>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

fn comp_cache() -> &'static DashMap<TopicKey, TopicCompression> {
    static CACHE: OnceLock<DashMap<TopicKey, TopicCompression>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

fn pkey(store: &Store, topic: &str, partition: i32) -> PartKey {
    PartKey { store_ptr: (store as *const Store) as usize, db_path: store::db_path(store).to_path_buf(), topic: topic.to_string(), partition }
}

fn tkey(store: &Store, topic: &str) -> TopicKey {
    TopicKey { store_ptr: (store as *const Store) as usize, db_path: store::db_path(store).to_path_buf(), topic: topic.to_string() }
}

fn get_or_create_part(store: &Store, topic: &str, partition: i32) -> Arc<RwLock<PartHotState>> {
    let k = pkey(store, topic, partition);
    let map = part_cache();
    if let Some(e) = map.get(&k) {
        return Arc::clone(e.value());
    }
    if map.len() >= MAX_CACHED_PARTS {
        if let Some(v) = map.iter().next().map(|e| e.key().clone()) {
            map.remove(&v);
        }
    }
    Arc::clone(
        map.entry(k)
            .or_insert_with(|| Arc::new(RwLock::new(PartHotState::new())))
            .value(),
    )
}

pub fn get_or_load_part_meta<F: FnOnce() -> PartitionLogMeta>(
    store: &Store,
    topic: &str,
    partition: i32,
    loader: F,
) -> PartitionLogMeta {
    let cell = get_or_create_part(store, topic, partition);
    if let Some(m) = cell.read().log_meta {
        return m;
    }
    let loaded = loader();
    let out = *cell.write().log_meta.get_or_insert(loaded);
    out
}

pub fn get_or_load_compression<F: FnOnce() -> TopicCompression>(
    store: &Store,
    topic: &str,
    loader: F,
) -> TopicCompression {
    let k = tkey(store, topic);
    if let Some(hit) = comp_cache().get(&k) {
        return *hit.value();
    }
    let mode = loader();
    comp_cache().insert(k, mode);
    mode
}

/// Record a single-entry produced batch into anchors + `HotBatch` ring (`17-3`).
#[allow(clippy::too_many_arguments)]
pub fn on_produce_batch(
    store: &Store,
    topic: &str,
    partition: i32,
    prev_len: u64,
    prev_last_id: EntryId,
    new_len: u64,
    new_high: u64,
    codec_id: u8,
    ids: &[EntryId],
    hot_batch: Option<HotBatch>,
) {
    let cell = get_or_create_part(store, topic, partition);
    let mut g = cell.write();
    if let Some(m) = g.log_meta.as_mut() {
        m.next_offset = m.next_offset.max(new_high);
        m.last_codec = codec_id;
    }
    let contiguous =
        g.indexed_len == prev_len && (prev_len == 0 || g.indexed_last_id == prev_last_id);
    if !contiguous {
        g.reset_scan_state(prev_len, prev_last_id);
    }
    for (idx, id) in ids.iter().enumerate() {
        g.push_anchor(prev_len + idx as u64 + 1, *id);
    }
    if let Some(hb) = hot_batch {
        append_hot_batch(&mut g, hb);
    }
    g.indexed_len = new_len;
    if let Some(&last) = ids.last() {
        g.indexed_last_id = last;
    }
}

/// O(1) update for contiguous `KBLK` batch produce (zero per-record loops!).
#[allow(clippy::too_many_arguments)]
pub fn on_produce_kblk(
    store: &Store,
    topic: &str,
    partition: i32,
    prev_len: u64,
    prev_last_id: EntryId,
    new_len: u64,
    new_high: u64,
    first_id: EntryId,
    last_id: EntryId,
    hot_batch: HotBatch,
) {
    let cell = get_or_create_part(store, topic, partition);
    let mut g = cell.write();
    if let Some(m) = g.log_meta.as_mut() {
        m.next_offset = m.next_offset.max(new_high);
        m.last_codec = 0;
    }
    let contiguous =
        g.indexed_len == prev_len && (prev_len == 0 || g.indexed_last_id == prev_last_id);
    if !contiguous {
        g.reset_scan_state(prev_len, prev_last_id);
    }
    g.push_anchor(new_len, first_id);
    append_hot_batch(&mut g, hot_batch);
    g.indexed_len = new_len;
    g.indexed_last_id = last_id;
}

fn append_hot_batch(g: &mut PartHotState, hb: HotBatch) {
    if g.hot_batches
        .back()
        .is_none_or(|last| last.base_ord + last.count == hb.base_ord)
    {
        g.push_hot_batch(hb);
    } else {
        g.hot_batches.clear();
        g.hot_bytes = 0;
        g.push_hot_batch(hb);
    }
}

/// Probe `LogPort` once per partition and return `lsm_len.max(kblk_total_len)` (always fresh for LSM writes).
pub fn ensure_kblk_state<F: FnOnce() -> u64>(
    store: &Store,
    port: &StoragePort,
    topic: &str,
    partition: i32,
    lsm_len_loader: F,
) -> Result<u64, String> {
    let cell = get_or_create_part(store, topic, partition);
    {
        let g = cell.read();
        if g.kblk_probed {
            return Ok(if g.kblk_first_ord.is_some() {
                g.kblk_total_len
            } else {
                lsm_len_loader().max(g.kblk_total_len)
            });
        }
    }
    let lsm_len = lsm_len_loader();
    let lwm = crate::kafka::log_adapter::load_partition_meta(port, topic, partition).low_watermark;
    let b = kblk_log::probe_kblk_log_bounds(port, topic, partition, lwm);
    let mut g = cell.write();
    if !g.kblk_probed {
        g.kblk_probed = true;
        g.kblk_first_ord = b.first_ord;
        let init_len = lsm_len.max(b.total_len);
        g.kblk_staged_len = init_len;
        g.kblk_total_len = init_len;
        g.kblk_log_start = b.log_start;
        g.kblk_log_end = b.log_end;
    }
    Ok(lsm_len.max(g.kblk_total_len))
}

/// Cached partition child queue lookup (`p<N>`/`q<N>`), coherent with `streams_live` changes.
pub fn resolve_child_cached<F: FnOnce() -> Result<Option<Vec<u8>>, i16>>(
    store: &Store,
    topic: &str,
    partition: i32,
    streams_live: i64,
    loader: F,
) -> Result<Option<Vec<u8>>, i16> {
    let cell = get_or_create_part(store, topic, partition);
    if let Some((epoch, ref child)) = cell.read().child_cache {
        if epoch == streams_live {
            return Ok(Some(child.clone()));
        }
    }
    let resolved = loader()?;
    if let Some(ref c) = resolved {
        cell.write().child_cache = Some((streams_live, c.clone()));
    }
    Ok(resolved)
}

/// Update `PartHotState` after a durable `LogPort` `KBLK` wave (`RPO=0`).
#[allow(clippy::too_many_arguments)]
pub fn on_produce_kblk_log(
    store: &Store,
    topic: &str,
    partition: i32,
    first_ord_written: u64,
    new_total_len: u64,
    new_high: u64,
    log_end_off: u64,
    batches: Vec<HotBatch>,
) {
    let cell = get_or_create_part(store, topic, partition);
    let mut g = cell.write();
    if let Some(m) = g.log_meta.as_mut() {
        m.next_offset = m.next_offset.max(new_high);
        m.last_codec = 0;
    }
    g.kblk_probed = true;
    if g.kblk_first_ord.is_none() {
        g.kblk_first_ord = Some(first_ord_written);
        g.kblk_log_start = log_end_off.saturating_sub(batches.len() as u64);
    }
    g.kblk_staged_len = g.kblk_staged_len.max(new_total_len);
    g.kblk_total_len = g.kblk_total_len.max(new_total_len);
    g.kblk_log_end = g.kblk_log_end.max(log_end_off);
    for hb in batches {
        append_hot_batch(&mut g, hb);
    }
    g.indexed_len = g.indexed_len.max(new_total_len);
}

pub fn on_delete_records(store: &Store, topic: &str, partition: i32, meta: PartitionLogMeta) {
    let cell = get_or_create_part(store, topic, partition);
    let mut g = cell.write();
    g.log_meta = Some(meta);
    g.kblk_probed = false;
    g.kblk_first_ord = None;
    g.kblk_staged_len = 0;
    g.kblk_total_len = 0;
    g.kblk_log_start = 0;
    g.kblk_log_end = 0;
    g.reset_scan_state(0, model::MIN_ID);
}

pub fn invalidate_topic(topic: &str) {
    part_cache().retain(|k, _| k.topic != topic);
    comp_cache().retain(|k, _| k.topic != topic);
}

pub fn clear_all() {
    part_cache().clear();
    comp_cache().clear();
}

/// Single-pass zero-intermediate-Vec encoder from Kafka `Record` to Lite entry bytes.
pub fn encode_record_entry(rec: &Record) -> Vec<u8> {
    let hdr_bytes = (!rec.headers.is_empty()).then(|| headers_json(&rec.headers).into_bytes());
    let mut pairs: [(&[u8], &[u8]); 3] = [(&[], &[]); 3];
    let mut n = 0usize;
    if let Some(k) = &rec.key {
        pairs[n] = (b"k", k.as_slice());
        n += 1;
    }
    pairs[n] = match &rec.value {
        Some(v) => (b"v", v.as_slice()),
        None => (b"__null__", b""),
    };
    n += 1;
    if let Some(h) = &hdr_bytes {
        pairs[n] = (b"h", h.as_slice());
        n += 1;
    }
    model::encode_entry(&pairs[..n])
}

#[inline]
fn id_from_entry_key(base: &[u8], k: &[u8]) -> Option<EntryId> {
    let sfx = k.get(base.len()..)?;
    if sfx.len() != 16 {
        return None;
    }
    Some(EntryId {
        ms: u64::from_be_bytes(sfx[..8].try_into().ok()?),
        seq: u64::from_be_bytes(sfx[8..].try_into().ok()?),
    })
}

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
                && i64::from_be_bytes(blk_raw[..8].try_into().unwrap())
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

fn best_anchor(anchors: &[Anchor], from_ordinal: u64) -> Anchor {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_anchor_and_borrowed_decode_fast_path() {
        let anchors: Vec<Anchor> = (1..=5)
            .map(|i| Anchor { next_ord: i * 64, after_id: EntryId { ms: 1000 + i * 64, seq: 0 } })
            .collect();
        assert_eq!(best_anchor(&anchors, 0).next_ord, 0);
        assert_eq!(best_anchor(&anchors, 130).next_ord, 128);
        let raw = model::encode_entry(&[(b"k", b"k1"), (b"v", b"val1")]);
        assert_eq!(decode_borrowed_fast(&raw), Some((Some(b"k1".as_slice()), Some(b"val1".as_slice()))));
        let raw_null = model::encode_entry(&[(b"__null__", b"")]);
        assert_eq!(decode_borrowed_fast(&raw_null), Some((None, None)));
    }
}
