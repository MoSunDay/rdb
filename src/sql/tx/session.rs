//! Explicit BEGIN/COMMIT/ROLLBACK snapshot transactions (M2).
//!
//! A [`Txn`] is plain data: the pinned read timestamp plus the staged
//! write set (`table_id + pk_key -> row | tombstone`). Every operation
//! on it is a free function -- staging overlays the buffer (last write
//! per pk wins), snapshot reads MERGE the buffer over the store's
//! visible rows, and COMMIT validates then flushes one deterministic
//! MVCC batch:
//!
//! 1. `conflict_check`: first-committer-wins -- for every staged pk the
//!    newest committed version must be at `ts <= read_ts`, else the
//!    commit fails with error 1213 and the client retries;
//! 2. `alloc_n(len)`: one timestamp per staged write, assigned in
//!    `(table_id, pk_key)` byte order so the batch is reproducible;
//! 3. `build_commit_batch`: one version (row or tombstone) per write;
//! 4. the batch goes through the fsync write path and the snapshot is
//!    unregistered on EVERY exit path (success, conflict, io error).
//!
//! ROLLBACK and a dropped connection just unregister + drop the buffer;
//! nothing staged ever touched the store.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::store::WriteBatch;

use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::row;
use crate::sql::storage::schema::{Engine, TableSchema, Value};
use crate::sql::tx::floor;
use crate::sql::tx::Oracle;
use crate::state::Shared;
use crate::store::ops;

/// Buffered write identity: `(table_id, encoded primary key)`.
pub type TxnKey = (u32, Vec<u8>);

/// One buffered write: a full-width row or a delete marker.
#[derive(Debug, Clone, PartialEq)]
pub enum TxnWrite {
    Row(Vec<Value>),
    Tombstone,
}

/// One `SAVEPOINT name` marker. It snapshots the staged write set in
/// full (a later stage can OVERWRITE a pre-marker pk in place, so a
/// bare length truncation could not restore the pre-marker state),
/// records the append-buffer lengths (appends are append-only, so
/// lengths restore exactly), and the latch keys held at creation --
/// `ROLLBACK TO` keeps those and releases latches taken after it.
#[derive(Debug, Clone, PartialEq)]
pub struct Savepoint {
    pub name: String,
    pub writes: BTreeMap<TxnKey, TxnWrite>,
    /// Pre-txn snapshot rows captured for staged keys (needed for cross-node
    /// index deletions on COMMIT when the row lives on a remote shard).
    pub olds: BTreeMap<TxnKey, Option<Vec<Value>>>,
    /// table name -> staged append count at marker time.
    pub appends: BTreeMap<String, usize>,
    /// Latch keys this txn held when the marker was set.
    pub latches: Vec<crate::sql::tx::latch::LatchKey>,
    pub staged_ddl_len: usize,
    pub staged_schemas: BTreeMap<String, Option<TableSchema>>,
    pub staged_sequences: BTreeMap<String, (i64, i64)>,
}

/// Deferred bulk indexed DELETE staged in a transaction (`15-1`): avoids per-row
/// `mget` + `BTreeMap` overhead when deleting `>= 256` rows by non-unique secondary index.
#[derive(Debug, Clone, PartialEq)]
pub struct BulkIndexDelete {
    pub schema: TableSchema,
    pub filter_col_pos: u32,
    pub filter_prefix: Vec<u8>,
    pub other_sec_cols: Vec<u32>,
    pub pks: Vec<Vec<u8>>,
}

