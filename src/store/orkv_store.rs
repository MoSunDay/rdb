//! ORkv-backed store implementation (default engine in Stage 2 `06-1`).
//!
//! Supports full Read-Write mode via `orkv_rdb_compat::Store` (Group-Commit WAL,
//! `<slot>/` + `OrderedNative` Prefix Bloom, AHI, and Multi-Model `OrkvDb`) as
//! well as zero-lock Read-Only / Secondary Catch-Up mode via `orkv_lsm::open_lsm_readonly`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use orkv::{rdb_compat_config, OrkvDb, CF_KV};
use orkv_lsm::{
    lsm_approx_key_count_cf, lsm_get_vec, lsm_mget_at, lsm_published_seq, open_lsm_readonly,
    LsmEngine,
};
use orkv_rdb_compat as compat;

use super::batch::{into_orkv_batch, WriteBatch};

#[path = "orkv_scan.rs"]
mod scan;

pub use scan::{
    first_key_from, for_each_down_from, for_each_from, for_each_prefix, for_each_range,
    iter_prefix, prefix_iter_collect, prefix_keys_collect,
};

pub(super) enum OrkvInner {
    ReadWrite(Box<compat::Store>),
    ReadOnly(RwLock<Arc<LsmEngine>>),
}

/// ORkv-backed store handle (plain data carrier; logic lives in free functions).
pub struct OrkvStore {
    pub(super) inner: OrkvInner,
    path: PathBuf,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OrkvStore>();
};

pub fn open(path: &str) -> Result<OrkvStore, String> {
    let store = compat::open(path)?;
    Ok(OrkvStore {
        inner: OrkvInner::ReadWrite(Box::new(store)),
        path: PathBuf::from(path),
    })
}

pub fn open_read_only(path: &str) -> Result<OrkvStore, String> {
    let lsm =
        open_lsm_readonly(Path::new(path), rdb_compat_config().lsm).map_err(|e| e.to_string())?;
    Ok(OrkvStore {
        inner: OrkvInner::ReadOnly(RwLock::new(Arc::new(lsm))),
        path: PathBuf::from(path),
    })
}

pub fn try_catch_up(store: &OrkvStore) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(_) => Ok(()),
        OrkvInner::ReadOnly(lock) => {
            let fresh = open_lsm_readonly(&store.path, rdb_compat_config().lsm)
                .map_err(|e| e.to_string())?;
            let mut guard = lock
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Arc::new(fresh);
            Ok(())
        }
    }
}

pub fn close(store: OrkvStore) {
    if let OrkvInner::ReadWrite(s) = store.inner {
        compat::close(*s);
    }
}

pub fn db_path(store: &OrkvStore) -> &Path {
    &store.path
}

pub fn inner_db(store: &OrkvStore) -> Option<&OrkvDb> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => Some(compat::inner_db(s)),
        OrkvInner::ReadOnly(_) => None,
    }
}

pub fn latest_sequence_number(store: &OrkvStore) -> u64 {
    match &store.inner {
        OrkvInner::ReadWrite(s) => lsm_published_seq(&compat::inner_db(s).lsm),
        OrkvInner::ReadOnly(lock) => lsm_published_seq(&ro_lsm(lock)),
    }
}

pub(super) fn ro_lsm(lock: &RwLock<Arc<LsmEngine>>) -> Arc<LsmEngine> {
    Arc::clone(
        &lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

fn ro_err() -> String {
    "store is opened read-only".to_string()
}

pub fn get(store: &OrkvStore, prefix: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::get(s, prefix, key),
        OrkvInner::ReadOnly(lock) => {
            let mut full = Vec::with_capacity(prefix.len() + key.len());
            full.extend_from_slice(prefix);
            full.extend_from_slice(key);
            lsm_get_vec(&ro_lsm(lock), CF_KV, &full).map_err(|e| e.to_string())
        }
    }
}

pub fn get_physical(store: &OrkvStore, physical: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::get_physical(s, physical),
        OrkvInner::ReadOnly(lock) => {
            lsm_get_vec(&ro_lsm(lock), CF_KV, physical).map_err(|e| e.to_string())
        }
    }
}

pub fn set(store: &OrkvStore, prefix: &[u8], key: &[u8], val: &[u8]) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::set(s, prefix, key, val),
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

pub fn del(store: &OrkvStore, prefix: &[u8], key: &[u8]) -> Result<bool, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::del(s, prefix, key),
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

pub fn mget(store: &OrkvStore, prefix: &[u8], keys: &[Vec<u8>]) -> Vec<Vec<u8>> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::mget(s, prefix, keys),
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            let full: Vec<Vec<u8>> = keys
                .iter()
                .map(|k| {
                    let mut v = Vec::with_capacity(prefix.len() + k.len());
                    v.extend_from_slice(prefix);
                    v.extend_from_slice(k);
                    v
                })
                .collect();
            let refs: Vec<&[u8]> = full.iter().map(Vec::as_slice).collect();
            match lsm_mget_at(&lsm, CF_KV, &refs, u64::MAX) {
                Ok(items) => items
                    .into_iter()
                    .map(|opt| opt.map(|b| b.to_vec()).unwrap_or_default())
                    .collect(),
                Err(_) => vec![Vec::new(); keys.len()],
            }
        }
    }
}

pub fn multi_get_physical(
    store: &OrkvStore,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Vec<u8>>>, String> {
    let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            let db = compat::inner_db(s);
            orkv::orkv_mget(db, CF_KV, &refs)
                .map(|v| v.into_iter().map(|opt| opt.map(|b| b.to_vec())).collect())
                .map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            lsm_mget_at(&lsm, CF_KV, &refs, u64::MAX)
                .map(|v| v.into_iter().map(|opt| opt.map(|b| b.to_vec())).collect())
                .map_err(|e| e.to_string())
        }
    }
}

pub fn mset(store: &OrkvStore, prefix: &[u8], pairs: &[Vec<u8>]) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::mset(s, prefix, pairs),
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

pub fn size(store: &OrkvStore) -> u64 {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::size(s),
        OrkvInner::ReadOnly(lock) => lsm_approx_key_count_cf(&ro_lsm(lock), CF_KV),
    }
}

pub fn delete_range(store: &OrkvStore, lower: &[u8], upper: &[u8]) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::delete_range(s, lower, upper),
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

pub fn batch_write(store: &OrkvStore, batch: WriteBatch) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::batch_write(s, into_orkv_batch(batch)),
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}
