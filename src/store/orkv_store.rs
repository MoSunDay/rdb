//! ORkv-backed store implementation (default engine in Stage 2 `06-1` / `06-2`).
//!
//! Supports full Read-Write mode via `orkv_rdb_compat::Store` (Group-Commit WAL,
//! `<slot>/` + `OrderedNative` Prefix Bloom, AHI, and Multi-Model `OrkvDb`),
//! zero-lock Read-Only / Secondary Catch-Up mode via `orkv_lsm::open_lsm_readonly`,
//! and optional Single-WAL `orkv-cluster` write dispatch (zero lock overhead when
//! detached in Standalone `LocalBypass` mode).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use bytes::Bytes;
use orkv::{rdb_compat_config, OrkvDb, CF_KV};
use orkv_lsm::{
    batch_delete, batch_delete_range, batch_put, lsm_approx_key_count_cf, lsm_get_vec, lsm_mget_at,
    lsm_published_seq, new_write_batch, open_lsm_readonly, LsmEngine, LsmWriteBatch,
};
use orkv_rdb_compat as compat;

use super::batch::{into_lsm_batch, WriteBatch};
use super::group_commit::GroupCommitCoalescer;
use crate::resp::write_group_commit::RespGroupCommitter;
use super::rocksdb::SyncMode;

#[path = "orkv_scan.rs"]
mod scan;

pub use scan::{
    first_key_from, for_each_down_from, for_each_batch, for_each_from, for_each_prefix, for_each_range,
    iter_prefix, prefix_iter_collect, prefix_keys_collect,
};

/// Single-WAL write dispatcher injected by `OrkvNativeCluster` (`06-2`).
pub type WriteDispatchFn =
    Arc<dyn Fn(LsmWriteBatch, Option<&[u8]>) -> Result<u64, String> + Send + Sync>;

/// Serialize ORkv `LsmEngine` teardowns process-wide so concurrent drops never
/// race inside `orkv_lsm::sv_tls::purge_sv_registry`.
static ORKV_DROP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) struct SerializedDrop<T> {
    inner: std::mem::ManuallyDrop<T>,
    dropped: bool,
}

impl<T> SerializedDrop<T> {
    fn new(v: T) -> Self {
        Self { inner: std::mem::ManuallyDrop::new(v), dropped: false }
    }
    fn take(&mut self) -> Option<T> {
        if self.dropped {
            None
        } else {
            self.dropped = true;
            // SAFETY: `dropped` flips to true here and is checked in `Drop`; `take` is only called during consuming `close`.
            Some(unsafe { std::mem::ManuallyDrop::take(&mut self.inner) })
        }
    }
}

impl<T> std::ops::Deref for SerializedDrop<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> Drop for SerializedDrop<T> {
    fn drop(&mut self) {
        if !self.dropped {
            self.dropped = true;
            let _guard = ORKV_DROP_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: `dropped` guarantees `inner` is dropped at most once.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.inner) };
        }
    }
}

pub(super) enum OrkvInner {
    ReadWrite(SerializedDrop<Box<compat::Store>>),
    ReadOnly(SerializedDrop<RwLock<Arc<LsmEngine>>>),
}

/// ORkv-backed store handle (plain data carrier; logic lives in free functions).
pub struct OrkvStore {
    pub(super) inner: OrkvInner,
    path: PathBuf,
    open_sync: SyncMode,
    coalescer: Arc<GroupCommitCoalescer>,
    resp_gc: Arc<RespGroupCommitter>,
    typed_filter: Arc<crate::resp::typed_key_filter::TypedKeyFilter>,
    has_dispatch: AtomicBool,
    write_dispatch: RwLock<Option<WriteDispatchFn>>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OrkvStore>();
};

pub fn open(path: &str) -> Result<OrkvStore, String> {
    open_with_sync(path, SyncMode::Full)
}

