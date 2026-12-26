//! Kafka hot-path acceleration (`15-4`): bounded per-partition watermark/anchor/
//! hot-ring cache, per-topic compression cache, zero-copy Lite entry encoder, and
//! zero-alloc single-pass O(1)-seek Fetch collector with Kafka<->Lite consistency.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use parking_lot::RwLock;

use crate::kafka::fetch_records::{decode_borrowed_fast, decode_fields_into};
use crate::kafka::log_adapter::{PartitionLogMeta, TopicCompression};
use crate::kafka::produce::headers_json;
use crate::kafka::record::{
    append_v2_record, finish_batch_from_records, Record, RecordHeaders,
};
use crate::lite::model::{self, EntryId};
use crate::store::{self, ops, Store};

const MAX_CACHED_PARTS: usize = 4096;
const ANCHOR_STRIDE: u64 = 64;
const HOT_RING_CAP: usize = 4096;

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

#[derive(Clone)]
struct HotRec {
    ms: u64,
    key: Option<Vec<u8>>,
    value: Option<Vec<u8>>,
    headers: RecordHeaders,
}

struct PartHotState {
    log_meta: Option<PartitionLogMeta>,
    indexed_len: u64,
    indexed_last_id: EntryId,
    anchors: Vec<EntryId>,
    cursor: Option<(u64, EntryId)>,
    ring_base: u64,
    hot_ring: VecDeque<HotRec>,
}

impl PartHotState {
    fn new() -> Self {
        Self { log_meta: None, indexed_len: 0, indexed_last_id: model::MIN_ID, anchors: Vec::new(), cursor: None, ring_base: 0, hot_ring: VecDeque::new() }
    }

    fn reset_scan_state(&mut self, len: u64, last_id: EntryId) {
        self.indexed_len = len;
        self.indexed_last_id = last_id;
        self.anchors.clear();
        self.cursor = None;
        self.ring_base = len;
        self.hot_ring.clear();
    }

