//! SQL transaction Leader-Follower Group-Commit coordinator (`13-1`).
//!
//! Coalesces concurrent SQL `BEGIN..COMMIT` transactions on `SyncMode::Full`
//! ORkv stores into a single atomic `WriteBatch` + single `fdatasync` wave while
//! allocating `Oracle::begin_commit` timestamps in exact wave order inside one
//! blocking task — eliminating cross-wave head-of-line stalls in `await_visible()`
//! and adding `0µs` wait latency for single-writer (`c=1`) `FULL` commits.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{oneshot, Notify};

use crate::sql::index::IndexOps;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::schema::TableSchema;
use crate::sql::tx::floor;
use crate::sql::tx::session::{BulkIndexDelete, Txn, TxnKey, TxnWrite};
use crate::sql::storage::schema::Value;
use crate::state::Shared;
use crate::sql::tx::ts::Oracle;
use crate::store::batch::WriteBatch;
use crate::store::ops;
use crate::store::rocksdb::Store;
#[cfg(feature = "backend-orkv")]
use crate::store::rocksdb::SyncMode;

const COALESCE_WINDOW_NORMAL: Duration = Duration::from_micros(150);
const MAX_WAVE_TXNS: usize = 64;
const MAX_WAVE_OPS: usize = 512;

/// Staged transaction payload handed from `session::commit_inner` to the group committer.
pub struct PendingSqlTxn {
    pub writes: BTreeMap<TxnKey, TxnWrite>,
    pub bulk_deletes: Vec<BulkIndexDelete>,
    pub schemas: BTreeMap<u32, TableSchema>,
    pub idx: IndexOps,
    pub extra_batch: WriteBatch,
    pub read_ts: u64,
    pub stripe0: Option<usize>,
}

/// Result returned to each waiting transaction after its wave completes `fdatasync`.
pub struct CommittedSqlTxn {
    pub target_ts: u64,
    pub bytes: usize,
    pub wave_len: usize,
}

struct QueuedTxn {
    pending: PendingSqlTxn,
    tx: oneshot::Sender<SqlResult<CommittedSqlTxn>>,
}

#[derive(Default)]
struct QueueState {
    flushing: bool,
    pending: Vec<QueuedTxn>,
    pending_ops: usize,
}

/// Shared Leader-Follower group-commit queue embedded in [`Oracle`].
#[derive(Default)]
pub struct SqlGroupCommitter {
    state: Mutex<QueueState>,
    threshold_wake: Notify,
    waves_total: AtomicU64,
    txns_total: AtomicU64,
    elr_waiters: std::sync::atomic::AtomicUsize,
}

/// Construct a fresh [`SqlGroupCommitter`].
pub fn new_group_committer() -> SqlGroupCommitter {
    SqlGroupCommitter::default()
}

/// Return cumulative `(waves_total, txns_total)` telemetry counters.
pub fn committer_stats(c: &SqlGroupCommitter) -> (u64, u64) {
    (
        c.waves_total.load(Ordering::Relaxed),
        c.txns_total.load(Ordering::Relaxed),
    )
}

/// True when `store` is a local `SyncMode::Full` ORkv store without a cluster write hook.
pub fn can_group_commit(store: &Store) -> bool {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => {
            crate::store::orkv_store::open_sync_mode(s) == SyncMode::Full
                && !crate::store::orkv_store::has_write_dispatcher(s)
        }
        #[allow(unreachable_patterns)]
        _ => false,
    }
}

