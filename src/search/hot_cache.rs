//! Per-index in-memory read cache for Search / Elasticsearch / VectorSet hot paths (`13-4`/`15-3`/`17-4`).
//!
//! Caches decoded `DocRecord`s, `PostEntry` posting lists, `TermStat`s, parsed
//! `_source` `serde_json::Value`s, contiguous `f32`/`inv_norm` `VectorMatrix` tables,
//! sorted `all_docids`, dense `DocSlotTable`s, and Block-Max WAND `SlotPosting`s.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use parking_lot::RwLock;
use serde_json::Value;

use crate::ds::{codec, expire};
use crate::search::bm25::{build_slot_posting, SlotPosting};
use crate::search::index_codec::posting::{remove_posting, upsert_posting};
use crate::search::index_codec::{meta_key, DocRecord, PostEntry, TermStat};
use crate::search::slot_table::DocSlotTable;
use crate::search::vecmath::{VectorMatrix, VectorSetRow};
use crate::store::{self, ops, Store};

const MAX_CACHED_INDEXES: usize = 64;
const MAX_DOCS_PER_INDEX: usize = 100_000;
const MAX_POSTINGS_PER_INDEX: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    store_ptr: usize,
    db_path: PathBuf,
    prefix: Vec<u8>,
    index: Vec<u8>,
}

type TermKey = (Vec<u8>, Vec<u8>);
type PostingList = Arc<Vec<PostEntry>>;
type DocIdList = Arc<Vec<Vec<u8>>>;
pub type TermPositions = (Vec<u8>, Vec<u8>, Vec<u64>);
pub type BatchDocPatch = (Vec<u8>, Option<Arc<DocRecord>>, Option<Arc<Value>>);
pub type BatchPostingPatch = (TermKey, Option<(PostingList, TermStat)>);

/// Cached read-only snapshot for a single `(store, prefix, index)` tuple.
pub struct IndexHotCache {
    expire_ms: u64,
    docs: DashMap<Vec<u8>, Option<Arc<DocRecord>>>,
    postings: DashMap<TermKey, PostingList>,
    termstats: DashMap<TermKey, TermStat>,
    sources: DashMap<Vec<u8>, Option<Arc<Value>>>,
    vectors: RwLock<Option<(u64, Arc<VectorMatrix>)>>,
    all_docids: RwLock<Option<DocIdList>>,
    slot_table: RwLock<Option<Arc<DocSlotTable>>>,
    slot_epoch: AtomicU64,
    postings_complete: AtomicBool,
    wand_postings: DashMap<TermKey, (u64, u64, Arc<SlotPosting>)>,
}

fn new_index_cache(expire_ms: u64) -> IndexHotCache {
    IndexHotCache {
        expire_ms,
        docs: DashMap::new(),
        postings: DashMap::new(),
        termstats: DashMap::new(),
        sources: DashMap::new(),
        vectors: RwLock::new(None),
        all_docids: RwLock::new(None),
        slot_table: RwLock::new(None),
        slot_epoch: AtomicU64::new(1),
        postings_complete: AtomicBool::new(false),
        wand_postings: DashMap::new(),
    }
}

fn load_index_expire_ms(store: &Store, prefix: &[u8], index: &[u8]) -> u64 {
    let key = meta_key(prefix, index);
    match ops::get_physical(store, &key) {
        Ok(Some(raw)) => codec::decode_envelope(&raw).0,
        _ => 0,
    }
}

fn global_cache() -> &'static DashMap<CacheKey, Arc<IndexHotCache>> {
    static CACHE: OnceLock<DashMap<CacheKey, Arc<IndexHotCache>>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

fn cache_key(store: &Store, prefix: &[u8], index: &[u8]) -> CacheKey {
    CacheKey {
        store_ptr: (store as *const Store) as usize,
        db_path: store::db_path(store).to_path_buf(),
        prefix: prefix.to_vec(),
        index: index.to_vec(),
    }
}

