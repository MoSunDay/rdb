//! Strong-consistent, `write_epoch`-validated PGWire row-frame cache (`21-2`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::BytesMut;
use dashmap::DashMap;

use super::fast_wire::append_pg_raw_row;
use crate::sql::exec::select_htap;
use crate::sql::storage::latest::{decode_shadow, LATEST_ROW_TAG};
use crate::sql::storage::schema::TableSchema;
use crate::store::{self, ops, Store};

const MAX_DENSE_SPAN: usize = 65_536;
const MAX_CACHED_TABLES: usize = 32;
const WARMUP_HITS_THRESHOLD: u64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    store_ptr: usize,
    path_hash: u64,
    table_id: u32,
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn cache_key(store: &Store, table_id: u32) -> CacheKey {
    let path = store::db_path(store).to_string_lossy();
    CacheKey {
        store_ptr: (store as *const Store) as usize,
        path_hash: fnv64(path.as_bytes()),
        table_id,
    }
}

/// Pre-encoded PGv3 `DataRow ('D')` frames for dense integer-PK tables,
/// validated on every read via `epoch_handle.load(Acquire)` + `schema_ptr`.
pub struct PgDenseWireRows {
    store_ptr: usize,
    table_id: u32,
    schema_ptr: usize,
    write_epoch: u64,
    epoch_handle: Arc<AtomicU64>,
    min_pk: i64,
    offsets: Vec<u32>,
    blob: Vec<u8>,
}

fn dense_cache() -> &'static DashMap<CacheKey, Arc<PgDenseWireRows>> {
    static CACHE: OnceLock<DashMap<CacheKey, Arc<PgDenseWireRows>>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

fn warmup_counts() -> &'static DashMap<CacheKey, u64> {
    static WARM: OnceLock<DashMap<CacheKey, u64>> = OnceLock::new();
    WARM.get_or_init(DashMap::new)
}

pub fn evict_table(store: &Store, table_id: u32) {
    let key = cache_key(store, table_id);
    dense_cache().remove(&key);
    warmup_counts().remove(&key);
}

pub fn evict_store(store: &Store) {
    let ptr = (store as *const Store) as usize;
    let ph = fnv64(store::db_path(store).to_string_lossy().as_bytes());
    dense_cache().retain(|k, _| !(k.store_ptr == ptr && k.path_hash == ph));
    warmup_counts().retain(|k, _| !(k.store_ptr == ptr && k.path_hash == ph));
}

