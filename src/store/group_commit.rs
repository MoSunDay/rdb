//! Async SQL Group-Commit batch coalescer (`10-3` T10).
//!
//! When a session executes with `PRAGMA synchronous = NORMAL | OFF` on a store
//! opened with strict `SyncMode::Full` (ORkv `GroupCommitSync`), concurrent
//! disjoint SQL commits are merged via O(1) `WriteBatch::extend_batch` into a
//! single atomic `LsmWriteBatch` flush, amortizing `fdatasync` across writers.
//! Flush waves run inside a spawned task so caller cancellation never stalls
//! sibling waiters.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{oneshot, Notify};

use super::batch::WriteBatch;
use super::ops;
use super::rocksdb::{Store, SyncMode};

const COALESCE_WINDOW: Duration = Duration::from_micros(200);
const MAX_WAVE_BATCHES: usize = 64;
const MAX_WAVE_BYTES: usize = 2 * 1024 * 1024;

struct PendingCommit {
    batch: WriteBatch,
    tx: oneshot::Sender<Result<usize, String>>,
}

#[derive(Default)]
struct QueueState {
    flushing: bool,
    pending: Vec<PendingCommit>,
    pending_bytes: usize,
}

/// Shared batch-coalescing queue attached to [`super::orkv_store::OrkvStore`].
#[derive(Default)]
pub struct GroupCommitCoalescer {
    state: Mutex<QueueState>,
    threshold_wake: Notify,
}

/// Submit one SQL commit `batch` under `sync_level` (`0=OFF, 1=NORMAL, 2+=FULL`).
/// Returns the number of logical commits coalesced in the applied wave.
pub async fn commit_sql_batch(
    store: Arc<Store>,
    batch: WriteBatch,
    sync_level: i64,
) -> Result<usize, String> {
    if batch.is_empty() {
        return Ok(0);
    }
    // `FULL` or non-Full-opened stores (already using ORkv PeriodicMs/NoSync)
    // commit directly without any coalescing delay.
    let coalescer = match &*store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s)
            if super::orkv_store::open_sync_mode(s) == SyncMode::Full
                && !super::orkv_store::has_write_dispatcher(s) =>
        {
            super::orkv_store::group_commit_coalescer(s)
        }
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s)
            if super::orkv_store::open_sync_mode(s) != SyncMode::Full
                && !super::orkv_store::has_write_dispatcher(s) =>
        {
            ops::batch_write_sql_direct(&store, batch)?;
            return Ok(1);
        }
        _ => {
            ops::batch_write_async(store, batch).await?;
            return Ok(1);
        }
    };

    let (tx, rx) = oneshot::channel();
    let batch_bytes = batch.size_in_bytes();
    let (become_leader, hit_threshold) = {
        let mut st = coalescer
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.pending_bytes += batch_bytes;
        st.pending.push(PendingCommit { batch, tx });
        let threshold = st.pending.len() >= MAX_WAVE_BATCHES || st.pending_bytes >= MAX_WAVE_BYTES;
        if !st.flushing {
            st.flushing = true;
            (true, threshold)
        } else {
            (false, threshold)
        }
    };
    if hit_threshold {
        coalescer.threshold_wake.notify_one();
    }
    if become_leader {
        let store_bg = Arc::clone(&store);
        let coal_bg = Arc::clone(&coalescer);
        tokio::spawn(async move {
            run_flush_waves(store_bg, coal_bg, sync_level <= 1 && !hit_threshold).await;
        });
    }
    rx.await
        .map_err(|_| "group commit wave cancelled".to_string())?
}

async fn run_flush_waves(
    store: Arc<Store>,
    coalescer: Arc<GroupCommitCoalescer>,
    initial_wait: bool,
) {
    if initial_wait {
        let _ = tokio::time::timeout(COALESCE_WINDOW, coalescer.threshold_wake.notified()).await;
    }
    loop {
        let wave = {
            let mut st = coalescer
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.pending.is_empty() {
                st.flushing = false;
                return;
            }
            st.pending_bytes = 0;
            std::mem::take(&mut st.pending)
        };
        let wave_len = wave.len();
        let mut merged = WriteBatch::default();
        let mut waiters = Vec::with_capacity(wave_len);
        for item in wave {
            merged.extend_batch(item.batch);
            waiters.push(item.tx);
        }
        let res = ops::batch_write_async(Arc::clone(&store), merged).await;
        match res {
            Ok(()) => {
                for tx in waiters {
                    let _ = tx.send(Ok(wave_len));
                }
            }
            Err(e) => {
                for tx in waiters {
                    let _ = tx.send(Err(e.clone()));
                }
            }
        }
    }
}
