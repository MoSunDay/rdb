//! Multi-model, slot-free `StoragePort` boundary (02-2).
//!
//! Static enum dispatch (`LegacyRocks` today; `Orkv` in Stage 2 `06-1`) keeps
//! zero virtual-dispatch overhead on the hot path while exposing all 8 ports
//! aligned 1:1 with `/root/orkv`:
//! `KvPort`, `SqlStorePort`, `TxPort`, `LogPort`, `JsonbPort`, `SearchPort`,
//! `ColumnarPort`, and `BackupPort`.

pub mod keyspace;
pub mod multimodel;
#[cfg(test)]
mod multimodel_tests;
#[cfg(feature = "full")]
pub mod redis_port;
pub mod tx_backup;
pub mod types;

use std::sync::Arc;

use rocksdb::WriteBatch;

use crate::store::{ops, Store};
use keyspace::{
    cf_scoped_key, ordered_index_key, ordered_index_prefix, ordered_pk_prefix, ordered_row_key,
    ordered_table_prefix, parse_ordered_row_key, prefix_upper_bound, strip_cf_scope, CfId,
    CF_SQL_IDX, CF_SQL_ROW,
};
use types::{
    batch_delete, batch_delete_range, batch_put, new_batch, PortBackendKind, PortError, PortResult,
    PortWriteBatch, SqlRowEntry, WriteOp,
};

pub use tx_backup::{
    create_checkpoint, tx_begin, tx_commit, tx_delete, tx_delete_range, tx_get, tx_put,
    tx_rollback_to, tx_savepoint, PortTxn,
};

/// Unified storage port (static enum — zero `dyn` overhead).
#[derive(Clone)]
pub enum StoragePort {
    /// Transitional RocksDB-backed adapter scoped by CF prefix bytes.
    LegacyRocks(Arc<Store>),
}

/// Construct a transitional `StoragePort` over an existing `Store`.
pub fn from_legacy_store(store: Arc<Store>) -> StoragePort {
    StoragePort::LegacyRocks(store)
}

pub fn backend_kind(port: &StoragePort) -> PortBackendKind {
    match port {
        StoragePort::LegacyRocks(_) => PortBackendKind::LegacyRocks,
    }
}

// ---------------------------------------------------------------------------
// KV Port (aligned with `orkv::{orkv_get, orkv_put, orkv_mget, orkv_scan, ...}`)
// ---------------------------------------------------------------------------

pub fn kv_get(port: &StoragePort, cf: CfId, key: &[u8]) -> PortResult<Option<Vec<u8>>> {
    match port {
        StoragePort::LegacyRocks(store) => {
            let phys = cf_scoped_key(cf, key);
            ops::get_physical(store, &phys).map_err(PortError::from)
        }
    }
}

pub fn kv_put(port: &StoragePort, cf: CfId, key: &[u8], value: &[u8]) -> PortResult<()> {
    let mut b = new_batch();
    batch_put(&mut b, cf, key.to_vec(), value.to_vec());
    kv_write_batch(port, b)
}

pub fn kv_delete(port: &StoragePort, cf: CfId, key: &[u8]) -> PortResult<()> {
    let mut b = new_batch();
    batch_delete(&mut b, cf, key.to_vec());
    kv_write_batch(port, b)
}

pub fn kv_mget(port: &StoragePort, cf: CfId, keys: &[&[u8]]) -> PortResult<Vec<Option<Vec<u8>>>> {
    match port {
        StoragePort::LegacyRocks(store) => {
            let phys: Vec<Vec<u8>> = keys.iter().map(|k| cf_scoped_key(cf, k)).collect();
            let raw = store.db.multi_get(&phys);
            let mut out = Vec::with_capacity(raw.len());
            for item in raw {
                out.push(item.map_err(|e| PortError::Io(e.to_string()))?);
            }
            Ok(out)
        }
    }
}

pub fn kv_scan_prefix(
    port: &StoragePort,
    cf: CfId,
    prefix: &[u8],
    limit: usize,
) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    match port {
        StoragePort::LegacyRocks(store) => {
            let phys_pfx = cf_scoped_key(cf, prefix);
            let mut out = Vec::new();
            ops::for_each_from(store, &phys_pfx, false, &mut |k, v| {
                if !k.starts_with(&phys_pfx) {
                    return false;
                }
                if let Some(logical) = strip_cf_scope(cf, k) {
                    out.push((logical.to_vec(), v.to_vec()));
                }
                limit == 0 || out.len() < limit
            })
            .map_err(PortError::from)?;
            Ok(out)
        }
    }
}

pub fn kv_scan_range(
    port: &StoragePort,
    cf: CfId,
    start: &[u8],
    end: &[u8],
    limit: usize,
) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    match port {
        StoragePort::LegacyRocks(store) => {
            let phys_lo = cf_scoped_key(cf, start);
            let phys_hi = cf_scoped_key(cf, end);
            let mut out = Vec::new();
            ops::for_each_from(store, &phys_lo, false, &mut |k, v| {
                if k >= phys_hi.as_slice() {
                    return false;
                }
                if let Some(logical) = strip_cf_scope(cf, k) {
                    out.push((logical.to_vec(), v.to_vec()));
                }
                limit == 0 || out.len() < limit
            })
            .map_err(PortError::from)?;
            Ok(out)
        }
    }
}