/// Obtain the active `Arc<IndexHotCache>` handle once per query (`15-3`).
pub fn get_index_cache(store: &Store, prefix: &[u8], index: &[u8]) -> Arc<IndexHotCache> {
    let key = cache_key(store, prefix, index);
    let map = global_cache();
    let now = expire::now_ms();
    if let Some(entry) = map.get(&key) {
        let exp = entry.value().expire_ms;
        if exp == 0 || !expire::is_expired(exp, now) {
            return Arc::clone(entry.value());
        }
        drop(entry);
        map.remove(&key);
    }
    let expire_ms = load_index_expire_ms(store, prefix, index);
    let created = Arc::new(new_index_cache(expire_ms));
    if expire_ms > 0 && expire::is_expired(expire_ms, now) {
        return created;
    }
    if map.len() >= MAX_CACHED_INDEXES {
        if let Some(victim) = map.iter().next().map(|e| e.key().clone()) {
            map.remove(&victim);
        }
    }
    map.entry(key).or_insert(created).clone()
}

/// Return an existing warm cache without creating a new entry (`17-4`).
pub fn try_get_cached_index(store: &Store, prefix: &[u8], index: &[u8]) -> Option<Arc<IndexHotCache>> {
    let key = cache_key(store, prefix, index);
    let map = global_cache();
    let now = expire::now_ms();
    if let Some(entry) = map.get(&key) {
        let exp = entry.value().expire_ms;
        if exp == 0 || !expire::is_expired(exp, now) {
            return Some(Arc::clone(entry.value()));
        }
        drop(entry);
        map.remove(&key);
    }
    None
}


/// Initialize (or fetch) a cache for a verified-empty index (`num_docs == 0` under
/// index latch) with empty `all_docids`, empty `slot_table`, and `postings_complete=true`
/// so subsequent `_bulk` chunks and immediate post-bulk queries avoid cold LSM rebuilds (`17-4`).
pub fn init_empty_cache(store: &Store, prefix: &[u8], index: &[u8]) -> Arc<IndexHotCache> {
    let idx = get_index_cache(store, prefix, index);
    let mut all_g = idx.all_docids.write();
    if all_g.is_none() {
        *all_g = Some(Arc::new(Vec::new()));
    }
    drop(all_g);
    let mut st_g = idx.slot_table.write();
    if st_g.is_none() {
        *st_g = Some(Arc::new(DocSlotTable::from_pairs(Vec::new())));
        idx.slot_epoch.fetch_add(1, Ordering::Release);
    }
    drop(st_g);
    idx.postings_complete.store(true, Ordering::Release);
    idx
}

/// True when `idx.postings` mirrors all on-disk postings (a miss guarantees empty on disk).
#[inline]
pub fn is_postings_complete(idx: &IndexHotCache) -> bool {
    idx.postings_complete.load(Ordering::Acquire)
}

/// Evict every cached index snapshot across all stores (called by `FLUSHDB`).
pub fn clear_all() {
    global_cache().clear();
}

/// Immediately evict the cached snapshot for `(store, prefix, index)`.
pub fn invalidate(store: &Store, prefix: &[u8], index: &[u8]) {
    global_cache().remove(&cache_key(store, prefix, index));
}

/// Evict any cached snapshot matching `(prefix, index)` across all stores.
pub fn invalidate_by_index(prefix: &[u8], index: &[u8]) {
    let map = global_cache();
    let victims: Vec<CacheKey> = map
        .iter()
        .filter(|e| e.key().prefix == prefix && e.key().index == index)
        .map(|e| e.key().clone())
        .collect();
    for k in victims {
        map.remove(&k);
    }
}

/// Peek a doc's cached state without touching disk: `Some(Some(doc))` = known present,
/// `Some(None)` = known absent (via `docs` tombstone or warm `all_docids`/`slot_table`),
/// `None` = cache miss (caller must read store).
pub fn peek_doc_known(idx: &IndexHotCache, docid: &[u8]) -> Option<Option<Arc<DocRecord>>> {
    if let Some(hit) = idx.docs.get(docid) {
        return Some(hit.value().clone());
    }
    if let Some(tbl) = idx.slot_table.read().as_ref() {
        if tbl.docids.binary_search_by(|d| d.as_slice().cmp(docid)).is_err() {
            return Some(None);
        }
    } else if let Some(all) = idx.all_docids.read().as_ref() {
        if all.binary_search_by(|d| d.as_slice().cmp(docid)).is_err() {
            return Some(None);
        }
    }
    None
}

