//! Batch read/write, range delete, and Aether ELR helpers for `OrkvStore` (`32-4`).

use std::sync::atomic::Ordering;

use bytes::Bytes;
use orkv::CF_KV;
use orkv_lsm::{
    batch_delete_range, batch_put, lsm_approx_key_count_cf, lsm_mget_at,
    lsm_published_seq, new_write_batch,
};
use orkv_rdb_compat as compat;

use super::super::batch::{into_lsm_batch, WriteBatch};
use super::super::rocksdb::SyncMode;
use super::{
    compose_key, dispatch_lsm_batch, ro_err, ro_lsm, OrkvInner, OrkvStore,
};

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
