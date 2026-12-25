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
use crate::sql::tx::session::{build_commit_batch, TxnKey, TxnWrite};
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
    let (become_leader, hit_threshold) = {
        let mut st = committer
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.pending_ops += op_count;
        st.pending.push(QueuedTxn { pending, tx });
        let threshold = st.pending.len() >= MAX_WAVE_TXNS || st.pending_ops >= MAX_WAVE_OPS;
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
        // FULL (sync_level >= 2): zero artificial delay on Wave 1 so c=1 suffers 0us overhead;
        // concurrent writers naturally queue up while Wave 1 executes fdatasync.
        let initial_wait = sync_level <= 1 && !hit_threshold;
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
        let total = item.pending.writes.len() as u64;
        let (ts, hg) = oracle.begin_commit(total, item.pending.read_ts);
        match build_commit_batch(&item.pending.writes, &item.pending.schemas, ts.clone()) {
            Ok(mut mini) => {
                crate::sql::index::maintain::apply_ops(&mut mini, item.pending.idx);
                floor::stamp_stripe(&mut mini, item.pending.stripe0, ts.end - 1);
                if !item.pending.extra_batch.is_empty() {
                    mini.extend_batch(item.pending.extra_batch);
                }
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
    tokio::task::spawn_blocking(move || -> SqlResult<CommittedSqlTxn> {
        let total = pending.writes.len() as u64;
        let (ts, mut hg) = oracle.begin_commit(total, pending.read_ts);
        let mut batch = build_commit_batch(&pending.writes, &pending.schemas, ts.clone())?;
        crate::sql::index::maintain::apply_ops(&mut batch, pending.idx);
        floor::stamp_stripe(&mut batch, pending.stripe0, ts.end - 1);
        if !pending.extra_batch.is_empty() {
            batch.extend_batch(pending.extra_batch);
        }
        let bytes = batch.size_in_bytes();
        ops::batch_write(&store, batch).map_err(SqlError::from)?;
        let target_ts = hg.finish_now();
        Ok(CommittedSqlTxn {
            target_ts,
            bytes,
            wave_len: 1,
        })
    })
    .await
    .map_err(|e| SqlError::from(e.to_string()))?
}