/// Submit one explicit SQL transaction to the Leader-Follower group committer.
///
/// Under `sync_level >= 2` (`FULL`), Wave 1 flushes immediately (`0µs` wait for `c=1`);
/// concurrent transactions arriving while Wave 1 runs `fdatasync` coalesce automatically
/// into Wave 2 and share one single `fdatasync`.
pub async fn submit_sql_txn(
    store: Arc<Store>,
    oracle: Arc<Oracle>,
    committer: Arc<SqlGroupCommitter>,
    pending: PendingSqlTxn,
    sync_level: i64,
) -> SqlResult<CommittedSqlTxn> {
    let op_count = pending.writes.len().max(1);
    let (tx, rx) = oneshot::channel();
    let active_snaps = oracle.active_snapshot_count();
    let target_wave = if active_snaps > 1 {
        oracle.row_intents().active_count().clamp(2, 16)
    } else {
        1
    };
    let (become_leader, hit_threshold) = {
        let mut st = committer
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.pending_ops += op_count;
        st.pending.push(QueuedTxn { pending, tx });
        let threshold = st.pending.len() >= MAX_WAVE_TXNS
            || st.pending_ops >= MAX_WAVE_OPS
            || (sync_level >= 2 && active_snaps > 1 && st.pending.len() >= target_wave);
        if !st.flushing {
            st.flushing = true;
            (true, threshold)
        } else {
            (false, threshold)
        }
    };
    if hit_threshold {
        committer.threshold_wake.notify_one();
    }
    if become_leader {
        // c=1 suffers 0us delay; when multiple concurrent txns are active, coalesce up to
        // 150us (or until `target_wave` arrive) so hot-row peers share ONE fdatasync wave.
        let initial_wait = (sync_level <= 1 || active_snaps > 1) && !hit_threshold;
        tokio::spawn(async move {
            run_sql_flush_waves(store, oracle, committer, initial_wait).await;
        });
    }
    rx.await
        .map_err(|_| SqlError::from("sql group commit wave cancelled".to_string()))?
}

async fn run_sql_flush_waves(
    store: Arc<Store>,
    oracle: Arc<Oracle>,
    committer: Arc<SqlGroupCommitter>,
    initial_wait: bool,
) {
    if initial_wait {
        let _ =
            tokio::time::timeout(COALESCE_WINDOW_NORMAL, committer.threshold_wake.notified()).await;
    }
    loop {
        let wave = {
            let mut st = committer
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.pending.is_empty() {
                st.flushing = false;
                return;
            }
            let take = st.pending.len().min(MAX_WAVE_TXNS);
            let drained: Vec<QueuedTxn> = st.pending.drain(..take).collect();
            st.pending_ops = st
                .pending
                .iter()
                .map(|q| q.pending.writes.len().max(1))
                .sum();
            drained
        };

        let store_w = Arc::clone(&store);
        let oracle_w = Arc::clone(&oracle);
        let committer_w = Arc::clone(&committer);
        let _ = tokio::task::spawn_blocking(move || {
            apply_sql_wave(&store_w, &oracle_w, &committer_w, wave);
        })
        .await;
    }
}

fn apply_sql_wave(
    store: &Store,
    oracle: &Oracle,
    committer: &SqlGroupCommitter,
    wave: Vec<QueuedTxn>,
) {
    let mut merged = WriteBatch::default();
    let mut staged: Vec<(
        crate::sql::tx::ts::CommitHorizonGuard<'_>,
        usize,
        oneshot::Sender<SqlResult<CommittedSqlTxn>>,
    )> = Vec::with_capacity(wave.len());

    for item in wave {
        let bulk_n: u64 = item.pending.bulk_deletes.iter().map(|b| b.pks.len() as u64).sum();
        let total = (item.pending.writes.len() as u64 + bulk_n).max(1);
        let (ts, hg) = oracle.begin_commit(total, item.pending.read_ts);
        let row_ts = ts.start..ts.start + item.pending.writes.len() as u64;
        match build_commit_batch(&item.pending.writes, &item.pending.schemas, row_ts) {
            Ok(mut mini) => {
                append_bulk_deletes_to_batch(
                    &mut mini,
                    &item.pending.bulk_deletes,
                    ts.start + item.pending.writes.len() as u64,
                );
                floor::stamp(&mut mini, ts.end - 1);
                if !item.pending.extra_batch.is_empty() {
                    mini.extend_batch(item.pending.extra_batch);
                }
                crate::sql::index::maintain::apply_ops(&mut mini, item.pending.idx);
                floor::stamp_stripe(&mut mini, item.pending.stripe0, ts.end - 1);
                let bytes = mini.size_in_bytes();
                merged.extend_batch(mini);
                staged.push((hg, bytes, item.tx));
            }
            Err(err) => {
                // Drop `hg` before notifying so this failed txn does not block siblings.
                drop(hg);
                let _ = item.tx.send(Err(err));
            }
        }
    }

    if staged.is_empty() {
        return;
    }

    let wave_len = staged.len();
    match ops::batch_write(store, merged) {
        Ok(()) => {
            committer.waves_total.fetch_add(1, Ordering::Relaxed);
            committer
                .txns_total
                .fetch_add(wave_len as u64, Ordering::Relaxed);
            for (mut hg, bytes, tx) in staged {
                let target_ts = hg.finish_now();
                let _ = tx.send(Ok(CommittedSqlTxn {
                    target_ts,
                    bytes,
                    wave_len,
                }));
            }
        }
        Err(err) => {
            for (hg, _, tx) in staged {
                drop(hg);
                let _ = tx.send(Err(SqlError::from(err.clone())));
            }
        }
    }
}

