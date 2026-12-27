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
use crate::search::ann::hnsw::{self, HnswIndex, HnswMetric, HnswParams};
use crate::search::ann::{hnsw_par_build, hnsw_persist};
use crate::search::ann::hnsw_sq8::HnswSq8Index;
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
    hnsw: RwLock<Option<(u64, u8, Arc<HnswIndex>)>>,
    hnsw_sq8: RwLock<Option<(u64, u8, Arc<HnswSq8Index>)>>,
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
        hnsw: RwLock::new(None),
        hnsw_sq8: RwLock::new(None),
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
    *idx.hnsw.write() = None;
    *idx.hnsw_sq8.write() = None;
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
    *idx.hnsw.write() = None;
    *idx.hnsw_sq8.write() = None;
    Ok(built)
}

/// Lookup, cold-load (`RDBHNSW2`/`RDBHNSW1`), or parallel-build a compact SQ8 HNSW graph (`21-3`).
pub fn get_or_build_hnsw_sq8(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    mat: &VectorMatrix,
    metric: HnswMetric,
) -> Arc<HnswSq8Index> {
    let idx = get_index_cache(store, prefix, index);
    let dim = mat.dim as u64;
    let mcode = metric as u8;
    if let Some((cdim, cm, cached)) = idx.hnsw_sq8.read().as_ref() {
        if *cdim == dim && *cm == mcode && cached.levels.len() == mat.len() {
            return Arc::clone(cached);
        }
    }
    let fp = hnsw_persist::corpus_fingerprint(&mat.docids, mat.dim, &mat.data_f32);
    let skey = hnsw_persist::hnsw_snapshot_key(prefix, index, field);
    let ert = crate::state::lookup_extent_runtime(store);
    let (ext_ns, ext_name) = (
        format!("hnsw:{}", String::from_utf8_lossy(index)),
        String::from_utf8_lossy(field).into_owned(),
    );
    let loaded_ext = ert.as_ref().and_then(|rt| {
        crate::extent::runtime::run_extent_sync(
            rt,
            crate::extent::snapshot_store::load_snapshot(&rt.snapshot_store, &ext_ns, &ext_name, Some(fp)),
        )
        .ok()
        .flatten()
        .and_then(|(_, raw)| hnsw_persist::decode_hnsw_sq8(&raw, Some(fp)).ok())
        .filter(|g| g.metric == metric && g.levels.len() == mat.len())
    });
    let built = if let Some(loaded) = loaded_ext {
        Arc::new(loaded)
    } else {
        match hnsw_persist::load_hnsw_sq8_from_store(store, &skey, fp) {
            Ok(Some(loaded)) if loaded.metric == metric && loaded.levels.len() == mat.len() => {
                Arc::new(loaded)
            }
            _ => {
                let fresh = hnsw_par_build::hnsw_sq8_from_matrix_parallel(mat, metric, HnswParams::default());
                let saved_ext = ert.as_ref().is_some_and(|rt| {
                    let blob = hnsw_persist::encode_hnsw_sq8(&fresh, fp);
                    crate::extent::runtime::run_extent_sync(
                        rt,
                        crate::extent::snapshot_store::write_snapshot(
                            &rt.snapshot_store, &ext_ns, &ext_name, "hnsw_sq8", 1, fp, &blob,
                        ),
                    )
                    .is_ok()
                });
                if !saved_ext {
                    let _ = hnsw_persist::save_hnsw_sq8_to_store(store, &skey, &fresh, fp);
                }
                Arc::new(fresh)
            }
        }
    };
    *idx.hnsw_sq8.write() = Some((dim, mcode, Arc::clone(&built)));
    built
}

/// Lookup, cold-load from ORkv snapshot, or build an in-memory HNSW graph for `mat` (`19-2`).
pub fn get_or_build_hnsw(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    mat: &VectorMatrix,
    metric: HnswMetric,
) -> Arc<HnswIndex> {
    let idx = get_index_cache(store, prefix, index);
    let dim = mat.dim as u64;
    let mcode = metric as u8;
    if let Some((cdim, cm, cached)) = idx.hnsw.read().as_ref() {
        if *cdim == dim && *cm == mcode && hnsw::hnsw_len(cached) == mat.len() {
            return Arc::clone(cached);
        }
    }
    let fp = hnsw_persist::corpus_fingerprint(&mat.docids, mat.dim, &mat.data_f32);
    let skey = hnsw_persist::hnsw_snapshot_key(prefix, index, field);
    let built = match hnsw_persist::load_hnsw_from_store(store, &skey, fp) {
        Ok(Some(loaded)) if loaded.metric == metric && hnsw::hnsw_len(&loaded) == mat.len() => {
            Arc::new(loaded)
        }
        _ => {
            let fresh = hnsw::hnsw_from_matrix(mat, metric, HnswParams::default());
            let _ = hnsw_persist::save_hnsw_to_store(store, &skey, &fresh, fp);
            Arc::new(fresh)
        }
    };
    *idx.hnsw.write() = Some((dim, mcode, Arc::clone(&built)));
    built
}

#[path = "hot_cache_patch.rs"]
mod hot_cache_patch;
pub use self::hot_cache_patch::{patch_doc, patch_docs_batch};