/// Peek a warm `(posting, termstat)` pair from RAM (`17-4` zero-read `_bulk` merge).
pub fn peek_posting_and_stat(
    idx: &IndexHotCache,
    field: &[u8],
    term: &[u8],
) -> Option<(PostingList, TermStat)> {
    let k = (field.to_vec(), term.to_vec());
    let p = idx.postings.get(&k)?;
    let st = idx.termstats.get(&k)?;
    Some((Arc::clone(p.value()), st.value().clone()))
}

#[inline]
pub fn doclen_in<F>(idx: &IndexHotCache, docid: &[u8], loader: F) -> u64
where
    F: FnOnce() -> Result<Option<DocRecord>, String>,
{
    if let Some(hit) = idx.docs.get(docid) {
        return hit.value().as_ref().map_or(1, |r| r.doclen.max(1));
    }
    let loaded = loader().ok().flatten().map(Arc::new);
    let len = loaded.as_ref().map_or(1, |r| r.doclen.max(1));
    if idx.docs.len() < MAX_DOCS_PER_INDEX {
        idx.docs.insert(docid.to_vec(), loaded);
    }
    len
}

pub fn get_or_load_doc<F>(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    docid: &[u8],
    loader: F,
) -> Result<Option<Arc<DocRecord>>, String>
where
    F: FnOnce() -> Result<Option<DocRecord>, String>,
{
    get_or_load_doc_in(&get_index_cache(store, prefix, index), docid, loader)
}

pub fn get_or_load_doc_in<F>(
    idx: &IndexHotCache,
    docid: &[u8],
    loader: F,
) -> Result<Option<Arc<DocRecord>>, String>
where
    F: FnOnce() -> Result<Option<DocRecord>, String>,
{
    if let Some(hit) = idx.docs.get(docid) {
        return Ok(hit.value().clone());
    }
    let loaded = loader()?.map(Arc::new);
    if idx.docs.len() < MAX_DOCS_PER_INDEX {
        idx.docs.insert(docid.to_vec(), loaded.clone());
    }
    Ok(loaded)
}

pub fn get_or_load_posting<F>(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    term: &[u8],
    loader: F,
) -> Result<PostingList, String>
where
    F: FnOnce() -> Result<Vec<PostEntry>, String>,
{
    get_or_load_posting_in(&get_index_cache(store, prefix, index), field, term, loader)
}

pub fn get_or_load_posting_in<F>(
    idx: &IndexHotCache,
    field: &[u8],
    term: &[u8],
    loader: F,
) -> Result<PostingList, String>
where
    F: FnOnce() -> Result<Vec<PostEntry>, String>,
{
    let pk = (field.to_vec(), term.to_vec());
    if let Some(hit) = idx.postings.get(&pk) {
        return Ok(Arc::clone(hit.value()));
    }
    let loaded = Arc::new(loader()?);
    if idx.postings.len() < MAX_POSTINGS_PER_INDEX {
        idx.postings.insert(pk, Arc::clone(&loaded));
    }
    Ok(loaded)
}

pub fn get_or_load_termstat<F>(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    term: &[u8],
    loader: F,
) -> Result<TermStat, String>
where
    F: FnOnce() -> Result<TermStat, String>,
{
    get_or_load_termstat_in(&get_index_cache(store, prefix, index), field, term, loader)
}

pub fn get_or_load_termstat_in<F>(
    idx: &IndexHotCache,
    field: &[u8],
    term: &[u8],
    loader: F,
) -> Result<TermStat, String>
where
    F: FnOnce() -> Result<TermStat, String>,
{
    let tk = (field.to_vec(), term.to_vec());
    if let Some(hit) = idx.termstats.get(&tk) {
        return Ok(hit.value().clone());
    }
    let loaded = loader()?;
    if idx.termstats.len() < MAX_POSTINGS_PER_INDEX {
        idx.termstats.insert(tk, loaded.clone());
    }
    Ok(loaded)
}

