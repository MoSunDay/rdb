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
use std::ops::Range;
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
use crate::store::Store;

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

/// First-committer-wins validation: every staged pk must have its
/// newest committed version at `ts <= read_ts`. A version committed
/// after our snapshot means someone else won the race -> 1213.
pub fn conflict_check(store: &Store, txn: &Txn) -> SqlResult<()> {
    for (table_id, pk) in txn.writes.keys() {
        if let Some(ts) = newest_version_ts(store, *table_id, pk).map_err(SqlError::from)? {
            if ts > txn.read_ts {
                return Err(SqlError::new(
                    ErrorCode::WriteConflict,
                    format!(
                        "write-write conflict on PK (table {table_id}, key {}): \
                         committed at ts {ts} after snapshot ts {}",
                        hex(pk),
                        txn.read_ts
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Newest committed version ts of (table_id, pk_key), if any. The
/// versions of one pk sort newest-first, so the FIRST store key at or
/// after the version prefix is the newest one -- one seek per staged pk.
/// Prepared (0x02) versions count too: an in-flight 2PC write must
/// lose a racing prepare exactly like a committed one.
/// Schema-aware first-committer-wins conflict check (supports both slot-free
/// `ordered_native` tables and legacy slotted tables).
pub fn conflict_check_with_schemas(
    store: &Store,
    txn: &Txn,
    schemas: &BTreeMap<u32, TableSchema>,
) -> SqlResult<()> {
    for (table_id, pk) in txn.writes.keys() {
        let prefix = match schemas.get(table_id) {
            Some(s) => row::version_prefix_for(s, pk),
            None => row::version_prefix(*table_id, pk),
        };
        if let Some(ts) = newest_version_ts_at_prefix(store, &prefix).map_err(SqlError::from)? {
            if ts > txn.read_ts {
                return Err(SqlError::new(
                    ErrorCode::WriteConflict,
                    format!(
                        "write-write conflict on PK (table {table_id}, key {}):                          committed at ts {ts} after snapshot ts {}",
                        hex(pk),
                        txn.read_ts
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn newest_version_ts(
    store: &Store,
    table_id: u32,
    pk_key: &[u8],
) -> Result<Option<u64>, String> {
    let prefix = row::version_prefix(table_id, pk_key);
    newest_version_ts_at_prefix(store, &prefix)
}

pub(crate) fn newest_version_ts_at_prefix(
    store: &Store,
    prefix: &[u8],
) -> Result<Option<u64>, String> {
    if let Some(ts) =
        crate::sql::storage::latest::probe_newest_ts_from_version_prefix(store, prefix)?
    {
        return Ok(Some(ts));
    }
    let Some(key) = ops::first_key_from(store, prefix)? else {
        return Ok(None);
    };
    if !key.starts_with(prefix) {
        return Ok(None);
    }
    Ok(row::parse_version_key(&key).map(|(_, _, _, ts)| ts))
}

/// Schemas of every table the write set touches, by table id.
pub fn written_schemas(shared: &Shared, txn: &Txn) -> BTreeMap<u32, TableSchema> {
    let ids: Vec<u32> = txn.writes.keys().map(|(id, _)| *id).collect();
    catalog::list_tables(shared)
        .into_iter()
        .filter(|s| ids.contains(&s.id))
        .map(|s| (s.id, s))
        .collect()
}

/// The commit MVCC batch: staged writes in deterministic
/// `(table_id, pk_key)` order, one timestamp each from `ts_range`
/// (consumed sequentially). Exactly one version per staged write --
/// intra-txn overwrite already collapsed in the buffer.
pub fn build_commit_batch(
    writes: &BTreeMap<TxnKey, TxnWrite>,
    schemas: &BTreeMap<u32, TableSchema>,
    ts_range: Range<u64>,
) -> SqlResult<WriteBatch> {
    let mut batch = WriteBatch::default();
    for (i, ((table_id, pk), w)) in writes.iter().enumerate() {
        let next = ts_range.start + i as u64;
        let schema = schemas.get(table_id).ok_or_else(|| {
            SqlError::new(
                ErrorCode::NoSuchTable,
                format!("table {table_id} was dropped during the transaction"),
            )
        })?;
        let val = match w {
            TxnWrite::Row(values) => row::encode_row(schema, values).map_err(SqlError::from)?,
            TxnWrite::Tombstone => row::encode_tombstone(),
        };
        crate::sql::storage::latest::put_version_and_shadow(
            &mut batch,
            schema,
            row::slot_of(*table_id, pk),
            pk,
            next,
            val,
        );
    }
    // Same-batch ts floor (restart clock fencing, see tx::floor): the
    // caller re-stamps with the WHOLE txn's range end - 1 when columnar
    // segment metas (which take the range's tail timestamps) join this
    // batch -- last stamp wins, so the floor stays the batch max.
    floor::stamp(&mut batch, ts_range.end - 1);
    Ok(batch)
}

/// COMMIT: validate -> stamp -> flush. The snapshot is released on every
/// exit path; a failed commit leaves nothing behind (the caller dropped
/// the buffer by handing it over).
pub async fn commit(shared: &Shared, txn: Txn) -> SqlResult<()> {
    commit_with_sync(shared, txn, 2).await
}

/// Commit `txn` honoring session `PRAGMA synchronous` (`0=OFF, 1=NORMAL, 2+=FULL`).
pub async fn commit_with_sync(shared: &Shared, txn: Txn, sync_level: i64) -> SqlResult<()> {
    let out = commit_inner(shared, &txn, sync_level).await;
    shared.sql_ts.unregister_snapshot(txn.read_ts);
    // Every exit path releases the txn's row latches (success,
    // conflict, io error): a failed commit must not strand locks.
    crate::sql::tx::latch::release_owner(txn.id);
    out
}

async fn commit_inner(shared: &Shared, txn: &Txn, sync_level: i64) -> SqlResult<()> {
    if txn.writes.is_empty()
        && txn.appends.is_empty()
        && txn.staged_ddl.is_empty()
        && txn.staged_sequences.is_empty()
    {
        return Ok(()); // read-only txn: nothing to validate or write
    }
    let ddl_commit = if !txn.staged_ddl.is_empty() {
        Some(
            crate::sql::exec::txn_ddl::commit_staged_ddl_catalog(shared, txn.staged_ddl.clone())
                .await?,
        )
    } else {
        None
    };
    let mut txn_owned;
    let txn = if let Some(ref dc) = ddl_commit {
        if !dc.dropped_table_ids.is_empty() {
            txn_owned = txn.clone();
            txn_owned
                .writes
                .retain(|(tid, _), _| !dc.dropped_table_ids.contains(tid));
            txn_owned
                .olds
                .retain(|(tid, _), _| !dc.dropped_table_ids.contains(tid));
            &txn_owned
        } else {
            txn
        }
    } else {
        txn
    };
    if txn.writes.is_empty() && txn.appends.is_empty() {
        if let Some(dc) = ddl_commit {
            crate::sql::exec::txn_ddl::backfill_staged_indexes(shared, dc.backfill_targets).await?;
        }
        if !txn.staged_sequences.is_empty() {
            crate::sql::exec::sequence::flush_staged_sequences(shared, &txn.staged_sequences)
                .await?;
        }
        return Ok(());
    }
    // M3: with a ready cluster and any remote slot-owner, the commit
    // becomes a 2PC (participants validate; the coordinator's own
    // slice runs through the same participant code by direct call).
    // Single-node deployments never enter this branch: the exact M2
    // batch sequence below stays untouched. Segments travel inside the
    // plan attached to the coordinator's own slice.
    // The write frontier is reserved BEFORE planning so the plan's ts
    // range can never stamp versions below the txn's read point; the
    // plan (or the local batch below) allocates one ts per staged
    // write plus one per appended segment.
    let want = txn.writes.len() as u64 + txn.appends.len() as u64;
    // Index ops derived BEFORE the reserve: the strict predicate must
    // see the same key set `dist::plan::build` routes -- row versions
    // PLUS unique reservations and secondary ops, each by its own slot.
    // A txn whose rows are all local can still run as 2PC when an index
    // plane hashes to a remote owner, and must fail fast then too.
    let mut schemas = written_schemas(shared, txn);
    if let Some(ref dc) = ddl_commit {
        if !dc.added_index_ids.is_empty() {
            for (tid, s) in schemas.iter_mut() {
                s.indexes
                    .retain(|ix| !dc.added_index_ids.contains(&(*tid, ix.id)));
            }
        }
    }
    // Index maintenance BEFORE the rows land: old row sides are
    // recovered from the store at the txn's own snapshot (the same
    // versions its reads would have seen), unique claims are validated
    // against them, and the entry ops ride in the same commit batch.
    // Same vector-posting RMW window as apply_writes: latch every
    // touched schema's vector indexes across ops-compute + commit batch
    // (BTreeMap order = deterministic multi-table lock order).
    let mut vec_guards = Vec::new();
    for schema in schemas.values() {
        vec_guards
            .extend(crate::sql::index::vector::lock_schema_indexes(&shared.latch, schema).await);
    }
    // Enforce row-latch conflicts held by other transactions before committing.
    let latch_keys: Vec<crate::sql::tx::latch::LatchKey> = txn.writes.keys().cloned().collect();
    crate::sql::tx::latch::check_write_conflict(txn.id, &latch_keys)?;

    let is_remote =
        crate::sql::dist::routing(shared).is_some_and(|r| r.addrs.iter().any(|a| a != &r.host));
    if is_remote {
        let idx = commit_index_ops(shared, txn, &schemas)?;
        let mut probes: Vec<Vec<u8>> = txn
            .writes
            .keys()
            .map(|(table_id, pk)| crate::sql::dist::row_probe(*table_id, pk))
            .collect();
        probes.extend(idx.iter().map(|(k, _)| k.clone()));
        let strict = crate::sql::dist::any_remote_owner(shared, &probes);
        shared
            .sql_ts
            .reserve_write_frontier(txn.read_ts, want, strict)
            .await?;
        if let Some(plan) = crate::sql::dist::plan::try_plan_txn(shared, txn)? {
            return crate::sql::dist::twopc::run(shared, &plan).await;
        }
    }
    // Collect old rows for any touched table carrying unique indexes so both
    // vacated and newly-claimed unique-key stripes are locked deterministically.
    let mut old_unique_rows: Vec<(u32, Vec<Value>)> = Vec::new();
    for (tid, pk) in txn.writes.keys() {
        if let Some(schema) = schemas.get(tid) {
            if schema
                .indexes
                .iter()
                .any(|i| i.unique && i.vector.is_none())
            {
                let old = match txn.olds.get(&(*tid, pk.clone())) {
                    Some(v) => v.clone(),
                    None => {
                        crate::sql::index::visible_row_at_pk(&shared.store, schema, pk, txn.read_ts)
                            .map_err(SqlError::from)?
                    }
                };
                if let Some(o) = old {
                    old_unique_rows.push((*tid, o));
                }
            }
        }
    }
    let stripes =
        crate::sql::tx::commit_latch::stripes_for_txn(&txn.writes, &schemas, &old_unique_rows);
    // H2-1 (02-1): sharded per-key commit latch serializes conflicting PK and
    // unique-index writers while disjoint commits run fully in parallel.
    let commit_t0 = std::time::Instant::now();
    let _write_guard =
        crate::sql::tx::commit_latch::acquire_stripes(shared.sql_ts.commit_latches(), &stripes)
            .await;
    crate::monitor_sql::observe_lock_wait(
        &shared.monitor.sql_storage,
        commit_t0.elapsed().as_secs_f64(),
    );
    crate::sql::tx::latch::check_write_conflict(txn.id, &latch_keys)?;
    conflict_check_with_schemas(&shared.store, txn, &schemas)?;
    let idx = commit_index_ops(shared, txn, &schemas)?;
    let mut metas = Vec::new();
    let batch_bytes = if txn.appends.is_empty() {
        // Co-locate begin_commit + batch build + sync WAL write + finish_now inside
        // one blocking task so ts allocation order matches GroupCommitWal queue order,
        // eliminating cross-batch head-of-line stalls in await_visible().
        let store = Arc::clone(&shared.store);
        let oracle = Arc::clone(&shared.sql_ts);
        let writes = txn.writes.clone();
        let read_ts = txn.read_ts;
        let stripe0 = stripes.first().copied();
        let (target_ts, bytes) = tokio::task::spawn_blocking(move || -> SqlResult<(u64, usize)> {
            let total = writes.len() as u64;
            let (ts, mut hg) = oracle.begin_commit(total, read_ts);
            let mut batch = build_commit_batch(&writes, &schemas, ts.clone())?;
            crate::sql::index::maintain::apply_ops(&mut batch, idx);
            floor::stamp_stripe(&mut batch, stripe0, ts.end - 1);
            let bytes = batch.size_in_bytes();
            ops::batch_write(&store, batch).map_err(SqlError::from)?;
            let target = hg.finish_now();
            Ok((target, bytes))
        })
        .await
        .map_err(|e| SqlError::from(e.to_string()))??;
        drop(_write_guard);
        shared.sql_ts.await_visible(target_ts).await;
        (bytes, 1usize, false)
    } else {
        // Rows and columnar appends share ONE ts range and publish in one
        // atomic batch: rows take the head, one ts per columnar table's
        // segment takes the tail (BTreeMap order = deterministic).
        let total = txn.writes.len() as u64 + txn.appends.len() as u64;
        let (ts, horizon_guard) = shared.sql_ts.begin_commit(total, txn.read_ts);
        let row_ts = ts.start..ts.start + txn.writes.len() as u64;
        let mut batch = build_commit_batch(&txn.writes, &schemas, row_ts)?;
        crate::sql::index::maintain::apply_ops(&mut batch, idx);
        for (i, (table, rows)) in txn.appends.iter().enumerate() {
            let commit_ts = ts.start + txn.writes.len() as u64 + i as u64;
            let meta = crate::sql::columnar::commit::flush_appends(shared, table, rows, commit_ts)?;
            let encoded = crate::sql::columnar::meta::encode_meta(&meta)
                .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
            batch.put(
                crate::sql::columnar::meta::meta_key(meta.table_id, meta.segment_id),
                encoded,
            );
            metas.push(meta);
        }
        floor::stamp_stripe(&mut batch, stripes.first().copied(), ts.end - 1);
        let local_seq_updates = crate::sql::exec::sequence::stage_local_sequences_in_batch(
            shared,
            &txn.staged_sequences,
            &mut batch,
        );
        let bytes = batch.size_in_bytes();
        let wave_sz = ops::batch_write_sql_async(Arc::clone(&shared.store), batch, sync_level)
            .await
            .map_err(SqlError::from)?;
        let seq_atomic = local_seq_updates.is_some();
        if let Some(updates) = local_seq_updates {
            crate::sql::exec::sequence::apply_local_sequence_updates(shared, updates);
        }
        drop(_write_guard);
        horizon_guard.finish_and_await_visible().await;
        (bytes, wave_sz.max(1), seq_atomic)
    };
    let (batch_bytes, wave_sz, seq_flushed_atomically) = batch_bytes;
    crate::monitor_sql::observe_group_commit(&shared.monitor.sql_storage, wave_sz, batch_bytes);
    crate::monitor_sql::observe_commit(
        &shared.monitor.sql_storage,
        commit_t0.elapsed().as_secs_f64(),
    );
    for m in &metas {
        crate::sql::columnar::registry_of(shared).insert(m);
    }
    if let Some(dc) = ddl_commit {
        crate::sql::exec::txn_ddl::backfill_staged_indexes(shared, dc.backfill_targets).await?;
    }
    if !seq_flushed_atomically && !txn.staged_sequences.is_empty() {
        crate::sql::exec::sequence::flush_staged_sequences(shared, &txn.staged_sequences).await?;
    }
    Ok(())
}

/// Index-entry ops of a whole staged write set, per table, with unique
/// constraints checked at the txn snapshot. Rows the txn inserts (no
/// visible old version) plan as inserts; staged rows replace their
/// snapshot-visible predecessors; tombstones plan as deletes. Unique
/// claims therefore see exactly what a serial re-execution would.
pub fn commit_index_ops(
    shared: &Shared,
    txn: &Txn,
    schemas: &BTreeMap<u32, TableSchema>,
) -> SqlResult<crate::sql::index::IndexOps> {
    use crate::sql::index::{maintain, RowSide};

    let mut ops = crate::sql::index::IndexOps::new();
    for (table_id, schema) in schemas {
        if schema.indexes.is_empty() {
            continue;
        }
        // old row sides recovered at the snapshot (owned here, borrowed
        // by the transitions below)
        let mut olds: Vec<(Vec<u8>, Option<Vec<Value>>)> = Vec::new();
        let mut news: Vec<(&Vec<u8>, Option<&Vec<Value>>)> = Vec::new();
        for ((tid, pk), w) in &txn.writes {
            if tid != table_id {
                continue;
            }
            let old = match txn.olds.get(&(*table_id, pk.clone())) {
                Some(captured) => captured.clone(),
                None => {
                    crate::sql::index::visible_row_at_pk(&shared.store, schema, pk, txn.read_ts)
                        .map_err(SqlError::from)?
                }
            };
            olds.push((pk.clone(), old));
            news.push((
                pk,
                match w {
                    crate::sql::tx::TxnWrite::Row(values) => Some(values),
                    crate::sql::tx::TxnWrite::Tombstone => None,
                },
            ));
        }
        let transitions: Vec<maintain::Transition<'_>> = olds
            .iter()
            .zip(news.iter())
            .map(|((pk, old), (npk, new))| maintain::Transition {
                old: old.as_ref().map(|o| RowSide {
                    pk_key: pk,
                    values: o,
                }),
                new: new.map(|n| RowSide {
                    pk_key: npk,
                    values: n,
                }),
            })
            .collect();
        ops.extend(maintain::batch_ops(&shared.store, schema, &transitions)?);
    }
    Ok(ops)
}

/// ROLLBACK (and connection-end cleanup): release the snapshot and
/// discard the staged writes -- none of them ever reached the store.
pub fn rollback(oracle: &Oracle, txn: Txn) {
    oracle.unregister_snapshot(txn.read_ts);
    // Savepoints and row latches die with the txn.
    crate::sql::tx::latch::release_owner(txn.id);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod session_tests;

#[cfg(test)]
#[path = "savepoint_tests.rs"]
mod savepoint_tests;

#[cfg(test)]
#[path = "session_index_tests.rs"]
mod session_index_tests;
