//! Native ORkv adapter for `StoragePort` (`KvPort`, `SqlStorePort`, `TxPort`,
//! `BackupPort`, `Scrub`, Prometheus `/metrics`, and `/healthz` / `/readyz`) (06-1).
//!
//! Maps every `orkv_core::OrkvError` 1:1 onto `PortError` per `docs/ORKV_CONTRACT.md`
//! and targets ORkv's 6 native Column Families (`CF_KV..CF_SYS`) directly.

use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use orkv::{
    default_orkv_config, open_orkv, orkv_begin_tx, orkv_checkpoint, orkv_commit_tx, orkv_compact,
    orkv_flush, orkv_get_vec, orkv_healthz, orkv_mget, orkv_prometheus_metrics, orkv_readyz,
    orkv_scan, orkv_scrub, orkv_try_begin_tx, orkv_write_batch, OrkvDb, OrkvError, ProbeReport,
    ScrubReport,
};
use orkv_lsm::{batch_delete, batch_delete_range, batch_put, new_write_batch};
use orkv_tx::{
    tx_commit_2pc, tx_delete as otx_delete, tx_delete_range as otx_delete_range, tx_get as otx_get,
    tx_prepare_2pc, tx_put as otx_put, tx_rollback_2pc, tx_rollback_to as otx_rollback_to,
    tx_savepoint as otx_savepoint, TxnSession,
};

use super::keyspace::{prefix_upper_bound, CfId};
use super::tx_backup::PortTxn;
use super::types::{BackupSummary, PortError, PortResult, PortWriteBatch, WriteOp};
use crate::store::{as_orkv_db, Store};

/// Static handle backing [`super::StoragePort::Orkv`]: zero-copy access to either
/// a standalone `Arc<OrkvDb>` or the `OrkvDb` embedded inside `Arc<Store>`.
#[derive(Clone)]
pub enum OrkvHandle {
    Direct(Arc<OrkvDb>),
    ViaStore(Arc<Store>),
}

/// Open a standalone ORkv database directly as a `StoragePort::Orkv` handle.
pub fn open_orkv_handle(dir: &Path) -> PortResult<OrkvHandle> {
    let db = open_orkv(dir, default_orkv_config()).map_err(map_orkv_err)?;
    Ok(OrkvHandle::Direct(Arc::new(db)))
}

/// Borrow the live [`OrkvDb`] from `handle` (read-only stores return `InvalidArgument`).
pub fn borrow_db(handle: &OrkvHandle) -> PortResult<&OrkvDb> {
    match handle {
        OrkvHandle::Direct(db) => Ok(db.as_ref()),
        OrkvHandle::ViaStore(st) => as_orkv_db(st).ok_or_else(|| {
            PortError::InvalidArgument("ORkv handle is not backed by a writable OrkvDb".into())
        }),
    }
}

/// Convert `rdb` CF constant (`0..=5`) to ORkv's `u8` CF ID (1:1 contract).
#[inline]
pub fn to_orkv_cf(cf: CfId) -> orkv_core::CfId {
    (cf & 0xff) as orkv_core::CfId
}

/// Canonical 10-variant `OrkvError -> PortError` mapping (`docs/ORKV_CONTRACT.md` §4).
pub fn map_orkv_err(err: OrkvError) -> PortError {
    match err {
        OrkvError::NotFound(_) => PortError::NotFound,
        OrkvError::Conflict(m) | OrkvError::AlreadyExists(m) => PortError::Conflict(m),
        OrkvError::StaleEpoch {
            expected,
            leader_hint,
            ..
        } => PortError::EpochStale {
            current_epoch: expected,
            leader_hint,
        },
        OrkvError::InvalidArgument(m) | OrkvError::Unsupported(m) => PortError::InvalidArgument(m),
        OrkvError::ResourceExhausted(m) => PortError::Capacity(m),
        OrkvError::Corruption(m) => PortError::Corruption(m),
        OrkvError::Io(e) => PortError::Io(e.to_string()),
        OrkvError::Internal(m) => PortError::Io(m),
    }
}

// ---------------------------------------------------------------------------
// KV Port on native Multi-CF ORkv (`CF_KV` .. `CF_SYS`)
// ---------------------------------------------------------------------------