pub fn get_or_load_source<F>(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    docid: &[u8],
    loader: F,
) -> Option<Arc<Value>>
where
    F: FnOnce() -> Option<Value>,
{
    get_or_load_source_in(&get_index_cache(store, prefix, index), docid, loader)
}

pub fn get_or_load_source_in<F>(
    idx: &IndexHotCache,
    docid: &[u8],
    loader: F,
) -> Option<Arc<Value>>
where
    F: FnOnce() -> Option<Value>,
{
    if let Some(hit) = idx.sources.get(docid) {
        return hit.value().clone();
    }
    let loaded = loader().map(Arc::new);
    if idx.sources.len() < MAX_DOCS_PER_INDEX {
        idx.sources.insert(docid.to_vec(), loaded.clone());
    }
    loaded
}

#[inline]
pub fn with_source_in<R, L, F>(idx: &IndexHotCache, docid: &[u8], loader: L, f: F) -> R
where
    L: FnOnce() -> Option<Value>,
    F: FnOnce(&Value) -> R,
{
    if let Some(hit) = idx.sources.get(docid) {
        return match hit.value().as_deref() {
            Some(v) => f(v),
            None => f(&Value::Null),
        };
    }
    let loaded = loader().map(Arc::new);
    let out = match loaded.as_deref() {
        Some(v) => f(v),
        None => f(&Value::Null),
    };
    if idx.sources.len() < MAX_DOCS_PER_INDEX {
        idx.sources.insert(docid.to_vec(), loaded);
    }
    out
}

pub fn get_or_load_slot_table_in<F>(idx: &IndexHotCache, loader: F) -> Arc<DocSlotTable>
where
    F: FnOnce() -> Vec<(Vec<u8>, u64)>,
{
    if let Some(tbl) = idx.slot_table.read().as_ref() {
        return Arc::clone(tbl);
    }
    let built = Arc::new(DocSlotTable::from_pairs(loader()));
    *idx.slot_table.write() = Some(Arc::clone(&built));
    idx.slot_epoch.fetch_add(1, Ordering::Release);
    built
}

/// Cached Block-Max WAND `SlotPosting` synchronized with `slot_epoch` (`17-4`).
#[allow(clippy::too_many_arguments)]
pub fn get_or_load_wand_posting_in(
    idx: &IndexHotCache,
    tbl: &DocSlotTable,
    field: &[u8],
    term: &[u8],
    entries: &[PostEntry],
    avgdl: f64,
    k1: f64,
    b: f64,
) -> Arc<SlotPosting> {
    let epoch = idx.slot_epoch.load(Ordering::Acquire);
    let param_sig = avgdl.to_bits() ^ k1.to_bits().rotate_left(17) ^ b.to_bits().rotate_left(37);
    let key = (field.to_vec(), term.to_vec());
    if let Some(hit) = idx.wand_postings.get(&key) {
        if hit.value().0 == epoch && hit.value().1 == param_sig {
            return Arc::clone(&hit.value().2);
        }
    }
    let built = Arc::new(build_slot_posting(entries, &tbl.docids, &tbl.doclens, avgdl, k1, b));
    if idx.wand_postings.len() < MAX_POSTINGS_PER_INDEX {
        idx.wand_postings.insert(key, (epoch, param_sig, Arc::clone(&built)));
    }
    built
}

pub fn get_or_load_all_docids_in<F>(idx: &IndexHotCache, loader: F) -> DocIdList
where
    F: FnOnce() -> Vec<Vec<u8>>,
{
    if let Some(list) = idx.all_docids.read().as_ref() {
        return Arc::clone(list);
    }
    let mut ids = loader();
    ids.sort();
    let loaded = Arc::new(ids);
    *idx.all_docids.write() = Some(Arc::clone(&loaded));
    loaded
}