fn build_pg_dense(
    store: &Store,
    schema: &Arc<TableSchema>,
    read_ts: u64,
    key: CacheKey,
) -> Option<Arc<PgDenseWireRows>> {
    let ep_handle = select_htap::table_epoch_handle(store, schema.id);
    let ep0 = ep_handle.load(Ordering::Acquire);
    let mut prefix = Vec::with_capacity(5);
    prefix.push(LATEST_ROW_TAG);
    prefix.extend_from_slice(&schema.id.to_be_bytes());

    let mut pairs: Vec<(i64, Vec<u8>)> = Vec::new();
    let mut scratch = BytesMut::with_capacity(128);
    let mut abort = false;
    let prefixes = [prefix];
    if ops::for_each_prefix(store, &prefixes, &mut |k, v| {
        if k.len() != 14 || k[5] != 0x02 {
            abort = true;
            return false;
        }
        let Some((ts, raw)) = decode_shadow(v) else {
            abort = true;
            return false;
        };
        if ts > read_ts || crate::sql::storage::row::is_prepared(raw) {
            abort = true;
            return false;
        }
        scratch.clear();
        match append_pg_raw_row(schema, raw, &mut scratch) {
            Ok(true) => {
                let Ok(arr) = <[u8; 8]>::try_from(&k[6..14]) else {
                    abort = true;
                    return false;
                };
                let pk = (u64::from_be_bytes(arr) ^ (1u64 << 63)) as i64;
                pairs.push((pk, scratch.to_vec()));
            }
            Ok(false) => {}
            Err(()) => {
                abort = true;
                return false;
            }
        }
        if pairs.len() > MAX_DENSE_SPAN {
            abort = true;
            return false;
        }
        true
    })
    .is_err()
        || abort
        || pairs.is_empty()
    {
        return None;
    }
    let min_pk = pairs[0].0;
    let max_pk = pairs.last()?.0;
    let span = usize::try_from(max_pk.checked_sub(min_pk)?)
        .ok()?
        .checked_add(1)?;
    if span > MAX_DENSE_SPAN {
        return None;
    }
    let mut blob = Vec::with_capacity(pairs.len() * 48);
    let mut offsets = vec![0u32; span + 1];
    let mut pi = 0usize;
    for (slot, off) in offsets.iter_mut().enumerate().take(span) {
        *off = blob.len() as u32;
        let target = min_pk + slot as i64;
        if pi < pairs.len() && pairs[pi].0 == target {
            blob.extend_from_slice(&pairs[pi].1);
            pi += 1;
        }
    }
    offsets[span] = blob.len() as u32;
    if ep_handle.load(Ordering::Acquire) != ep0 {
        return None;
    }
    let arc = Arc::new(PgDenseWireRows {
        store_ptr: key.store_ptr,
        table_id: schema.id,
        schema_ptr: Arc::as_ptr(schema) as usize,
        write_epoch: ep0,
        epoch_handle: ep_handle,
        min_pk,
        offsets,
        blob,
    });
    if dense_cache().len() >= MAX_CACHED_TABLES {
        if let Some(fk) = dense_cache().iter().next().map(|e| *e.key()) {
            dense_cache().remove(&fk);
        }
    }
    dense_cache().insert(key, Arc::clone(&arc));
    Some(arc)
}

pub fn try_append_pg_dense(
    store: &Store,
    schema: &Arc<TableSchema>,
    read_ts: u64,
    lo: i64,
    hi: i64,
    out: &mut BytesMut,
    local: &mut Option<Arc<PgDenseWireRows>>,
) -> Option<u64> {
    let store_ptr = (store as *const Store) as usize;
    let sp = Arc::as_ptr(schema) as usize;
    let cached = local.as_ref().and_then(|d| {
        (d.store_ptr == store_ptr
            && d.table_id == schema.id
            && d.schema_ptr == sp
            && d.epoch_handle.load(Ordering::Acquire) == d.write_epoch)
            .then(|| Arc::clone(d))
    });
    if cached.is_none() {
        *local = None;
    }
    let dense = match cached {
        Some(d) => d,
        None => {
            let key = cache_key(store, schema.id);
            if let Some(hit) = dense_cache().get(&key) {
                let d = hit.value();
                if d.schema_ptr == sp && d.epoch_handle.load(Ordering::Acquire) == d.write_epoch {
                    let a = Arc::clone(d);
                    *local = Some(Arc::clone(&a));
                    a
                } else {
                    drop(hit);
                    dense_cache().remove(&key);
                    let built = build_pg_dense(store, schema, read_ts, key)?;
                    *local = Some(Arc::clone(&built));
                    built
                }
            } else {
                let mut e = warmup_counts().entry(key).or_insert(0);
                *e += 1;
                if *e < WARMUP_HITS_THRESHOLD {
                    return None;
                }
                drop(e);
                let built = build_pg_dense(store, schema, read_ts, key)?;
                *local = Some(Arc::clone(&built));
                built
            }
        }
    };
    let span = dense.offsets.len().saturating_sub(1);
    if lo < dense.min_pk {
        return None;
    }
    let s_lo = usize::try_from(lo - dense.min_pk).ok()?;
    let s_hi = usize::try_from(hi - dense.min_pk).ok()?;
    if s_lo > s_hi || s_hi >= span {
        return None;
    }
    let mut rows = 0u64;
    for slot in s_lo..=s_hi {
        let a = dense.offsets[slot] as usize;
        let b = dense.offsets[slot + 1] as usize;
        if b > a {
            out.extend_from_slice(&dense.blob[a..b]);
            rows += 1;
        }
    }
    Some(rows)
}