pub(crate) fn handle_has_cluster_dispatch(handle: &OrkvHandle) -> bool {
    match handle {
        OrkvHandle::ViaStore(store) => match store.as_ref() {
            Store::Orkv(s) => crate::store::orkv_store::has_write_dispatcher(s),
            #[cfg(feature = "backend-rocksdb")]
            Store::LegacyRocks(_) => false,
        },
        OrkvHandle::Direct(_) => false,
    }
}

pub(crate) fn dispatch_cf_batch(
    handle: &OrkvHandle,
    batch: orkv_lsm::LsmWriteBatch,
    routing_key: Option<&[u8]>,
) -> PortResult<bool> {
    if let OrkvHandle::ViaStore(store) = handle {
        match store.as_ref() {
            Store::Orkv(s) => {
                if let Some(res) =
                    crate::store::orkv_store::dispatch_lsm_batch(s, batch, routing_key)
                {
                    return res.map(|_| true).map_err(|e| {
                        if e.to_ascii_lowercase().contains("epoch")
                            || e.to_ascii_lowercase().contains("leader")
                        {
                            PortError::EpochStale {
                                current_epoch: 0,
                                leader_hint: None,
                            }
                        } else {
                            PortError::Io(e)
                        }
                    });
                }
            }
            #[cfg(feature = "backend-rocksdb")]
            Store::LegacyRocks(_) => {}
        }
    }
    Ok(false)
}

pub fn kv_get(handle: &OrkvHandle, cf: CfId, key: &[u8]) -> PortResult<Option<Vec<u8>>> {
    let db = borrow_db(handle)?;
    orkv_get_vec(db, to_orkv_cf(cf), key).map_err(map_orkv_err)
}

pub fn kv_mget(handle: &OrkvHandle, cf: CfId, keys: &[&[u8]]) -> PortResult<Vec<Option<Vec<u8>>>> {
    let db = borrow_db(handle)?;
    let raw = orkv_mget(db, to_orkv_cf(cf), keys).map_err(map_orkv_err)?;
    Ok(raw.into_iter().map(|opt| opt.map(|b| b.to_vec())).collect())
}

pub fn kv_scan_prefix(
    handle: &OrkvHandle,
    cf: CfId,
    prefix: &[u8],
    limit: usize,
) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let db = borrow_db(handle)?;
    let upper = prefix_upper_bound(prefix);
    let rows = orkv_scan(
        db,
        to_orkv_cf(cf),
        Some(prefix),
        upper.as_deref(),
        Some(prefix),
        false,
        limit,
    )
    .map_err(map_orkv_err)?;
    Ok(rows.into_iter().map(|(k, v)| (k, v.to_vec())).collect())
}

pub fn kv_scan_range(
    handle: &OrkvHandle,
    cf: CfId,
    start: &[u8],
    end: &[u8],
    limit: usize,
) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let db = borrow_db(handle)?;
    let rows = orkv_scan(
        db,
        to_orkv_cf(cf),
        Some(start),
        Some(end),
        None,
        false,
        limit,
    )
    .map_err(map_orkv_err)?;
    Ok(rows.into_iter().map(|(k, v)| (k, v.to_vec())).collect())
}

pub fn kv_scan_reverse(
    handle: &OrkvHandle,
    cf: CfId,
    prefix: &[u8],
    limit: usize,
) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let db = borrow_db(handle)?;
    let upper = prefix_upper_bound(prefix);
    let rows = orkv_scan(
        db,
        to_orkv_cf(cf),
        Some(prefix),
        upper.as_deref(),
        Some(prefix),
        true,
        limit,
    )
    .map_err(map_orkv_err)?;
    Ok(rows.into_iter().map(|(k, v)| (k, v.to_vec())).collect())
}