/// Unified entry point for explicit SQL transactions without columnar appends (`13-1`):
/// uses the Leader-Follower group committer on local `SyncMode::Full` ORkv stores, or
/// falls back to direct `spawn_blocking` commit on non-Full / cluster stores.
/// RAII horizon pin spanning Stage A -> Stage B `fdatasync` so `oracle.now()`
/// never exposes un-fsynced writes to external readers.
#[cfg(feature = "backend-orkv")]
struct OwnedHorizonGuard {
    oracle: Arc<Oracle>,
    start_ts: u64,
    finished: bool,
}

#[cfg(feature = "backend-orkv")]
impl OwnedHorizonGuard {
    fn finish(mut self) {
        if !self.finished {
            self.finished = true;
            self.oracle.finish_commit_raw(self.start_ts);
        }
    }
}

#[cfg(feature = "backend-orkv")]
impl Drop for OwnedHorizonGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            self.oracle.finish_commit_raw(self.start_ts);
        }
    }
}

/// Stage-A result for ORkv native Aether 2-stage ELR commit (`15-1`).
#[cfg(feature = "backend-orkv")]
pub struct StagedSqlElr {
    pub staged: orkv_lsm::write::StagedWrite,
    pub target_ts: u64,
    pub bytes: usize,
    horizon: OwnedHorizonGuard,
}

/// Stage A of ORkv Aether 2-stage ELR explicit SQL commit (`15-1`):
/// runs synchronously (~5us) while holding commit & row-intent latches, writes
/// WAL frame + MemTable, keeps `oracle.now()` pinned until Stage B `fdatasync`,
/// and returns [`StagedSqlElr`] so latches drop BEFORE `fdatasync`.
#[cfg(feature = "backend-orkv")]
pub fn try_stage_sql_txn_elr(
    store: &Store,
    oracle: &Arc<Oracle>,
    pending: PendingSqlTxn,
) -> SqlResult<Option<StagedSqlElr>> {
    #[allow(irrefutable_let_patterns)]
    let Store::Orkv(orkv) = store else {
        return Ok(None);
    };
    if !can_group_commit(store) {
        return Ok(None);
    }
    let bulk_n: u64 = pending.bulk_deletes.iter().map(|b| b.pks.len() as u64).sum();
    let total = (pending.writes.len() as u64 + bulk_n).max(1);
    let ts = oracle.begin_commit_raw(total, pending.read_ts);
    let horizon = OwnedHorizonGuard {
        oracle: Arc::clone(oracle),
        start_ts: ts.start,
        finished: false,
    };
    let target_ts = ts.end - 1;
    let row_ts = ts.start..ts.start + pending.writes.len() as u64;
    let mut batch = build_commit_batch(&pending.writes, &pending.schemas, row_ts)?;
    append_bulk_deletes_to_batch(&mut batch, &pending.bulk_deletes, ts.start + pending.writes.len() as u64);
    floor::stamp(&mut batch, target_ts);
    if !pending.extra_batch.is_empty() {
        batch.extend_batch(pending.extra_batch);
    }
    crate::sql::index::maintain::apply_ops(&mut batch, pending.idx);
    floor::stamp_stripe(&mut batch, pending.stripe0, target_ts);
    let bytes = batch.size_in_bytes();
    let Some(staged) = crate::store::orkv_store::stage_batch_elr(orkv, batch)
        .map_err(SqlError::from)?
    else {
        return Ok(None);
    };
    Ok(Some(StagedSqlElr {
        staged,
        target_ts,
        bytes,
        horizon,
    }))
}