/// Lookup or load contiguous `f32`/`inv_norm` `VectorMatrix` for brute-force kNN (`17-4`).
pub fn get_or_load_vectors<F>(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    dim: u64,
    loader: F,
) -> Result<Arc<VectorMatrix>, String>
where
    F: FnOnce() -> Result<Vec<(Vec<u8>, Vec<f64>)>, String>,
{
    let idx = get_index_cache(store, prefix, index);
    if let Some((cached_dim, mat)) = idx.vectors.read().as_ref() {
        if *cached_dim == dim {
            return Ok(Arc::clone(mat));
        }
    }
    let built = Arc::new(VectorMatrix::from_doc_vectors(dim as usize, loader()?));
    *idx.vectors.write() = Some((dim, Arc::clone(&built)));
    Ok(built)
}

/// Lookup or load contiguous `f32`/`inv_norm` `VectorMatrix` for RESP `VSIM` (`17-4`).
pub fn get_or_load_vectorset<F>(
    store: &Store,
    prefix: &[u8],
    key: &[u8],
    dim: u64,
    loader: F,
) -> Result<Arc<VectorMatrix>, String>
where
    F: FnOnce() -> Result<Vec<VectorSetRow>, String>,
{
    let idx = get_index_cache(store, prefix, key);
    if let Some((cached_dim, mat)) = idx.vectors.read().as_ref() {
        if *cached_dim == dim {
            return Ok(Arc::clone(mat));
        }
    }
    let built = Arc::new(VectorMatrix::from_vectorset_rows(dim as usize, loader()?));
    *idx.vectors.write() = Some((dim, Arc::clone(&built)));
    Ok(built)
}

