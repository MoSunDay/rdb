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
                lsm_len_loader()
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
        let init_len = if b.first_ord.is_some() { lsm_len.max(b.total_len) } else { 0 };
        g.kblk_staged_len = init_len;
        g.kblk_total_len = init_len;
        g.kblk_log_start = b.log_start;
        g.kblk_log_end = b.log_end;
    }
    Ok(if g.kblk_first_ord.is_some() {
        lsm_len.max(g.kblk_total_len)
    } else {
        lsm_len
    })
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

#[path = "fast_path_kblk.rs"]
mod fast_path_kblk;
pub use self::fast_path_kblk::collect_records_vectored;
#[cfg(test)]
use self::fast_path_kblk::best_anchor;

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