/// One open snapshot transaction: pure state, no behavior attached.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Txn {
    /// Snapshot pin: reads see versions with `ts <= read_ts`.
    pub read_ts: u64,
    /// Unique id of this txn (latch-registry owner). `Txn::default()`
    /// keeps 0 and never takes latches; real BEGINs allocate above it.
    pub id: u64,
    /// Staged writes; at most one entry per (table, pk).
    pub writes: BTreeMap<TxnKey, TxnWrite>,
    /// Pre-txn snapshot rows recorded on first touch of each key (enables
    /// cross-node UPDATE/DELETE index cleanup at COMMIT time).
    pub olds: BTreeMap<TxnKey, Option<Vec<Value>>>,
    /// Columnar appends per table name, staged at INSERT, flushed at COMMIT.
    pub appends: BTreeMap<String, Vec<Vec<Value>>>,
    /// Engine of the first staged write; later stages of the other
    /// engine are rejected (one transaction touches one engine).
    pub mode: Option<Engine>,
    /// SAVEPOINT markers in creation order; a repeated name shadows
    /// (lookups find the LAST marker of that name).
    pub savepoints: Vec<Savepoint>,
    /// Buffered transactional DDL ops (committed atomically on COMMIT, dropped on ROLLBACK) (03-4).
    pub staged_ddl: Vec<crate::sql::exec::txn_ddl::TxnDdlOp>,
    /// Transaction-local schema overlay (`lower(name) -> Some(schema) | None (dropped)`).
    pub staged_schemas: BTreeMap<String, Option<TableSchema>>,
    /// Transaction-local AUTO_INCREMENT bumps (`table_name -> (next, hwm)`), flushed at COMMIT.
    pub staged_sequences: BTreeMap<String, (i64, i64)>,
    /// Whole-value secondary-index prefix deletes `(table_id, col_pos, prefix)` (`15-1`).
    pub bulk_idx_deletes: Vec<(u32, u32, Vec<u8>)>,
    /// Deferred bulk indexed deletes flushed directly into `WriteBatch` at COMMIT (`15-1`).
    pub bulk_deletes: Vec<BulkIndexDelete>,
    /// Cached schemas for tables touched by this txn (eliminates `catalog::list_tables` on COMMIT).
    pub cached_schemas: BTreeMap<u32, Arc<TableSchema>>,
}

/// BEGIN: pin the latest committed timestamp and register the snapshot
/// (keeps the GC watermark behind every open reader).
pub fn begin(oracle: &Oracle) -> Txn {
    let read_ts = oracle.now();
    oracle.register_snapshot(read_ts);
    Txn {
        read_ts,
        id: crate::sql::tx::latch::next_owner_id(),
        writes: BTreeMap::new(),
        olds: BTreeMap::new(),
        appends: BTreeMap::new(),
        mode: None,
        savepoints: Vec::new(),
        staged_ddl: Vec::new(),
        staged_schemas: BTreeMap::new(),
        staged_sequences: BTreeMap::new(),
        bulk_idx_deletes: Vec::new(),
        bulk_deletes: Vec::new(),
        cached_schemas: BTreeMap::new(),
    }
}

/// Materialize any staged `bulk_deletes` into `txn.writes` so subsequent intra-txn
/// reads/writes/savepoints observe 100% exact transactional overlay semantics.
pub fn materialize_bulk_deletes(txn: &mut Txn) {
    if txn.bulk_deletes.is_empty() {
        return;
    }
    let staged = std::mem::take(&mut txn.bulk_deletes);
    for bd in staged {
        let tid = bd.schema.id;
        txn.bulk_idx_deletes
            .push((tid, bd.filter_col_pos, bd.filter_prefix));
        for pk in bd.pks {
            txn.writes.insert((tid, pk), TxnWrite::Tombstone);
        }
    }
}

/// Stage one full-width row into the columnar append buffer of its
/// table (INSERT on a columnar table; append-only, no pk dedup).
/// Rejects a transaction that already staged row-store writes: one
/// transaction touches exactly one engine.
pub fn stage_append(txn: &mut Txn, table_name: &str, values: Vec<Value>) -> SqlResult<()> {
    check_engine(txn, Engine::Columnar)?;
    txn.mode = Some(Engine::Columnar);
    txn.appends
        .entry(table_name.to_string())
        .or_default()
        .push(values);
    Ok(())
}

/// Stage a full-width row (INSERT, or the new-pk half of a pk-moving
/// UPDATE). Later stages of the same pk replace earlier ones. Rejects
/// a transaction that already staged columnar appends.
pub fn stage_upsert(txn: &mut Txn, schema: &TableSchema, values: Vec<Value>) -> SqlResult<()> {
    check_engine(txn, Engine::Row)?;
    txn.mode = Some(Engine::Row);
    let pk = row::pk_encode_row(schema, &values).map_err(SqlError::from)?;
    txn.writes.insert((schema.id, pk), TxnWrite::Row(values));
    Ok(())
}

/// Cache `schema` on `txn` so `COMMIT` avoids scanning the full catalog.
#[inline]
pub fn cache_schema(txn: &mut Txn, schema: &Arc<TableSchema>) {
    txn.cached_schemas
        .entry(schema.id)
        .or_insert_with(|| Arc::clone(schema));
}

/// Zero-clone stage helper when caller already holds `Arc<TableSchema>` and encoded `pk`.
pub fn stage_upsert_arc_pk(
    txn: &mut Txn,
    schema: &Arc<TableSchema>,
    pk: Vec<u8>,
    values: Vec<Value>,
    old: Option<Vec<Value>>,
) -> SqlResult<()> {
    check_engine(txn, Engine::Row)?;
    txn.mode = Some(Engine::Row);
    cache_schema(txn, schema);
    txn.olds.entry((schema.id, pk.clone())).or_insert(old);
    txn.writes.insert((schema.id, pk), TxnWrite::Row(values));
    Ok(())
}