/// Stage B of ORkv Aether 2-stage ELR explicit SQL commit (`15-1`):
/// runs completely outside latches, awaits strict `wal_durable_lsn >= staged.wal_lsn`
/// (`fdatasync`), and only then advances `oracle.now()` for external readers.
#[cfg(feature = "backend-orkv")]
pub async fn await_sql_txn_elr(
    store: Arc<Store>,
    committer: Arc<SqlGroupCommitter>,
    elr: StagedSqlElr,
) -> SqlResult<CommittedSqlTxn> {
    let StagedSqlElr {
        staged,
        target_ts,
        bytes,
        horizon,
    } = elr;
    let prev = committer.elr_waiters.fetch_add(1, Ordering::AcqRel);
    let res = tokio::task::spawn_blocking(move || -> SqlResult<()> {
        #[allow(irrefutable_let_patterns)]
        let Store::Orkv(orkv) = &*store else {
            return Ok(());
        };
        crate::store::orkv_store::wait_staged_durable(orkv, staged).map_err(SqlError::from)
    })
    .await
    .map_err(|e| SqlError::from(e.to_string()))?;
    committer.elr_waiters.fetch_sub(1, Ordering::AcqRel);
    res?;
    horizon.finish();
    if prev == 0 {
        committer.waves_total.fetch_add(1, Ordering::Relaxed);
    }
    committer.txns_total.fetch_add(1, Ordering::Relaxed);
    Ok(CommittedSqlTxn {
        target_ts,
        bytes,
        wave_len: prev + 1,
    })
}