pub fn open_with_sync(path: &str, sync: SyncMode) -> Result<OrkvStore, String> {
    let policy = match sync {
        SyncMode::Full => orkv_core::SyncPolicy::GroupCommitSync,
        SyncMode::Normal => orkv_core::SyncPolicy::PeriodicMs(100),
        SyncMode::Off => orkv_core::SyncPolicy::NoSync,
    };
    let mut cfg = orkv::orkv_config_with_sync(rdb_compat_config(), policy);
    if sync == SyncMode::Off {
        cfg.lsm.memtable_size_bytes = cfg.lsm.memtable_size_bytes.max(128 * 1024 * 1024);
        cfg.lsm.ahi_max_entries = 0;
    } else {
        cfg.lsm.memtable_size_bytes = cfg.lsm.memtable_size_bytes.max(64 * 1024 * 1024);
    }
    let store = compat::open_with_config(path, cfg)?;
    Ok(OrkvStore {
        inner: OrkvInner::ReadWrite(SerializedDrop::new(Box::new(store))),
        path: PathBuf::from(path),
        open_sync: sync,
        coalescer: Arc::new(GroupCommitCoalescer::default()),
        resp_gc: Arc::new(RespGroupCommitter::default()),
        typed_filter: Arc::new(crate::resp::typed_key_filter::new_filter()),
        has_dispatch: AtomicBool::new(false),
        write_dispatch: RwLock::new(None),
    })
}

#[inline]
pub(crate) fn typed_key_filter(
    store: &OrkvStore,
) -> &crate::resp::typed_key_filter::TypedKeyFilter {
    &store.typed_filter
}

#[inline]
pub fn open_sync_mode(store: &OrkvStore) -> SyncMode {
    store.open_sync
}

#[inline]
pub(super) fn group_commit_coalescer(store: &OrkvStore) -> Arc<GroupCommitCoalescer> {
    Arc::clone(&store.coalescer)
}

/// Shared cross-connection RESP write group-commit coordinator (`15-2`).
pub fn resp_group_committer(store: &OrkvStore) -> Arc<RespGroupCommitter> {
    Arc::clone(&store.resp_gc)
}

pub fn open_read_only(path: &str) -> Result<OrkvStore, String> {
    let lsm =
        open_lsm_readonly(Path::new(path), rdb_compat_config().lsm).map_err(|e| e.to_string())?;
    Ok(OrkvStore {
        inner: OrkvInner::ReadOnly(SerializedDrop::new(RwLock::new(Arc::new(lsm)))),
        path: PathBuf::from(path),
        open_sync: SyncMode::Full,
        coalescer: Arc::new(GroupCommitCoalescer::default()),
        resp_gc: Arc::new(RespGroupCommitter::default()),
        typed_filter: Arc::new(crate::resp::typed_key_filter::new_filter()),
        has_dispatch: AtomicBool::new(false),
        write_dispatch: RwLock::new(None),
    })
}

pub fn attach_write_dispatcher(store: &OrkvStore, hook: WriteDispatchFn) {
    *store
        .write_dispatch
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    store.has_dispatch.store(true, Ordering::Release);
}

pub fn detach_write_dispatcher(store: &OrkvStore) {
    store.has_dispatch.store(false, Ordering::Release);
    *store
        .write_dispatch
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

#[inline]
pub fn has_write_dispatcher(store: &OrkvStore) -> bool {
    store.has_dispatch.load(Ordering::Acquire)
}

/// Dispatch a multi-CF `LsmWriteBatch` via the attached cluster replicator if active.
pub fn dispatch_lsm_batch(
    store: &OrkvStore,
    batch: LsmWriteBatch,
    routing_key: Option<&[u8]>,
) -> Option<Result<u64, String>> {
    if !store.has_dispatch.load(Ordering::Acquire) {
        return None;
    }
    let hook = store
        .write_dispatch
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()?;
    Some(hook(batch, routing_key))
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
            let old = std::mem::replace(&mut *guard, Arc::new(fresh));
            drop(guard);
            let _drop_guard = ORKV_DROP_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(old);
            Ok(())
        }
    }
}