/// Same as [`stage_upsert`], also recording the pre-txn snapshot row on first
/// touch so cross-node UPDATEs retain their old indexed values for COMMIT.
pub fn stage_upsert_with_old(
    txn: &mut Txn,
    schema: &TableSchema,
    values: Vec<Value>,
    old: Option<Vec<Value>>,
) -> SqlResult<()> {
    check_engine(txn, Engine::Row)?;
    txn.mode = Some(Engine::Row);
    let pk = row::pk_encode_row(schema, &values).map_err(SqlError::from)?;
    txn.olds.entry((schema.id, pk.clone())).or_insert(old);
    txn.writes.insert((schema.id, pk), TxnWrite::Row(values));
    Ok(())
}

/// Stage a delete marker for one pk (DELETE, or the old-pk half of a
/// pk-moving UPDATE). Rejects a transaction that already staged
/// columnar appends.
pub fn stage_delete(txn: &mut Txn, schema: &TableSchema, pk_key: Vec<u8>) -> SqlResult<()> {
    check_engine(txn, Engine::Row)?;
    txn.mode = Some(Engine::Row);
    txn.writes.insert((schema.id, pk_key), TxnWrite::Tombstone);
    Ok(())
}

/// Same as [`stage_delete`], also recording the pre-txn snapshot row on first
/// touch so cross-node DELETEs/PK-moves clean up old secondary/unique indexes.
pub fn stage_delete_with_old(
    txn: &mut Txn,
    schema: &TableSchema,
    pk_key: Vec<u8>,
    old: Option<Vec<Value>>,
) -> SqlResult<()> {
    check_engine(txn, Engine::Row)?;
    txn.mode = Some(Engine::Row);
    txn.olds.entry((schema.id, pk_key.clone())).or_insert(old);
    txn.writes.insert((schema.id, pk_key), TxnWrite::Tombstone);
    Ok(())
}

// ---- SAVEPOINT / ROLLBACK TO / RELEASE SAVEPOINT (MySQL semantics) ----

/// MySQL 1305: `SAVEPOINT {name} does not exist`.
pub fn unknown_savepoint(name: &str) -> SqlError {
    SqlError::new(
        ErrorCode::UnknownSavepoint,
        format!("SAVEPOINT {name} does not exist"),
    )
}

/// `SAVEPOINT name`: record a marker over the current staged state.
/// Reusing an existing name is legal and SHADOWS the old marker (the
/// most recent marker of a name wins; the old one stays in the stack
/// but is unreachable by name until the newer one is dropped).
pub fn savepoint(txn: &mut Txn, name: &str) {
    txn.savepoints.push(Savepoint {
        name: name.to_string(),
        writes: txn.writes.clone(),
        olds: txn.olds.clone(),
        appends: txn
            .appends
            .iter()
            .map(|(t, rows)| (t.clone(), rows.len()))
            .collect(),
        latches: crate::sql::tx::latch::held_by(txn.id),
        staged_ddl_len: txn.staged_ddl.len(),
        staged_schemas: txn.staged_schemas.clone(),
        staged_sequences: txn.staged_sequences.clone(),
    });
}

/// Position of the NEWEST marker named `name` (savepoint names are
/// case-insensitive, like MySQL identifiers).
fn marker_of(txn: &Txn, name: &str) -> Option<usize> {
    txn.savepoints
        .iter()
        .rposition(|s| s.name.eq_ignore_ascii_case(name))
}

/// `ROLLBACK TO [SAVEPOINT] name`: restore the staged write set and
/// append buffers to the marker's snapshot. The txn itself stays open,
/// the marker itself is KEPT, and every savepoint created after it is
/// dropped (MySQL semantics). Row latches taken BEFORE the savepoint
/// are kept (MySQL keeps locks acquired before the savepoint); ones
/// taken after it are released with the undone writes.
pub fn rollback_to(txn: &mut Txn, name: &str) -> SqlResult<()> {
    let pos = marker_of(txn, name).ok_or_else(|| unknown_savepoint(name))?;
    let marker = txn.savepoints[pos].clone();
    txn.writes = marker.writes.clone();
    txn.olds = marker.olds.clone();
    // appends are append-only: truncating each table's buffer to its
    // marker-time length restores the exact staged prefix; tables the
    // marker never saw disappear entirely.
    let lens = marker.appends.clone();
    txn.appends.retain(|t, _| lens.contains_key(t));
    for (t, rows) in txn.appends.iter_mut() {
        let len = lens.get(t).copied().unwrap_or(0);
        rows.truncate(len);
    }
    txn.staged_ddl.truncate(marker.staged_ddl_len);
    txn.staged_schemas = marker.staged_schemas.clone();
    txn.staged_sequences = marker.staged_sequences.clone();
    txn.savepoints.truncate(pos + 1);
    let keep: std::collections::BTreeSet<_> = marker.latches.into_iter().collect();
    let stale: Vec<_> = crate::sql::tx::latch::held_by(txn.id)
        .into_iter()
        .filter(|k| !keep.contains(k))
        .collect();
    crate::sql::tx::latch::release_keys(txn.id, &stale);
    Ok(())
}