pub fn kv_write_batch(handle: &OrkvHandle, batch: PortWriteBatch) -> PortResult<()> {
    if batch.ops.is_empty() {
        return Ok(());
    }
    let db = borrow_db(handle)?;
    let mut lsm_batch = new_write_batch();
    for op in batch.ops {
        match op {
            WriteOp::Put { cf, key, value } => {
                batch_put(&mut lsm_batch, to_orkv_cf(cf), key, Bytes::from(value));
            }
            WriteOp::Delete { cf, key } => {
                batch_delete(&mut lsm_batch, to_orkv_cf(cf), key);
            }
            WriteOp::DeleteRange { cf, start, end } => {
                batch_delete_range(&mut lsm_batch, to_orkv_cf(cf), start, Some(end));
            }
        }
    }
    if handle_has_cluster_dispatch(handle) {
        if dispatch_cf_batch(handle, lsm_batch, None)? {
            return Ok(());
        }
        return Err(PortError::Io("cluster write dispatcher detached".into()));
    }
    orkv_write_batch(db, lsm_batch, None).map_err(map_orkv_err)?;
    Ok(())
}

pub async fn kv_write_batch_async(handle: OrkvHandle, batch: PortWriteBatch) -> PortResult<()> {
    if batch.ops.is_empty() {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || kv_write_batch(&handle, batch))
        .await
        .map_err(|e| PortError::Io(e.to_string()))?
}

pub fn flush(handle: &OrkvHandle) -> PortResult<Option<u64>> {
    let db = borrow_db(handle)?;
    orkv_flush(db).map_err(map_orkv_err)
}

pub fn compact(handle: &OrkvHandle) -> PortResult<usize> {
    let db = borrow_db(handle)?;
    orkv_compact(db).map_err(map_orkv_err)
}

// ---------------------------------------------------------------------------
// Native MVCC TxPort (`orkv-tx`: Snapshot + 64-Shard OCC-FCW + Savepoint + 2PC)
// ---------------------------------------------------------------------------

/// Commit a buffered [`PortTxn`] atomically through native `orkv-tx::TxManager`.
pub fn commit_port_txn(handle: &OrkvHandle, txn: PortTxn) -> PortResult<()> {
    let db = borrow_db(handle)?;
    let (range_dels, writes) = txn.into_parts();
    if range_dels.is_empty() && writes.is_empty() {
        return Ok(());
    }
    let mut session = orkv_try_begin_tx(db).map_err(map_orkv_err)?;
    for (cf, start, end) in range_dels {
        otx_delete_range(&mut session, to_orkv_cf(cf), start, Some(end));
    }
    for ((cf, key), val) in writes {
        match val {
            Some(v) => otx_put(&mut session, to_orkv_cf(cf), key, Bytes::from(v)),
            None => otx_delete(&mut session, to_orkv_cf(cf), key),
        }
    }
    orkv_commit_tx(db, session, None).map_err(map_orkv_err)?;
    Ok(())
}

/// Begin a native `orkv-tx` MVCC Snapshot Isolation transaction (OCC-FCW + Savepoints + 2PC).
pub fn native_tx_begin(handle: &OrkvHandle) -> PortResult<TxnSession> {
    let db = borrow_db(handle)?;
    Ok(orkv_begin_tx(db))
}

pub fn native_tx_get(
    handle: &OrkvHandle,
    session: &TxnSession,
    cf: CfId,
    key: &[u8],
) -> PortResult<Option<Vec<u8>>> {
    let db = borrow_db(handle)?;
    otx_get(&db.tx, session, to_orkv_cf(cf), key)
        .map(|opt| opt.map(|b| b.to_vec()))
        .map_err(map_orkv_err)
}

pub fn native_tx_put(session: &mut TxnSession, cf: CfId, key: Vec<u8>, val: Vec<u8>) {
    otx_put(session, to_orkv_cf(cf), key, Bytes::from(val));
}

pub fn native_tx_delete(session: &mut TxnSession, cf: CfId, key: Vec<u8>) {
    otx_delete(session, to_orkv_cf(cf), key);
}

pub fn native_tx_delete_range(
    session: &mut TxnSession,
    cf: CfId,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
) {
    otx_delete_range(session, to_orkv_cf(cf), start, end);
}

pub fn native_tx_savepoint(session: &mut TxnSession, name: &str) {
    otx_savepoint(session, name);
}

pub fn native_tx_rollback_to(session: &mut TxnSession, name: &str) -> PortResult<()> {
    otx_rollback_to(session, name).map_err(map_orkv_err)
}