/// Unified entry point for explicit SQL transactions without columnar appends (`13-1`/`15-1`).
pub async fn commit_sql_txn(
    store: Arc<Store>,
    oracle: Arc<Oracle>,
    pending: PendingSqlTxn,
    sync_level: i64,
) -> SqlResult<CommittedSqlTxn> {
    if can_group_commit(&store) {
        let committer = oracle.group_committer();
        return submit_sql_txn(store, oracle, committer, pending, sync_level).await;
    }
    #[cfg(feature = "backend-orkv")]
    let direct_non_full = matches!(
        &*store,
        Store::Orkv(s)
            if crate::store::orkv_store::open_sync_mode(s) != SyncMode::Full
                && !crate::store::orkv_store::has_write_dispatcher(s)
    );
    #[cfg(not(feature = "backend-orkv"))]
    let direct_non_full = false;

    let run_commit = move || -> SqlResult<CommittedSqlTxn> {
        let bulk_n: u64 = pending.bulk_deletes.iter().map(|b| b.pks.len() as u64).sum();
        let total = (pending.writes.len() as u64 + bulk_n).max(1);
        let (ts, mut hg) = oracle.begin_commit(total, pending.read_ts);
        let row_ts = ts.start..ts.start + pending.writes.len() as u64;
        let mut batch = build_commit_batch(&pending.writes, &pending.schemas, row_ts)?;
        append_bulk_deletes_to_batch(&mut batch, &pending.bulk_deletes, ts.start + pending.writes.len() as u64);
        if !pending.extra_batch.is_empty() {
            batch.extend_batch(pending.extra_batch);
        }
        crate::sql::index::maintain::apply_ops(&mut batch, pending.idx);
        floor::stamp(&mut batch, ts.end - 1);
        floor::stamp_stripe(&mut batch, pending.stripe0, ts.end - 1);
        let bytes = batch.size_in_bytes();
        ops::batch_write(&store, batch).map_err(SqlError::from)?;
        let target_ts = hg.finish_now();
        Ok(CommittedSqlTxn {
            target_ts,
            bytes,
            wave_len: 1,
        })
    };
    if direct_non_full {
        return run_commit();
    }
    tokio::task::spawn_blocking(run_commit)
        .await
        .map_err(|e| SqlError::from(e.to_string()))?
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
    for (&table_id, schema) in schemas {
        if schema.indexes.is_empty() {
            continue;
        }
        let range_lo = (table_id, Vec::new());
        let range_hi = (table_id.saturating_add(1), Vec::new());
        let plain_sec_only = schema.indexes.iter().all(|ix| {
            !ix.unique
                && ix.vector.is_none()
                && ix.predicate.is_none()
                && !ix.force_index_id_ns
                && ix.columns.len() <= 1
                && ix.columns.iter().all(|c| c.asc && c.expr_sql.is_none())
        });
        if plain_sec_only {
            use crate::sql::index::{self, keys, IndexRef};
            let sec_cols: Vec<usize> = schema
                .indexes
                .iter()
                .map(|ix| index::column_pos(schema, &IndexRef::of(ix)))
                .collect::<Result<Vec<_>, _>>()
                .map_err(SqlError::from)?;
            let bulk_prefixes: Vec<(usize, &[u8])> = txn
                .bulk_idx_deletes
                .iter()
                .filter(|(tid, _, _)| *tid == table_id)
                .map(|(_, cpos, pfx)| (*cpos as usize, pfx.as_slice()))
                .collect();
            let tid_be = table_id.to_be_bytes();
            for (k, w) in txn.writes.range(range_lo..range_hi) {
                let pk = &k.1;
                let fetched_old;
                let old_ref: Option<&[Value]> = match txn.olds.get(k) {
                    Some(captured) => captured.as_deref(),
                    None => {
                        fetched_old = crate::sql::index::visible_row_at_pk(
                            &shared.store,
                            schema,
                            pk,
                            txn.read_ts,
                        )
                        .map_err(SqlError::from)?;
                        fetched_old.as_deref()
                    }
                };
                let new_ref: Option<&[Value]> = match w {
                    crate::sql::tx::TxnWrite::Row(values) => Some(values.as_slice()),
                    crate::sql::tx::TxnWrite::Tombstone => None,
                };
                for &cpos in &sec_cols {
                    let ov = old_ref.and_then(|r| r.get(cpos)).filter(|v| !matches!(v, Value::Null));
                    let nv = new_ref.and_then(|r| r.get(cpos)).filter(|v| !matches!(v, Value::Null));
                    if ov == nv {
                        continue;
                    }
                    if let Some(v) = ov {
                        if schema.ordered_native {
                            let mut ikey = Vec::with_capacity(26 + pk.len());
                            ikey.push(crate::storage_port::keyspace::NAMESPACE_SQL_IDX);
                            ikey.push(crate::sql::storage::codec::KIND_SQL_INDEX);
                            ikey.extend_from_slice(&tid_be);
                            ikey.extend_from_slice(&(cpos as u32).to_be_bytes());
                            keys::col_key_append(v, &mut ikey).map_err(SqlError::from)?;
                            let covered = bulk_prefixes
                                .iter()
                                .any(|(bc, bpfx)| *bc == cpos && ikey.as_slice() == *bpfx);
                            if !covered {
                                ikey.extend_from_slice(pk);
                                ops.push((ikey, None));
                            }
                        } else {
                            let ck = keys::col_key_of(v).map_err(SqlError::from)?;
                            ops.push((keys::secondary_key_for(schema, cpos as u32, &ck, pk), None));
                        }
                    }
                    if let Some(v) = nv {
                        if schema.ordered_native {
                            let mut ikey = Vec::with_capacity(26 + pk.len());
                            ikey.push(crate::storage_port::keyspace::NAMESPACE_SQL_IDX);
                            ikey.push(crate::sql::storage::codec::KIND_SQL_INDEX);
                            ikey.extend_from_slice(&tid_be);
                            ikey.extend_from_slice(&(cpos as u32).to_be_bytes());
                            keys::col_key_append(v, &mut ikey).map_err(SqlError::from)?;
                            ikey.extend_from_slice(pk);
                            ops.push((ikey, Some(Vec::new())));
                        } else {
                            let ck = keys::col_key_of(v).map_err(SqlError::from)?;
                            ops.push((
                                keys::secondary_key_for(schema, cpos as u32, &ck, pk),
                                Some(Vec::new()),
                            ));
                        }
                    }
                }
            }
            continue;
        }
        let mut olds: Vec<(Vec<u8>, Option<Vec<Value>>)> = Vec::new();
        let mut news: Vec<(&Vec<u8>, Option<&Vec<Value>>)> = Vec::new();
        for (k, w) in txn.writes.range(range_lo..range_hi) {
            let pk = &k.1;
            let old = match txn.olds.get(k) {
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


/// The commit MVCC batch: staged writes in deterministic `(table_id, pk_key)` order,
/// one timestamp each from `ts_range`.
pub fn build_commit_batch(
    writes: &BTreeMap<TxnKey, TxnWrite>,
    schemas: &BTreeMap<u32, TableSchema>,
    ts_range: std::ops::Range<u64>,
) -> SqlResult<WriteBatch> {
    use crate::sql::parse::error::ErrorCode;
    use crate::sql::storage::row;

    let mut batch = WriteBatch::with_capacity(writes.len() * 2 + 4);
    let static_tomb = bytes::Bytes::from_static(&[row::HEADER_TOMBSTONE]);
    for (i, ((table_id, pk), w)) in writes.iter().enumerate() {
        let next = ts_range.start + i as u64;
        let schema = schemas.get(table_id).ok_or_else(|| {
            SqlError::new(
                ErrorCode::NoSuchTable,
                format!("table {table_id} was dropped during the transaction"),
            )
        })?;
        if schema.ordered_native {
            let tid_be = table_id.to_be_bytes();
            let mut lkey = Vec::with_capacity(5 + pk.len());
            lkey.push(crate::sql::storage::latest::LATEST_ROW_TAG);
            lkey.extend_from_slice(&tid_be);
            lkey.extend_from_slice(pk);
            let mut vkey = Vec::with_capacity(13 + pk.len());
            vkey.push(crate::storage_port::keyspace::NAMESPACE_SQL_ROW);
            vkey.extend_from_slice(&tid_be);
            vkey.extend_from_slice(pk);
            vkey.extend_from_slice(&(!next).to_be_bytes());
            match w {
                TxnWrite::Tombstone => {
                    let mut sh = [0u8; 9];
                    sh[..8].copy_from_slice(&next.to_be_bytes());
                    sh[8] = row::HEADER_TOMBSTONE;
                    batch.put_bytes_owned(lkey, bytes::Bytes::copy_from_slice(&sh));
                    batch.put_bytes_owned(vkey, static_tomb.clone());
                }
                TxnWrite::Row(values) => {
                    let mut sh = Vec::with_capacity(96);
                    sh.extend_from_slice(&next.to_be_bytes());
                    crate::sql::storage::row_project::encode_row_append(schema, values, &mut sh)
                        .map_err(SqlError::from)?;
                    let sh_bytes = bytes::Bytes::from(sh);
                    let row_bytes = sh_bytes.slice(8..);
                    batch.put_bytes_owned(lkey, sh_bytes);
                    batch.put_bytes_owned(vkey, row_bytes);
                }
            }
        } else {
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
    }
    if ts_range.end > ts_range.start {
        floor::stamp(&mut batch, ts_range.end - 1);
    }
    Ok(batch)
}

/// Append bulk indexed deletes (`15-1`) into the same atomic commit `WriteBatch`:
/// 1) Writes canonical `0x1F` MVCC tombstones (1 op/row, zero value alloc).
/// 2) Range-invalidates `0x1D` latest shadow cache (`delete_range`) + writes durable `0x1C` marker.
/// 3) Range-deletes the filtered secondary index prefix (`delete_range`).
/// 4) Writes durable `0x1C` dirty-index markers for any other non-unique secondary indexes.
pub fn append_bulk_deletes_to_batch(
    batch: &mut WriteBatch,
    bulk_deletes: &[BulkIndexDelete],
    mut next_ts: u64,
) {
    if bulk_deletes.is_empty() {
        return;
    }
    let static_tomb = bytes::Bytes::from_static(&[crate::sql::storage::row::HEADER_TOMBSTONE]);
    let one = bytes::Bytes::from_static(&[1u8]);
    for bd in bulk_deletes {
        let tid = bd.schema.id;
        let tid_be = tid.to_be_bytes();
        // O(1) shadow cache invalidation + durable marker.
        let mut sh_lo = Vec::with_capacity(5);
        sh_lo.push(crate::sql::storage::latest::LATEST_ROW_TAG);
        sh_lo.extend_from_slice(&tid_be);
        let sh_hi = crate::store::rocksdb::key_upper_bound(&sh_lo);
        batch.delete_range(&sh_lo, sh_hi.as_deref().unwrap_or(&[]));
        batch.put_bytes_owned(Oracle::shadow_inv_marker_key(tid), one.clone());
        // O(1) range delete of the filtered secondary index prefix.
        let idx_hi = crate::store::rocksdb::key_upper_bound(&bd.filter_prefix);
        batch.delete_range(&bd.filter_prefix, idx_hi.as_deref().unwrap_or(&[]));
        // Durable dirty-index markers for other non-unique secondary indexes on this table.
        for &cpos in &bd.other_sec_cols {
            batch.put_bytes_owned(Oracle::dirty_idx_marker_key(tid, cpos), one.clone());
        }
        // Canonical 0x1F MVCC tombstones (1 op per deleted PK).
        for pk in &bd.pks {
            let ts = next_ts;
            next_ts += 1;
            let mut vkey = Vec::with_capacity(13 + pk.len());
            vkey.push(crate::storage_port::keyspace::NAMESPACE_SQL_ROW);
            vkey.extend_from_slice(&tid_be);
            vkey.extend_from_slice(pk);
            vkey.extend_from_slice(&(!ts).to_be_bytes());
            batch.put_bytes_owned(vkey, static_tomb.clone());
        }
    }
}

/// First-committer-wins validation: every staged pk must have its
/// newest committed version at `ts <= read_ts`. A version committed
/// after our snapshot means someone else won the race -> 1213.
pub fn conflict_check(store: &Store, txn: &Txn) -> SqlResult<()> {
    for (table_id, pk) in txn.writes.keys() {
        if let Some(ts) = newest_version_ts(store, *table_id, pk).map_err(SqlError::from)? {
            if ts > txn.read_ts {
                return Err(SqlError::new(
                    crate::sql::parse::error::ErrorCode::WriteConflict,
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
            Some(s) => crate::sql::storage::row::version_prefix_for(s, pk),
            None => crate::sql::storage::row::version_prefix(*table_id, pk),
        };
        if let Some(ts) = newest_version_ts_at_prefix(store, &prefix).map_err(SqlError::from)? {
            if ts > txn.read_ts {
                return Err(SqlError::new(
                    crate::sql::parse::error::ErrorCode::WriteConflict,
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
    let prefix = crate::sql::storage::row::version_prefix(table_id, pk_key);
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
    Ok(crate::sql::storage::row::parse_version_key(&key).map(|(_, _, _, ts)| ts))
}

/// Schemas of every table the write set touches, by table id.
pub

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
