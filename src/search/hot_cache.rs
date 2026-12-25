//! Strongly-consistent, bounded read-only hot cache for Search / ES indexes (`13-4`).
//!
//! Caches per-`(store, prefix, index)` decoded `DocRecord`s, posting lists,
//! `TermStat`s, parsed JSON `_source` objects, and the full vector table for
//! brute-force KNN. Every write / delete / create / drop / build path invokes
//! `invalidate(...)` (and `ft_index::delete_family` invokes `invalidate_by_index`)
//! so reads are strictly read-your-own-writes consistent with zero stale data.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use serde_json::Value;

use crate::ds::{codec, expire};
use crate::store::{self, ops, Store};

use super::index_codec::{meta_key, DocRecord, PostEntry, TermStat};

const MAX_CACHED_INDEXES: usize = 64;
const MAX_DOCS_PER_INDEX: usize = 100_000;
const MAX_POSTINGS_PER_INDEX: usize = 50_000;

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

/// Cached read-only snapshot for a single `(store, prefix, index)` tuple.
pub struct IndexHotCache {
    expire_ms: u64,
    docs: DashMap<Vec<u8>, Option<Arc<DocRecord>>>,
    postings: DashMap<TermKey, PostingList>,
    termstats: DashMap<TermKey, TermStat>,
    sources: DashMap<Vec<u8>, Option<Arc<Value>>>,
    vectors: OnceLock<(u64, VectorList)>,
}

fn new_index_cache(expire_ms: u64) -> IndexHotCache {
    IndexHotCache {
        expire_ms,
        docs: DashMap::new(),
        postings: DashMap::new(),
        termstats: DashMap::new(),
        sources: DashMap::new(),
        vectors: OnceLock::new(),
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

fn get_or_create(store: &Store, prefix: &[u8], index: &[u8]) -> Arc<IndexHotCache> {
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
/// Must be called after any mutation to that index completes.
pub fn invalidate(store: &Store, prefix: &[u8], index: &[u8]) {
    let key = cache_key(store, prefix, index);
    global_cache().remove(&key);
}

/// Evict any cached snapshot matching `(prefix, index)` across all stores.
/// Used by `ft_index::delete_family` where only `(prefix, index)` is in scope
/// (covers RESP `DEL`, `FT.DROP`, ES `drop_index`, and lazy TTL purge).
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
    let idx = get_or_create(store, prefix, index);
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
) -> Result<Arc<Vec<PostEntry>>, String>
where
    F: FnOnce() -> Result<Vec<PostEntry>, String>,
{
    let idx = get_or_create(store, prefix, index);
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
    let idx = get_or_create(store, prefix, index);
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
    let idx = get_or_create(store, prefix, index);
    if let Some(hit) = idx.sources.get(docid) {
        return hit.value().clone();
    }
    let loaded = loader().map(Arc::new);
    if idx.sources.len() < MAX_DOCS_PER_INDEX {
        idx.sources.insert(docid.to_vec(), loaded.clone());
    }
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
    let idx = get_or_create(store, prefix, index);
    if let Some((cached_dim, vecs)) = idx.vectors.get() {
        if *cached_dim == dim {
            return Ok(Arc::clone(vecs));
        }
    }
    let loaded = Arc::new(loader()?);
    let _ = idx.vectors.set((dim, Arc::clone(&loaded)));
    Ok(loaded)
}