/// Incrementally patch an already-warm index cache after a single-document PUT/DELETE.
#[allow(clippy::too_many_arguments)]
pub fn patch_doc(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    docid: &[u8],
    old_doc: Option<&DocRecord>,
    new_doc: Option<&DocRecord>,
    new_positions: Option<&[TermPositions]>,
) {
    let key = cache_key(store, prefix, index);
    let Some(entry) = global_cache().get(&key) else {
        return;
    };
    let idx = Arc::clone(entry.value());
    drop(entry);

    if let Some(old) = old_doc {
        for tf in &old.terms {
            let k = (tf.field.clone(), tf.term.clone());
            idx.wand_postings.remove(&k);
            if let Some(mut p) = idx.postings.get_mut(&k) {
                let mut vec = (**p.value()).clone();
                let removed = remove_posting(&mut vec, docid);
                *p.value_mut() = Arc::new(vec);
                drop(p);
                if removed {
                    if let Some(mut st) = idx.termstats.get_mut(&k) {
                        st.df = st.df.saturating_sub(1);
                        st.total_tf = st.total_tf.saturating_sub(tf.tf);
                    }
                }
            } else {
                idx.termstats.remove(&k);
            }
        }
    }
    if let Some(new_rec) = new_doc {
        for tf in &new_rec.terms {
            let k = (tf.field.clone(), tf.term.clone());
            idx.wand_postings.remove(&k);
            if let Some(pos_list) = new_positions {
                if let Some(mut p) = idx.postings.get_mut(&k) {
                    let pos: &[u64] = pos_list
                        .iter()
                        .find(|(f, t, _)| f == &tf.field && t == &tf.term)
                        .map_or(&[], |(_, _, v)| v.as_slice());
                    let mut vec = (**p.value()).clone();
                    let is_new = upsert_posting(&mut vec, docid, tf.tf, pos);
                    *p.value_mut() = Arc::new(vec);
                    drop(p);
                    if let Some(mut st) = idx.termstats.get_mut(&k) {
                        if is_new {
                            st.df = st.df.saturating_add(1);
                        }
                        st.total_tf = st.total_tf.saturating_add(tf.tf);
                    }
                } else if idx.postings_complete.load(Ordering::Acquire)
                    && idx.postings.len() < MAX_POSTINGS_PER_INDEX
                {
                    let pos: Vec<u64> = pos_list
                        .iter()
                        .find(|(f, t, _)| f == &tf.field && t == &tf.term)
                        .map_or_else(Vec::new, |(_, _, v)| v.clone());
                    idx.postings.insert(
                        k.clone(),
                        Arc::new(vec![PostEntry { docid: docid.to_vec(), tf: tf.tf, positions: pos }]),
                    );
                    idx.termstats.insert(k, TermStat { df: 1, total_tf: tf.tf });
                } else {
                    idx.postings_complete.store(false, Ordering::Release);
                    idx.termstats.remove(&k);
                }
            } else {
                idx.postings_complete.store(false, Ordering::Release);
                idx.postings.remove(&k);
                idx.termstats.remove(&k);
            }
        }
        let parsed_src = serde_json::from_slice::<Value>(&new_rec.doc).ok().map(Arc::new);
        if idx.docs.len() < MAX_DOCS_PER_INDEX || idx.docs.contains_key(docid) {
            idx.docs.insert(docid.to_vec(), Some(Arc::new(new_rec.clone())));
        }
        if idx.sources.len() < MAX_DOCS_PER_INDEX || idx.sources.contains_key(docid) {
            idx.sources.insert(docid.to_vec(), parsed_src.clone());
        }
        let mut all_g = idx.all_docids.write();
        if let Some(list) = all_g.as_mut() {
            let mut vec = (**list).clone();
            if let Err(pos) = vec.binary_search_by(|d| d.as_slice().cmp(docid)) {
                vec.insert(pos, docid.to_vec());
                *list = Arc::new(vec);
            }
        }
        drop(all_g);
        let mut st_g = idx.slot_table.write();
        if let Some(tbl) = st_g.as_mut() {
            *tbl = Arc::new(tbl.patched(docid, Some(new_rec), parsed_src.as_deref()));
            idx.slot_epoch.fetch_add(1, Ordering::Release);
        }
    } else {
        idx.docs.insert(docid.to_vec(), None);
        idx.sources.insert(docid.to_vec(), None);
        let mut all_g = idx.all_docids.write();
        if let Some(list) = all_g.as_mut() {
            let mut vec = (**list).clone();
            if let Ok(pos) = vec.binary_search_by(|d| d.as_slice().cmp(docid)) {
                vec.remove(pos);
                *list = Arc::new(vec);
            }
        }
        drop(all_g);
        let mut st_g = idx.slot_table.write();
        if let Some(tbl) = st_g.as_mut() {
            *tbl = Arc::new(tbl.patched(docid, None, None));
            idx.slot_epoch.fetch_add(1, Ordering::Release);
        }
    }

    let touched_vec = old_doc.is_some_and(|o| !o.vector.is_empty())
        || new_doc.is_some_and(|n| !n.vector.is_empty());
    if touched_vec {
        *idx.vectors.write() = None;
    }
}

