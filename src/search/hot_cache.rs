//! Per-index in-memory read cache for Search / Elasticsearch hot paths (`13-4` / `15-3`).
//!
//! Caches decoded `DocRecord`s, `PostEntry` posting lists, `TermStat`s, parsed
//! `_source` `serde_json::Value`s, dense vector tables, and sorted `all_docids`
//! snapshots per `(store_ptr, db_path, prefix, index)`.
//!
//! **Strong consistency guarantee**:
//! - Every single-doc PUT/DELETE (`es::write`) and small `_bulk` (`es::bulk_batch`)
//!   incrementally patches the warm cache via `patch_doc` (updating `docs`, `sources`,
//!   `all_docids`, and warm `postings`/`termstats` in-place while invalidating only
//!   mutated cold/vector entries).
//! - Structural DDL, large `_bulk`, `FT.DROP`, `DEL`, `FLUSHDB`, and passive TTL
//!   expiry immediately evict via `invalidate` / `invalidate_by_index` / `clear_all`.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use parking_lot::RwLock;
use serde_json::Value;

use crate::ds::{codec, expire};
use crate::search::index_codec::posting::{remove_posting, upsert_posting};
use crate::search::slot_table::DocSlotTable;
use crate::search::index_codec::{meta_key, DocRecord, PostEntry, TermStat};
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
type VectorList = Arc<Vec<(Vec<u8>, Vec<f64>)>>;
type DocIdList = Arc<Vec<Vec<u8>>>;
pub type TermPositions = (Vec<u8>, Vec<u8>, Vec<u64>);

/// Cached read-only snapshot for a single `(store, prefix, index)` tuple.
pub struct IndexHotCache {
    expire_ms: u64,
    docs: DashMap<Vec<u8>, Option<Arc<DocRecord>>>,
    postings: DashMap<TermKey, PostingList>,
    termstats: DashMap<TermKey, TermStat>,
    sources: DashMap<Vec<u8>, Option<Arc<Value>>>,
    vectors: RwLock<Option<(u64, VectorList)>>,
    all_docids: RwLock<Option<DocIdList>>,
    slot_table: RwLock<Option<Arc<DocSlotTable>>>,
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

/// Obtain the active `Arc<IndexHotCache>` handle once per query (`15-3`),
/// avoiding repeated `PathBuf`/`Vec` allocations and `clock_gettime` checks
/// across thousands of documents.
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

/// Evict every cached index snapshot across all stores (called by `FLUSHDB`).
pub fn clear_all() {
    global_cache().clear();
}

/// Immediately evict the cached snapshot for `(store, prefix, index)`.
pub fn invalidate(store: &Store, prefix: &[u8], index: &[u8]) {
    let key = cache_key(store, prefix, index);
    global_cache().remove(&key);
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

/// Direct `doclen` lookup on a pre-fetched `IndexHotCache` (zero `Arc::clone`
/// and zero `get_index_cache` overhead on hit).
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

/// Lookup or load a decoded `DocRecord` (`Arc`-shared, zero clone on hit).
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
    let idx = get_index_cache(store, prefix, index);
    get_or_load_doc_in(&idx, docid, loader)
}

/// Direct `DocRecord` lookup on a pre-fetched `IndexHotCache`.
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

/// Lookup or load a posting list (`Arc`-shared, zero clone on hit).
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
    let idx = get_index_cache(store, prefix, index);
    get_or_load_posting_in(&idx, field, term, loader)
}

/// Direct posting list lookup on a pre-fetched `IndexHotCache`.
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

/// Lookup or load a `TermStat`.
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
    let idx = get_index_cache(store, prefix, index);
    get_or_load_termstat_in(&idx, field, term, loader)
}

/// Direct `TermStat` lookup on a pre-fetched `IndexHotCache`.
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

/// Lookup or parse a document's JSON `_source` (`Arc<Value>`, zero JSON re-parse on hit).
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
    let idx = get_index_cache(store, prefix, index);
    get_or_load_source_in(&idx, docid, loader)
}

/// Direct `_source` lookup on a pre-fetched `IndexHotCache`.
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

/// Visit a document's cached `_source` `&Value` directly under the shard read
/// guard without cloning `Arc<Value>` (`15-3` zero-clone agg hot path).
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

/// Cached dense `DocSlotTable` for zero-hash BM25 & columnar agg execution (`15-3`).
pub fn get_or_load_slot_table_in<F>(idx: &IndexHotCache, loader: F) -> Arc<DocSlotTable>
where
    F: FnOnce() -> Vec<(Vec<u8>, u64)>,
{
    if let Some(tbl) = idx.slot_table.read().as_ref() {
        return Arc::clone(tbl);
    }
    let built = Arc::new(DocSlotTable::from_pairs(loader()));
    *idx.slot_table.write() = Some(Arc::clone(&built));
    built
}

/// Cached sorted list of all `docid`s for `MatchAll` queries.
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

/// Lookup or load the full dense-vector table for brute-force KNN.
pub fn get_or_load_vectors<F>(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    dim: u64,
    loader: F,
) -> Result<VectorList, String>
where
    F: FnOnce() -> Result<Vec<(Vec<u8>, Vec<f64>)>, String>,
{
    let idx = get_index_cache(store, prefix, index);
    if let Some((cached_dim, vecs)) = idx.vectors.read().as_ref() {
        if *cached_dim == dim {
            return Ok(Arc::clone(vecs));
        }
    }
    let loaded = Arc::new(loader()?);
    *idx.vectors.write() = Some((dim, Arc::clone(&loaded)));
    Ok(loaded)
}

/// Incrementally patch an already-warm index cache after a single-document PUT or
/// DELETE (`15-3`): updates `docs`, `sources`, `all_docids`, and warm `postings`/
/// `termstats` in-place (avoiding disk posting reloads on mixed read/write
/// workloads) while maintaining 100% write-after-read strong consistency.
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
                } else {
                    idx.termstats.remove(&k);
                }
            } else {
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
        }
    }

    let touched_vec = old_doc.is_some_and(|o| !o.vector.is_empty())
        || new_doc.is_some_and(|n| !n.vector.is_empty());
    if touched_vec {
        *idx.vectors.write() = None;
    }
}
