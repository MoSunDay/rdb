//! Extra storage operations for typed data structures, range deletes, batched
//! sync writes, and bounded ordered scans dispatched statically to ORkv (default)
//! or optional LegacyRocks.

use std::sync::Arc;

use super::batch::WriteBatch;
use super::rocksdb::Store;

/// Owned `(key, value)` pair list, as returned by collect helpers.
pub type KvPairs = Vec<(Vec<u8>, Vec<u8>)>;

/// Get by full physical key (callers that already composed prefix + body).
pub fn get_physical(store: &Store, physical: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::get_physical(s, physical),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::get_physical(s, physical),
    }
}

/// Get by full physical key at `published_seq` (sees Stage-A ELR writes for SQL FCW/row-intent).
pub fn get_physical_published(store: &Store, physical: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::get_physical_published(s, physical),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::get_physical(s, physical),
    }
}

/// Range delete `[lower, upper)`. Empty `upper` means to the end of the keyspace.
pub fn delete_range(store: &Store, lower: &[u8], upper: &[u8]) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::delete_range(s, lower, upper),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::delete_range(s, lower, upper),
    }
}

/// Commit an atomic write batch with synchronous durability.
pub fn batch_write(store: &Store, batch: WriteBatch) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::batch_write(s, batch),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::batch_write(s, batch),
    }
}

/// Async twin of [`batch_write`]: runs off-worker on tokio's blocking pool.
pub async fn batch_write_async(store: Arc<Store>, batch: WriteBatch) -> Result<(), String> {
    tokio::task::spawn_blocking(move || batch_write(&store, batch))
        .await
        .map_err(|e| e.to_string())?
}

/// SQL commit twin honoring `PRAGMA synchronous` (`0=OFF, 1=NORMAL, 2+=FULL`)
/// with Group-Commit batch coalescing (`10-3` T10).
/// Direct standalone LSM batch write for SQL commits already fenced by SQL latches (`17-5`).
pub fn batch_write_sql_direct(store: &Store, batch: WriteBatch) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::batch_write_direct_lsm(s, batch),
        #[allow(unreachable_patterns)]
        _ => batch_write(store, batch),
    }
}

pub async fn batch_write_sql_async(
    store: Arc<Store>,
    batch: WriteBatch,
    sync_level: i64,
) -> Result<usize, String> {
    super::group_commit::commit_sql_batch(store, batch, sync_level).await
}

/// Fire-and-forget twin of [`batch_write`] for lazy-expiry purges.
pub fn spawn_batch_write(store: Arc<Store>, batch: WriteBatch) {
    tokio::task::spawn_blocking(move || {
        if let Err(e) = batch_write(&store, batch) {
            eprintln!("rdb: detached batch write failed: {e}");
        }
    });
}

/// Detached batch write guarded by a revalidation read on `root`.
pub fn spawn_revalidated_write<F>(store: Arc<Store>, root: Vec<u8>, probe: F, batch: WriteBatch)
where
    F: FnOnce(Option<&[u8]>) -> bool + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let current = match get_physical(&store, &root) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("rdb: revalidation read failed: {e}");
                return;
            }
        };
        if !probe(current.as_deref()) {
            return;
        }
        if let Err(e) = batch_write(&store, batch) {
            eprintln!("rdb: detached batch write failed: {e}");
        }
    });
}

/// Async twin of [`delete_range`].
pub async fn delete_range_async(
    store: Arc<Store>,
    lower: Vec<u8>,
    upper: Vec<u8>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || delete_range(&store, &lower, &upper))
        .await
        .map_err(|e| e.to_string())?
}

/// Keys per batch in [`delete_range_paged`].
const DELETE_PAGE: usize = 1000;

/// Paged deletion of `[lower, upper)` (empty `upper` = to end of keyspace).
pub fn delete_range_paged(store: &Store, lower: &[u8], upper: &[u8]) -> Result<usize, String> {
    delete_range_paged_inner(store, lower, upper, DELETE_PAGE)
}

/// Async twin of [`delete_range_paged`].
pub async fn delete_range_paged_async(
    store: Arc<Store>,
    lower: Vec<u8>,
    upper: Vec<u8>,
) -> Result<usize, String> {
    let mut cursor = lower;
    let mut total = 0usize;
    loop {
        let (deleted, next) = {
            let from = cursor.clone();
            let to = upper.clone();
            let shared = Arc::clone(&store);
            tokio::task::spawn_blocking(move || delete_page_once(&shared, &from, &to, DELETE_PAGE))
                .await
                .map_err(|e| e.to_string())??
        };
        tokio::task::yield_now().await;
        if deleted == 0 {
            return Ok(total);
        }
        total += deleted;
        cursor = next;
    }
}