pub fn close(mut store: OrkvStore) {
    if let OrkvInner::ReadWrite(ref mut s) = store.inner {
        if let Some(inner) = s.take() {
            let _drop_guard = ORKV_DROP_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            compat::close(*inner);
        }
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

fn compose_key(prefix: &[u8], key: &[u8]) -> Vec<u8> {
    let mut full = Vec::with_capacity(prefix.len() + key.len());
    full.extend_from_slice(prefix);
    full.extend_from_slice(key);
    full
}

pub fn get(store: &OrkvStore, prefix: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::get(s, prefix, key),
        OrkvInner::ReadOnly(lock) => {
            let full = compose_key(prefix, key);
            lsm_get_vec(&ro_lsm(lock), CF_KV, &full).map_err(|e| e.to_string())
        }
    }
}

pub fn get_physical_bytes(store: &OrkvStore, physical: &[u8]) -> Result<Option<Bytes>, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            orkv::orkv_get(compat::inner_db(s), CF_KV, physical).map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            orkv_lsm::read::lsm_get_at(&lsm, CF_KV, physical, u64::MAX).map_err(|e| e.to_string())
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

/// Point read at `lsm_published_seq` (includes Stage-A ELR writes for MVCC
/// conflict checks and write-only row-intent followers).
pub fn get_physical_published(
    store: &OrkvStore,
    physical: &[u8],
) -> Result<Option<Vec<u8>>, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            let lsm = &compat::inner_db(s).lsm;
            let seq = lsm_published_seq(lsm);
            orkv_lsm::read::lsm_get_at(lsm, CF_KV, physical, seq)
                .map(|opt| opt.map(|b| b.to_vec()))
                .map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(lock) => {
            lsm_get_vec(&ro_lsm(lock), CF_KV, physical).map_err(|e| e.to_string())
        }
    }
}

pub fn set(store: &OrkvStore, prefix: &[u8], key: &[u8], val: &[u8]) -> Result<(), String> {
    crate::resp::typed_key_filter::observe_prefixed_key(&store.typed_filter, prefix, key);
    if store.has_dispatch.load(Ordering::Acquire) {
        let full = compose_key(prefix, key);
        let mut wb = new_write_batch();
        batch_put(&mut wb, CF_KV, full.clone(), Bytes::copy_from_slice(val));
        if let Some(res) = dispatch_lsm_batch(store, wb, Some(&full)) {
            return res.map(|_| ());
        }
    }
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::set(s, prefix, key, val),
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

pub fn del(store: &OrkvStore, prefix: &[u8], key: &[u8]) -> Result<bool, String> {
    if store.has_dispatch.load(Ordering::Acquire) {
        let full = compose_key(prefix, key);
        let existed = get_physical(store, &full)?.is_some();
        let mut wb = new_write_batch();
        batch_delete(&mut wb, CF_KV, full.clone());
        if let Some(res) = dispatch_lsm_batch(store, wb, Some(&full)) {
            res?;
            return Ok(existed);
        }
    }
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
            let full: Vec<Vec<u8>> = keys.iter().map(|k| compose_key(prefix, k)).collect();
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

pub fn multi_get_physical_slices(
    store: &OrkvStore,
    refs: &[&[u8]],
) -> Result<Vec<Option<Bytes>>, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            let db = compat::inner_db(s);
            orkv::orkv_mget(db, CF_KV, refs).map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            lsm_mget_at(&lsm, CF_KV, refs, u64::MAX).map_err(|e| e.to_string())
        }
    }
}