pub fn native_tx_commit(handle: &OrkvHandle, session: TxnSession) -> PortResult<u64> {
    let db = borrow_db(handle)?;
    orkv_commit_tx(db, session, None).map_err(map_orkv_err)
}

pub fn native_tx_prepare_2pc(
    handle: &OrkvHandle,
    txn_id: String,
    session: TxnSession,
    epoch: u64,
) -> PortResult<u64> {
    let db = borrow_db(handle)?;
    tx_prepare_2pc(&db.tx, session, txn_id, epoch).map_err(map_orkv_err)
}

pub fn native_tx_commit_2pc(
    handle: &OrkvHandle,
    txn_id: &str,
    current_epoch: u64,
) -> PortResult<u64> {
    let db = borrow_db(handle)?;
    tx_commit_2pc(&db.tx, txn_id, current_epoch, None).map_err(map_orkv_err)
}

pub fn native_tx_rollback_2pc(handle: &OrkvHandle, txn_id: &str) -> PortResult<()> {
    let db = borrow_db(handle)?;
    tx_rollback_2pc(&db.tx, txn_id).map_err(map_orkv_err)
}

// ---------------------------------------------------------------------------
// BackupPort (O(1) hard-link Checkpoint), Scrub, Prometheus & Health/Readiness
// ---------------------------------------------------------------------------

fn copy_ro_dir(src: &Path, dst: &Path) -> PortResult<(usize, u64)> {
    std::fs::create_dir_all(dst).map_err(|e| PortError::Io(e.to_string()))?;
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(src).map_err(|e| PortError::Io(e.to_string()))? {
        let entry = entry.map_err(|e| PortError::Io(e.to_string()))?;
        let name = entry.file_name();
        if name == "LOCK" {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&name);
        let meta = entry.metadata().map_err(|e| PortError::Io(e.to_string()))?;
        if meta.is_dir() {
            let (f, b) = copy_ro_dir(&sp, &dp)?;
            files += f;
            bytes += b;
        } else if meta.is_file() {
            let n = std::fs::copy(&sp, &dp).map_err(|e| PortError::Io(e.to_string()))?;
            files += 1;
            bytes += n;
        }
    }
    Ok((files, bytes))
}

pub fn create_checkpoint(handle: &OrkvHandle, dest_dir: &Path) -> PortResult<BackupSummary> {
    let db = match borrow_db(handle) {
        Ok(db) => db,
        Err(e) => {
            #[allow(irrefutable_let_patterns)]
            if let OrkvHandle::ViaStore(st) = handle {
                if let Store::Orkv(os) = st.as_ref() {
                    let src = crate::store::orkv_store::db_path(os);
                    let (file_count, total_bytes) = copy_ro_dir(src, dest_dir)?;
                    return Ok(BackupSummary {
                        dest_dir: dest_dir.display().to_string(),
                        last_seq: crate::store::orkv_store::latest_sequence_number(os),
                        file_count,
                        total_bytes,
                    });
                }
            }
            return Err(e);
        }
    };
    let meta = orkv_checkpoint(db, dest_dir).map_err(map_orkv_err)?;
    let total_bytes: u64 = meta.files.iter().map(|f| f.size_bytes).sum();
    Ok(BackupSummary {
        dest_dir: dest_dir.display().to_string(),
        last_seq: meta.last_seq,
        file_count: meta.files.len(),
        total_bytes,
    })
}

pub fn run_scrub(handle: &OrkvHandle) -> PortResult<ScrubReport> {
    let db = borrow_db(handle)?;
    orkv_scrub(db).map_err(map_orkv_err)
}

pub fn prometheus_metrics(handle: &OrkvHandle) -> PortResult<String> {
    let db = borrow_db(handle)?;
    Ok(orkv_prometheus_metrics(db))
}

pub fn healthz(handle: &OrkvHandle) -> PortResult<ProbeReport> {
    let db = borrow_db(handle)?;
    Ok(orkv_healthz(db))
}

pub fn readyz(handle: &OrkvHandle) -> PortResult<ProbeReport> {
    let db = borrow_db(handle)?;
    Ok(orkv_readyz(db))
}