/// O(N + M) batch cache patch for `_bulk` chunks up to 2048 docs (`17-4`):
/// applies already-merged postings/termstats directly and updates `all_docids`
/// & `slot_table` under a single write lock with zero cold eviction.
pub fn patch_docs_batch(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    docs_patch: &[BatchDocPatch],
    postings_patch: Vec<BatchPostingPatch>,
    touched_vec: bool,
) {
    let key = cache_key(store, prefix, index);
    let Some(entry) = global_cache().get(&key) else {
        return;
    };
    let idx = Arc::clone(entry.value());
    drop(entry);

    for (tk, val) in postings_patch {
        idx.wand_postings.remove(&tk);
        match val {
            Some((plist, stat)) => {
                if idx.postings.len() < MAX_POSTINGS_PER_INDEX || idx.postings.contains_key(&tk) {
                    idx.postings.insert(tk.clone(), plist);
                } else {
                    idx.postings_complete.store(false, Ordering::Release);
                }
                if idx.termstats.len() < MAX_POSTINGS_PER_INDEX || idx.termstats.contains_key(&tk) {
                    idx.termstats.insert(tk, stat);
                } else {
                    idx.postings_complete.store(false, Ordering::Release);
                }
            }
            None => {
                idx.postings.remove(&tk);
                idx.termstats.remove(&tk);
            }
        }
    }

    // Normalize docs_patch: guarantee strictly ascending unique docids (last-write-wins, `18-3`).
    let normalized_storage: Vec<&BatchDocPatch>;
    let docs_norm: Vec<&BatchDocPatch> = if docs_patch.windows(2).all(|w| w[0].0 < w[1].0) {
        docs_patch.iter().collect()
    } else {
        let mut indexed: Vec<(usize, &BatchDocPatch)> = docs_patch.iter().enumerate().collect();
        indexed.sort_by(|a, b| a.1 .0.cmp(&b.1 .0).then(a.0.cmp(&b.0)));
        let mut dedup: Vec<&BatchDocPatch> = Vec::with_capacity(indexed.len());
        for (_, item) in indexed {
            if dedup.last().is_some_and(|prev| prev.0 == item.0) {
                if let Some(last) = dedup.last_mut() {
                    *last = item;
                }
            } else {
                dedup.push(item);
            }
        }
        normalized_storage = dedup;
        normalized_storage
    };

    let mut invalidate_vec = touched_vec;
    for (docid, rec_opt, src_opt) in &docs_norm {
        match rec_opt {
            Some(rec) => {
                if !rec.vector.is_empty() {
                    invalidate_vec = true;
                }
                if idx.docs.len() < MAX_DOCS_PER_INDEX || idx.docs.contains_key(docid) {
                    idx.docs.insert(docid.clone(), Some(Arc::clone(rec)));
                }
                if idx.sources.len() < MAX_DOCS_PER_INDEX || idx.sources.contains_key(docid) {
                    idx.sources.insert(docid.clone(), src_opt.clone());
                }
            }
            None => {
                invalidate_vec = true;
                if idx.docs.len() < MAX_DOCS_PER_INDEX || idx.docs.contains_key(docid) {
                    idx.docs.insert(docid.clone(), None);
                } else {
                    idx.docs.remove(docid);
                }
                if idx.sources.len() < MAX_DOCS_PER_INDEX || idx.sources.contains_key(docid) {
                    idx.sources.insert(docid.clone(), None);
                } else {
                    idx.sources.remove(docid);
                }
            }
        }
    }

    // O(N + M) sorted merge for all_docids under a single write lock.
    {
        let mut all_g = idx.all_docids.write();
        if let Some(list) = all_g.as_mut() {
            let mut merged = Vec::with_capacity(list.len() + docs_norm.len());
            let (mut i, mut j) = (0usize, 0usize);
            while i < list.len() && j < docs_norm.len() {
                match list[i].as_slice().cmp(docs_norm[j].0.as_slice()) {
                    std::cmp::Ordering::Less => {
                        merged.push(list[i].clone());
                        i += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        if docs_norm[j].1.is_some() {
                            merged.push(list[i].clone());
                        }
                        i += 1;
                        j += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        if docs_norm[j].1.is_some() {
                            merged.push(docs_norm[j].0.clone());
                        }
                        j += 1;
                    }
                }
            }
            while i < list.len() {
                merged.push(list[i].clone());
                i += 1;
            }
            while j < docs_norm.len() {
                if docs_norm[j].1.is_some() {
                    merged.push(docs_norm[j].0.clone());
                }
                j += 1;
            }
            *list = Arc::new(merged);
        }
    }

    // O(N + M) sorted merge for DocSlotTable + columnar agg caches under a single write lock.
    {
        let mut st_g = idx.slot_table.write();
        if let Some(tbl) = st_g.as_mut() {
            let refs: Vec<(&[u8], Option<&DocRecord>, Option<&Value>)> = docs_norm
                .iter()
                .map(|(id, r, s)| (id.as_slice(), r.as_deref(), s.as_deref()))
                .collect();
            *tbl = Arc::new(tbl.patched_batch(&refs));
            idx.slot_epoch.fetch_add(1, Ordering::Release);
        }
    }

    if invalidate_vec {
        *idx.vectors.write() = None;
    }
}