    fn record_anchor(&mut self, ord: u64, id: EntryId) {
        if !ord.is_multiple_of(ANCHOR_STRIDE) {
            return;
        }
        let slot = (ord / ANCHOR_STRIDE) as usize;
        if slot == self.anchors.len() {
            self.anchors.push(id);
        } else if slot < self.anchors.len() {
            self.anchors[slot] = id;
        }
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
    Arc::clone(map.entry(k).or_insert_with(|| Arc::new(RwLock::new(PartHotState::new()))).value())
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

#[allow(clippy::too_many_arguments)]
pub fn on_produce(
    store: &Store,
    topic: &str,
    partition: i32,
    prev_len: u64,
    prev_last_id: EntryId,
    new_len: u64,
    new_high: u64,
    codec_id: u8,
    ids: &[EntryId],
    records: &[Record],
) {
    let cell = get_or_create_part(store, topic, partition);
    let mut g = cell.write();
    if let Some(m) = g.log_meta.as_mut() {
        m.next_offset = m.next_offset.max(new_high);
        m.last_codec = codec_id;
    }
    let contiguous = g.indexed_len == prev_len && (prev_len == 0 || g.indexed_last_id == prev_last_id);
    if !contiguous {
        g.reset_scan_state(prev_len, prev_last_id);
    }
    for (idx, (id, rec)) in ids.iter().zip(records.iter()).enumerate() {
        let rel = prev_len + idx as u64;
        g.record_anchor(rel, *id);
        if g.hot_ring.is_empty() {
            g.ring_base = rel;
        }
        if g.hot_ring.len() >= HOT_RING_CAP {
            g.hot_ring.pop_front();
            g.ring_base += 1;
        }
        g.hot_ring.push_back(HotRec {
            ms: id.ms,
            key: rec.key.clone(),
            value: rec.value.clone(),
            headers: rec.headers.clone(),
        });
    }
    g.indexed_len = new_len;
    if let Some(&last) = ids.last() {
        g.indexed_last_id = last;
    }
}

pub fn on_delete_records(store: &Store, topic: &str, partition: i32, meta: PartitionLogMeta) {
    let cell = get_or_create_part(store, topic, partition);
    let mut g = cell.write();
    g.log_meta = Some(meta);
    g.anchors.clear();
    g.cursor = None;
    g.hot_ring.clear();
    g.ring_base = 0;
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

/// Zero-alloc Fetch collector (`15-4`): shared-lock read path, tail hot-ring hit,
/// O(1) cursor/anchor seek, and single-pass direct v2 record encoding.
#[allow(clippy::too_many_arguments)]
pub fn collect_records_fast(
    store: &Store,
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
) -> Result<Vec<u8>, String> {
    if from_ordinal >= meta_len {
        return Ok(Vec::new());
    }
    let cell = get_or_create_part(store, topic, partition);
    let (seek_after, start_ord) = {
        let g = cell.read();
        if g.indexed_len == meta_len && g.indexed_last_id == meta_last_id {
            let ring_end = g.ring_base + g.hot_ring.len() as u64;
            if !g.hot_ring.is_empty() && from_ordinal >= g.ring_base && from_ordinal < ring_end {
                let start_idx = (from_ordinal - g.ring_base) as usize;
                let (mut used, mut count, mut base_ms, mut max_ts) = (0usize, 0usize, 0i64, 0i64);
                let mut rec_bytes = Vec::with_capacity(budget.min(256 * 1024));
                let mut scratch = Vec::with_capacity(256);
                for rec in g.hot_ring.iter().skip(start_idx) {
                    let sz = 64 + rec.key.as_deref().map_or(0, <[u8]>::len) + rec.value.as_deref().map_or(0, <[u8]>::len)
                        + rec.headers.iter().map(|(n, v)| n.len() + v.as_deref().map_or(0, <[u8]>::len) + 8).sum::<usize>();
                    if count > 0 && used + sz > budget {
                        break;
                    }
                    if count == 0 { base_ms = rec.ms as i64; max_ts = base_ms; }
                    let ts = rec.ms as i64;
                    if ts > max_ts { max_ts = ts; }
                    append_v2_record(&mut rec_bytes, &mut scratch, count, ts - base_ms, rec.key.as_deref(), rec.value.as_deref(), &rec.headers);
                    used += sz;
                    count += 1;
                }
                drop(g);
                return Ok(if count == 0 { Vec::new() } else { finish_batch_from_records(base_offset, base_ms, max_ts, count, codec_id, rec_bytes) });
            }
            match g.cursor {
                Some((c_ord, c_id)) if c_ord == from_ordinal => (c_id, c_ord),
                _ => best_anchor(&g.anchors, from_ordinal),
            }
        } else {
            drop(g);
            cell.write().reset_scan_state(meta_len, meta_last_id);
            (model::MIN_ID, 0)
        }
    };

    let base = model::entry_base(prefix, stream);
    let from_key = model::entry_key(prefix, stream, seek_after);
    let (mut ordinal, mut used, mut count, mut base_ms, mut max_ts) = (start_ord, 0usize, 0usize, 0i64, 0i64);
    let mut rec_bytes = Vec::with_capacity(budget.min(1024 * 1024));
    let mut scratch = Vec::with_capacity(256);
    let mut new_anchors: Vec<(u64, EntryId)> = Vec::new();
    let mut last_taken_id: Option<EntryId> = None;

    ops::for_each_from(store, &from_key, true, &mut |k, v| {
        if !k.starts_with(&base) {
            return false;
        }
        let Some(id) = id_from_entry_key(&base, k) else {
            return true;
        };
        if ordinal.is_multiple_of(ANCHOR_STRIDE) {
            new_anchors.push((ordinal, id));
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
                last_taken_id = Some(id);
            } else if let Some(fields) = model::decode_entry(v) {
                let (key, val, headers) = decode_fields_into(fields);
                let sz = 64 + key.as_deref().map_or(0, <[u8]>::len) + val.as_deref().map_or(0, <[u8]>::len)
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
                last_taken_id = Some(id);
            }
        }
        ordinal += 1;
        true
    })?;

    if !new_anchors.is_empty() || last_taken_id.is_some() {
        let mut g = cell.write();
        if g.indexed_len == meta_len && g.indexed_last_id == meta_last_id {
            for (o, id) in new_anchors {
                g.record_anchor(o, id);
            }
            if let Some(lid) = last_taken_id {
                g.cursor = Some((from_ordinal + count as u64, lid));
            }
        }
    }

    if count == 0 {
        return Ok(Vec::new());
    }
    Ok(finish_batch_from_records(base_offset, base_ms, max_ts, count, codec_id, rec_bytes))
}

fn best_anchor(anchors: &[EntryId], from_ordinal: u64) -> (EntryId, u64) {
    if from_ordinal == 0 || anchors.is_empty() {
        return (model::MIN_ID, 0);
    }
    let slot = (((from_ordinal - 1) / ANCHOR_STRIDE) as usize).min(anchors.len() - 1);
    (anchors[slot], (slot as u64) * ANCHOR_STRIDE + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_anchor_and_borrowed_decode_fast_path() {
        let anchors: Vec<EntryId> = (0..5).map(|i| EntryId { ms: 1000 + i * 64, seq: 0 }).collect();
        assert_eq!(best_anchor(&anchors, 0), (model::MIN_ID, 0));
        assert_eq!(best_anchor(&anchors, 130).1, 129);
        let raw = model::encode_entry(&[(b"k", b"k1"), (b"v", b"val1")]);
        assert_eq!(decode_borrowed_fast(&raw), Some((Some(b"k1".as_slice()), Some(b"val1".as_slice()))));
        let raw_null = model::encode_entry(&[(b"__null__", b"")]);
        assert_eq!(decode_borrowed_fast(&raw_null), Some((None, None)));
    }
}