pub fn kv_scan_reverse(
    port: &StoragePort,
    cf: CfId,
    prefix: &[u8],
    limit: usize,
) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    match port {
        StoragePort::LegacyRocks(store) => {
            let phys_pfx = cf_scoped_key(cf, prefix);
            let Some(upper) = prefix_upper_bound(&phys_pfx) else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            ops::for_each_down_from(store, &upper, true, &mut |k, v| {
                if !k.starts_with(&phys_pfx) {
                    return false;
                }
                if let Some(logical) = strip_cf_scope(cf, k) {
                    out.push((logical.to_vec(), v.to_vec()));
                }
                limit == 0 || out.len() < limit
            })
            .map_err(PortError::from)?;
            Ok(out)
        }
    }
}

pub fn kv_delete_range(port: &StoragePort, cf: CfId, start: &[u8], end: &[u8]) -> PortResult<()> {
    let mut b = new_batch();
    batch_delete_range(&mut b, cf, start.to_vec(), end.to_vec());
    kv_write_batch(port, b)
}

fn translate_legacy_batch(batch: PortWriteBatch) -> WriteBatch {
    let mut wb = WriteBatch::default();
    for op in batch.ops {
        match op {
            WriteOp::Put { cf, key, value } => wb.put(cf_scoped_key(cf, &key), value),
            WriteOp::Delete { cf, key } => wb.delete(cf_scoped_key(cf, &key)),
            WriteOp::DeleteRange { cf, start, end } => {
                wb.delete_range(cf_scoped_key(cf, &start), cf_scoped_key(cf, &end));
            }
        }
    }
    wb
}

pub fn kv_write_batch(port: &StoragePort, batch: PortWriteBatch) -> PortResult<()> {
    if batch.ops.is_empty() {
        return Ok(());
    }
    match port {
        StoragePort::LegacyRocks(store) => {
            let wb = translate_legacy_batch(batch);
            ops::batch_write(store, wb).map_err(PortError::from)
        }
    }
}

pub async fn kv_write_batch_async(port: &StoragePort, batch: PortWriteBatch) -> PortResult<()> {
    if batch.ops.is_empty() {
        return Ok(());
    }
    match port {
        StoragePort::LegacyRocks(store) => {
            let wb = translate_legacy_batch(batch);
            ops::batch_write_async(Arc::clone(store), wb)
                .await
                .map_err(PortError::from)
        }
    }
}

// ---------------------------------------------------------------------------
// Ordered SQL Port (`CF_SQL_ROW` & `CF_SQL_IDX`, zero 16,384-slot scatter)
// ---------------------------------------------------------------------------

pub fn sql_put_row_version(
    port: &StoragePort,
    table_id: u32,
    pk: &[u8],
    ts: u64,
    encoded_val: &[u8],
) -> PortResult<()> {
    kv_put(
        port,
        CF_SQL_ROW,
        &ordered_row_key(table_id, pk, ts),
        encoded_val,
    )
}

pub fn sql_latest_row_version(
    port: &StoragePort,
    table_id: u32,
    pk: &[u8],
    read_ts: u64,
) -> PortResult<Option<(u64, Vec<u8>)>> {
    let pfx = ordered_pk_prefix(table_id, pk);
    let pairs = kv_scan_prefix(port, CF_SQL_ROW, &pfx, 0)?;
    for (k, v) in pairs {
        if let Some((_, _, ts)) = parse_ordered_row_key(&k) {
            if ts <= read_ts {
                return Ok(Some((ts, v)));
            }
        }
    }
    Ok(None)
}

/// Single-seek contiguous scan of every visible version in `table_id`, ordered by PK.
pub fn sql_scan_table_versions(
    port: &StoragePort,
    table_id: u32,
    read_ts: u64,
) -> PortResult<Vec<SqlRowEntry>> {
    let pfx = ordered_table_prefix(table_id);
    let pairs = kv_scan_prefix(port, CF_SQL_ROW, &pfx, 0)?;
    let mut out: Vec<(Vec<u8>, u64, Vec<u8>)> = Vec::new();
    let mut last_pk: Option<Vec<u8>> = None;
    for (k, v) in pairs {
        if let Some((tid, pk, ts)) = parse_ordered_row_key(&k) {
            if tid == table_id && ts <= read_ts && last_pk.as_deref() != Some(pk.as_slice()) {
                last_pk = Some(pk.clone());
                out.push((pk, ts, v));
            }
        }
    }
    Ok(out)
}

pub fn sql_put_index_entry(
    port: &StoragePort,
    kind: u8,
    table_id: u32,
    col_pos: u32,
    col_key: &[u8],
    pk: &[u8],
    val: &[u8],
) -> PortResult<()> {
    kv_put(
        port,
        CF_SQL_IDX,
        &ordered_index_key(kind, table_id, col_pos, col_key, pk),
        val,
    )
}

pub fn sql_scan_index_prefix(
    port: &StoragePort,
    table_id: u32,
    col_pos: u32,
    kind: u8,
    limit: usize,
) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    kv_scan_prefix(
        port,
        CF_SQL_IDX,
        &ordered_index_prefix(table_id, col_pos, kind),
        limit,
    )
}
