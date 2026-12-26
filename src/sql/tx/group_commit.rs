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


#[path = "group_commit_batch.rs"]
mod batch;

pub use self::batch::{
    append_bulk_deletes_to_batch, build_commit_batch, commit_index_ops, conflict_check,
    conflict_check_with_schemas,
};
pub(crate) use self::batch::{newest_version_ts, newest_version_ts_at_prefix};