pub fn multi_get_physical_bytes(
    store: &OrkvStore,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Bytes>>, String> {
    let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    multi_get_physical_slices(store, &refs)
}

/// Published-seq multi-get for latched Aether ELR RMW writers (`19-3`): sees Stage-A writes
/// before Stage-B `fdatasync` finishes so same-key concurrent writers linearize safely.
pub fn multi_get_physical_published_bytes(
    store: &OrkvStore,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Bytes>>, String> {
    let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            let db = compat::inner_db(s);
            let seq = lsm_published_seq(&db.lsm);
            lsm_mget_at(&db.lsm, CF_KV, &refs, seq).map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            lsm_mget_at(&lsm, CF_KV, &refs, u64::MAX).map_err(|e| e.to_string())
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
    for chunk in pairs.as_chunks::<2>().0 {
        crate::resp::typed_key_filter::observe_prefixed_key(&store.typed_filter, prefix, &chunk[0]);
    }
    if store.has_dispatch.load(Ordering::Acquire) {
        let mut wb = new_write_batch();
        let mut first_key: Option<Vec<u8>> = None;
        for chunk in pairs.as_chunks::<2>().0 {
            let full = compose_key(prefix, &chunk[0]);
            if first_key.is_none() {
                first_key = Some(full.clone());
            }
            batch_put(&mut wb, CF_KV, full, Bytes::copy_from_slice(&chunk[1]));
        }
        if let Some(res) = dispatch_lsm_batch(store, wb, first_key.as_deref()) {
            return res.map(|_| ());
        }
    }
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
    if store.has_dispatch.load(Ordering::Acquire) {
        let mut wb = new_write_batch();
        batch_delete_range(
            &mut wb,
            CF_KV,
            lower.to_vec(),
            (!upper.is_empty()).then(|| upper.to_vec()),
        );
        if let Some(res) = dispatch_lsm_batch(store, wb, Some(lower)) {
            return res.map(|_| ());
        }
    }
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::delete_range(s, lower, upper),
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

pub fn batch_write(store: &OrkvStore, batch: WriteBatch) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }
    crate::resp::typed_key_filter::observe_batch(&store.typed_filter, &batch);
    let route = batch.first_routing_key().map(|k| k.to_vec());
    let lsm_wb = into_lsm_batch(batch);
    if store.has_dispatch.load(Ordering::Acquire) {
        if let Some(res) = dispatch_lsm_batch(store, lsm_wb, route.as_deref()) {
            return res.map(|_| ());
        }
        return Err("write dispatcher detached during commit".to_string());
    }
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            orkv::orkv_write_batch(compat::inner_db(s), lsm_wb, route.as_deref())
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

/// Stage A of ORkv Aether 2-stage ELR commit (`15-1`): runs in ~3-5us inside
/// commit latches (WAL pwrite + MemTable apply, zero fsync) and returns a
/// [`orkv_lsm::write::StagedWrite`] handle for lock-free Stage B `fdatasync`.
/// Whether this store supports 2-stage ELR commit (standalone SyncMode::Full).
/// Direct standalone LSM batch write for SQL engines that already enforce
/// their own striped `CommitLatchTable` (bypasses redundant KV `db.tx` 2PC latches
/// while preserving atomic WAL + MemTable + `SyncMode` durability, `17-5`).
pub fn batch_write_direct_lsm(store: &OrkvStore, batch: WriteBatch) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }
    if batch.first_routing_key().is_some_and(|k| k.starts_with(b"kv/")) {
        crate::resp::typed_key_filter::observe_batch(&store.typed_filter, &batch);
    }
    if store.has_dispatch.load(Ordering::Acquire) {
        return batch_write(store, batch);
    }
    let lsm_wb = into_lsm_batch(batch);
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            let db = compat::inner_db(s);
            if matches!(db.mode, orkv::EngineMode::Standalone) {
                orkv_lsm::lsm_write_batch(&db.lsm, lsm_wb)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            } else {
                orkv::orkv_write_batch(db, lsm_wb, None)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
        }
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

pub fn supports_elr(store: &OrkvStore) -> bool {
    !store.has_dispatch.load(Ordering::Acquire) && store.open_sync == SyncMode::Full
}

pub fn stage_batch_elr(
    store: &OrkvStore,
    batch: WriteBatch,
) -> Result<Option<orkv_lsm::write::StagedWrite>, String> {
    if batch.is_empty() {
        return Ok(None);
    }
    if store.has_dispatch.load(Ordering::Acquire) || store.open_sync != SyncMode::Full {
        return Ok(None);
    }
    if batch.first_routing_key().is_some_and(|k| k.starts_with(b"kv/")) {
        crate::resp::typed_key_filter::observe_batch(&store.typed_filter, &batch);
    }
    let lsm_wb = into_lsm_batch(batch);
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            let db = compat::inner_db(s);
            orkv_lsm::write::lsm_stage_write_batch_tracked(&db.lsm, lsm_wb, None, |_, _, _, _| {})
                .map(Some)
                .map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}

/// Stage B of ORkv Aether 2-stage ELR commit (`15-1`): runs completely outside
/// latches and awaits strict `wal_durable_lsn >= staged.wal_lsn` (`fdatasync`, RPO=0).
pub fn wait_staged_durable(
    store: &OrkvStore,
    staged: orkv_lsm::write::StagedWrite,
) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => {
            let db = compat::inner_db(s);
            orkv_lsm::write::lsm_wait_staged_durable(&db.lsm, staged, 0)
                .map_err(|e| e.to_string())
        }
        OrkvInner::ReadOnly(_) => Err(ro_err()),
    }
}