pub(crate) fn delete_range_paged_inner(
    store: &Store,
    lower: &[u8],
    upper: &[u8],
    page: usize,
) -> Result<usize, String> {
    let mut cursor = lower.to_vec();
    let mut total = 0usize;
    loop {
        let (deleted, next) = delete_page_once(store, &cursor, upper, page)?;
        if deleted == 0 {
            return Ok(total);
        }
        total += deleted;
        cursor = next;
    }
}

fn delete_page_once(
    store: &Store,
    cursor: &[u8],
    upper: &[u8],
    page: usize,
) -> Result<(usize, Vec<u8>), String> {
    let page = page.max(1);
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(page);
    let mut next = cursor.to_vec();
    for_each_from(store, cursor, false, &mut |k, _| {
        if !upper.is_empty() && k >= upper {
            return false;
        }
        if keys.len() == page {
            next = k.to_vec();
            return false;
        }
        keys.push(k.to_vec());
        true
    })?;
    if keys.is_empty() {
        return Ok((0, next));
    }
    let mut batch = WriteBatch::default();
    for k in &keys {
        batch.delete(k);
    }
    batch_write(store, batch)?;
    Ok((keys.len(), next))
}

/// Walk the union of disjoint, pre-sorted key `prefixes`.
pub fn for_each_prefix(
    store: &Store,
    prefixes: &[Vec<u8>],
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::for_each_prefix(s, prefixes, f),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::for_each_prefix(s, prefixes, f),
    }
}

/// Bounded ascending scan over `[lower, upper)` (empty `upper` = unbounded).
pub fn for_each_range(
    store: &Store,
    lower: &[u8],
    upper: &[u8],
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::for_each_range(s, lower, upper, f),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::for_each_range(s, lower, upper, f),
    }
}

/// Ascending scan from `from`; `excl_from` skips an exact match `k == from`.
pub fn for_each_from(
    store: &Store,
    from: &[u8],
    excl_from: bool,
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::for_each_from(s, from, excl_from, f),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::for_each_from(s, from, excl_from, f),
    }
}

/// Descending scan DOWN from `from` (`<= from` or `< from` when `excl_from`).
pub fn for_each_down_from(
    store: &Store,
    from: &[u8],
    excl_from: bool,
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::for_each_down_from(s, from, excl_from, f),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::for_each_down_from(s, from, excl_from, f),
    }
}

/// Collect up to `limit` `(physical key, value)` pairs with `prefix` (`0` = unbounded).
pub fn prefix_iter_collect(store: &Store, prefix: &[u8], limit: usize) -> Result<KvPairs, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::prefix_iter_collect(s, prefix, limit),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::prefix_iter_collect(s, prefix, limit),
    }
}

/// Collect up to `limit` physical keys with `prefix` (`0` = unbounded).
pub fn prefix_keys_collect(store: &Store, prefix: &[u8], limit: usize) -> Vec<Vec<u8>> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::prefix_keys_collect(s, prefix, limit),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::prefix_keys_collect(s, prefix, limit),
    }
}

/// First physical key >= `from`, if any.
pub fn first_key_from(store: &Store, from: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::first_key_from(s, from),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::first_key_from(s, from),
    }
}

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;

/// Single forward-scan request inside a shared-snapshot [`for_each_batch`] call (`21-4`).
pub struct BatchScanReq<'a> {
    pub lower: &'a [u8],
    pub upper: Option<&'a [u8]>,
    pub prefix_hint: Option<&'a [u8]>,
    pub excl_lower: bool,
    pub keys_only: bool,
    pub limit: usize,
}

/// Execute multiple forward scans under ONE pinned storage snapshot, amortizing
/// snapshot acquisition across pipelined `ZRANGE` / `LRANGE` / `XRANGE` bursts.
pub type BatchScanCb<'a> = &'a mut dyn FnMut(usize, &[u8], &[u8]) -> bool;

pub fn for_each_batch(
    store: &Store,
    reqs: &[BatchScanReq<'_>],
    f: BatchScanCb<'_>,
) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::for_each_batch(s, reqs, f),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => {
            for (idx, req) in reqs.iter().enumerate() {
                let mut seen = 0usize;
                super::rocks_legacy::for_each_from(s, req.lower, req.excl_lower, &mut |k, v| {
                    if let Some(u) = req.upper {
                        if k >= u {
                            return false;
                        }
                    }
                    if req.limit > 0 && seen >= req.limit {
                        return false;
                    }
                    seen += 1;
                    f(idx, k, v)
                })?;
            }
            Ok(())
        }
    }
}