/// `RELEASE [SAVEPOINT] name`: forget the marker and every savepoint
/// created after it. Nothing staged is undone (RELEASE is bookkeeping
/// only, per MySQL).
pub fn release_savepoint(txn: &mut Txn, name: &str) -> SqlResult<()> {
    let pos = marker_of(txn, name).ok_or_else(|| unknown_savepoint(name))?;
    txn.savepoints.truncate(pos);
    Ok(())
}

/// Enforce the one-engine-per-transaction rule at the single staging
/// choke point every write path funnels through.
fn check_engine(txn: &Txn, engine: Engine) -> SqlResult<()> {
    match txn.mode {
        None => Ok(()),
        Some(m) if m == engine => Ok(()),
        Some(m) => Err(SqlError::new(
            ErrorCode::NotSupported,
            format!(
                "a transaction cannot mix row-store and columnar writes                  (already staged a {} write)",
                if m.is_columnar() { "columnar" } else { "row-store" }
            ),
        )),
    }
}

/// Own-write visibility: overlay the staged writes of `schema.id` on
/// the store's snapshot rows. Tombstones drop rows, staged rows replace
/// matching store rows and INJECT pks the store scan did not produce
/// (fresh inserts, or keys whose visible version is a tombstone).
/// Output stays ordered by pk_key bytes, like the store scan.
pub fn merge_rows(
    schema: &TableSchema,
    store_rows: Vec<Vec<Value>>,
    txn: &Txn,
) -> SqlResult<Vec<Vec<Value>>> {
    if !txn.writes.keys().any(|(tid, _)| *tid == schema.id) {
        return Ok(store_rows);
    }
    let mut merged: BTreeMap<Vec<u8>, Vec<Value>> = BTreeMap::new();
    for r in store_rows {
        let pk = row::pk_encode_row(schema, &r).map_err(SqlError::from)?;
        merged.insert(pk, r);
    }
    for ((table_id, pk), w) in &txn.writes {
        if *table_id != schema.id {
            continue;
        }
        match w {
            TxnWrite::Row(values) => {
                merged.insert(pk.clone(), values.clone());
            }
            TxnWrite::Tombstone => {
                merged.remove(pk);
            }
        }
    }
    Ok(merged.into_values().collect())
}

pub use super::group_commit::{conflict_check, conflict_check_with_schemas};
pub(crate) use super::group_commit::{newest_version_ts, newest_version_ts_at_prefix};

pub(crate) fn written_schemas(shared: &Shared, txn: &Txn) -> BTreeMap<u32, Arc<TableSchema>> {
    if txn.staged_schemas.is_empty() && !txn.cached_schemas.is_empty() {
        let mut out = BTreeMap::new();
        let mut missing = false;
        let mut last_id = None;
        for &(tid, _) in txn.writes.keys() {
            if last_id == Some(tid) {
                continue;
            }
            last_id = Some(tid);
            if let Some(sc) = txn.cached_schemas.get(&tid) {
                out.insert(tid, Arc::clone(sc));
            } else {
                missing = true;
                break;
            }
        }
        if !missing {
            return out;
        }
    }
    let ids: Vec<u32> = txn.writes.keys().map(|(id, _)| *id).collect();
    catalog::list_tables(shared)
        .into_iter()
        .filter(|s| ids.contains(&s.id))
        .map(|s| (s.id, Arc::new(s)))
        .collect()
}

pub use super::group_commit::build_commit_batch;

#[path = "session_commit.rs"]
mod session_commit;
pub use super::group_commit::commit_index_ops;
pub use self::session_commit::{commit, commit_with_sync, rollback};

#[cfg(test)]
#[path = "session_tests.rs"]
mod session_tests;

#[cfg(test)]
#[path = "savepoint_tests.rs"]
mod savepoint_tests;

#[cfg(test)]
#[path = "session_index_tests.rs"]
mod session_index_tests;
