//! Cross-connection RESP write Group-Commit coordinator (`15-2`).
//!
//! Coalesces concurrent `WriteBatch` commits from multiple RESP connections
//! (covering `SET`, `HSET`, `LPUSH`, `RPUSH`, `SADD`, `ZADD`, `XADD`, `DEL`,
//! `INCR`, `EXPIRE`, `JSON.SET`, `MULTI/EXEC`, and pipeline write runs) on
//! local `SyncMode::Full` ORkv stores into a single atomic `LsmWriteBatch` +
//! single `fdatasync` wave while keeping `0µs` wait overhead for `c=1` and
//! strict `RPO=0` (`SIGKILL` zero data loss).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{oneshot, Notify};

use crate::store::batch::WriteBatch;
use crate::store::ops;
use crate::store::rocksdb::Store;
#[cfg(feature = "backend-orkv")]
use crate::store::rocksdb::SyncMode;

const MAX_WAVE_BATCHES: usize = 128;
const MAX_WAVE_BYTES: usize = 4 * 1024 * 1024;
const ADAPTIVE_COALESCE_WINDOW: Duration = Duration::from_micros(300);

struct PendingRespWrite {
    batch: WriteBatch,
    tx: oneshot::Sender<Result<(), String>>,
}

#[derive(Default)]
struct QueueState {
    flushing: bool,
    pending: Vec<PendingRespWrite>,
    pending_bytes: usize,
}

/// Shared Leader-Follower group-commit queue embedded in [`crate::store::orkv_store::OrkvStore`].
#[derive(Default)]
pub struct RespGroupCommitter {
    state: Mutex<QueueState>,
    threshold_wake: Notify,
    waves_total: AtomicU64,
    batches_total: AtomicU64,
    inflight_writers: AtomicUsize,
    last_wave_len: AtomicUsize,
}

/// Construct a fresh [`RespGroupCommitter`].
pub fn new_committer() -> RespGroupCommitter {
    RespGroupCommitter::default()
}

/// Return cumulative `(waves_total, batches_total)` telemetry counters.
pub fn committer_stats(c: &RespGroupCommitter) -> (u64, u64) {
    (
        c.waves_total.load(Ordering::Relaxed),
        c.batches_total.load(Ordering::Relaxed),
    )
}

/// Return cumulative `(waves_total, batches_total)` for `store` (0, 0 if non-ORkv).
pub fn store_stats(store: &Store) -> (u64, u64) {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => committer_stats(&crate::store::orkv_store::resp_group_committer(s)),
        #[allow(unreachable_patterns)]
        _ => (0, 0),
    }
}

/// Commit a RESP `WriteBatch` through cross-connection Leader-Follower Group Commit.
///
/// - Local `SyncMode::Full` ORkv (standalone): Wave 1 flushes immediately (`0µs`
///   wait for `c=1`); concurrent writes arriving during Wave 1's `fdatasync`
///   coalesce into Wave 2 and share ONE atomic `LsmWriteBatch` + `fdatasync`.
///   Waiters only receive `Ok(())` AFTER `fdatasync` succeeds (`RPO=0`).
/// - Local `SyncMode::Normal`/`Off` ORkv: direct inline `ops::batch_write` with
///   zero `spawn_blocking` hop.
/// - Clustered / non-ORkv stores: falls back cleanly to `ops::batch_write_async`.
pub async fn commit_resp_batch(store: Arc<Store>, batch: WriteBatch) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }
    let committer = match &*store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s)
            if crate::store::orkv_store::open_sync_mode(s) == SyncMode::Full
                && !crate::store::orkv_store::has_write_dispatcher(s) =>
        {
            crate::store::orkv_store::resp_group_committer(s)
        }
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s)
            if crate::store::orkv_store::open_sync_mode(s) != SyncMode::Full
                && !crate::store::orkv_store::has_write_dispatcher(s) =>
        {
            return ops::batch_write(&store, batch);
        }
        _ => return ops::batch_write_async(store, batch).await,
    };

    let (tx, rx) = oneshot::channel();
    let batch_bytes = batch.size_in_bytes();
    let active_now = committer.inflight_writers.fetch_add(1, Ordering::AcqRel) + 1;
    let prev_wave = committer.last_wave_len.load(Ordering::Acquire);
    let target_wave = active_now.max(prev_wave).min(MAX_WAVE_BATCHES);
    let (become_leader, hit_threshold, initial_wait) = {
        let mut st = committer
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.pending_bytes += batch_bytes;
        st.pending.push(PendingRespWrite { batch, tx });
        let threshold = st.pending.len() >= MAX_WAVE_BATCHES
            || st.pending_bytes >= MAX_WAVE_BYTES
            || (target_wave > 1 && st.pending.len() >= target_wave);
        if !st.flushing {
            st.flushing = true;
            // c=1 suffers 0us delay; concurrent writers wait up to 300us (or wake
            // instantly once `target_wave` peers arrive) so Wave 1 never splits!
            (true, threshold, target_wave > 1 && !threshold)
        } else {
            (false, threshold, false)
        }
    };
    if hit_threshold {
        committer.threshold_wake.notify_one();
    }
    if become_leader {
        let store_bg = Arc::clone(&store);
        let comm_bg = Arc::clone(&committer);
        tokio::spawn(async move {
            run_flush_waves(store_bg, comm_bg, initial_wait).await;
        });
    }
    let out = rx
        .await
        .map_err(|_| "resp group commit wave cancelled".to_string())?;
    committer.inflight_writers.fetch_sub(1, Ordering::AcqRel);
    out
}

async fn run_flush_waves(
    store: Arc<Store>,
    committer: Arc<RespGroupCommitter>,
    initial_wait: bool,
) {
    if initial_wait {
        let _ = tokio::time::timeout(
            ADAPTIVE_COALESCE_WINDOW,
            committer.threshold_wake.notified(),
        )
        .await;
    }
    loop {
        let wave = {
            let mut st = committer
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.pending.is_empty() {
                st.flushing = false;
                if committer.inflight_writers.load(Ordering::Acquire) == 0 {
                    committer.last_wave_len.store(1, Ordering::Release);
                }
                return;
            }
            st.pending_bytes = 0;
            std::mem::take(&mut st.pending)
        };
        let wave_len = wave.len();
        let mut waiters = Vec::with_capacity(wave_len);
        let merged = if wave_len == 1 {
            let item = wave.into_iter().next().expect("wave_len == 1");
            waiters.push(item.tx);
            item.batch
        } else {
            let mut m = WriteBatch::with_capacity(wave_len * 2);
            for item in wave {
                m.extend_batch(item.batch);
                waiters.push(item.tx);
            }
            m
        };

        let res = ops::batch_write_async(Arc::clone(&store), merged).await;
        committer.last_wave_len.store(wave_len, Ordering::Release);
        committer.waves_total.fetch_add(1, Ordering::Relaxed);
        committer
            .batches_total
            .fetch_add(wave_len as u64, Ordering::Relaxed);
        match res {
            Ok(()) => {
                for tx in waiters {
                    let _ = tx.send(Ok(()));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    #[tokio::test]
    async fn concurrent_32_writers_coalesce_and_persist_rpo_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let st = Arc::new(store::open_with_sync(path, crate::store::SyncMode::Full).unwrap());

        let mut handles = Vec::new();
        for w in 0..32usize {
            let s = Arc::clone(&st);
            handles.push(tokio::spawn(async move {
                for i in 0..4usize {
                    let mut wb = WriteBatch::with_capacity(1);
                    let k = format!("kv/gc:{w}:{i}");
                    let v = format!("val:{w}:{i}");
                    wb.put(k.as_bytes(), v.as_bytes());
                    commit_resp_batch(Arc::clone(&s), wb).await.unwrap();
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let (waves, batches) = store_stats(&st);
        assert_eq!(batches, 128);
        assert!(
            waves < batches,
            "expected wave coalescing (waves={waves}, batches={batches})"
        );
        drop(st);

        // Reopen fresh store and verify 100% of 128 keys survived durably.
        let st2 = store::open_with_sync(path, crate::store::SyncMode::Full).unwrap();
        for w in 0..32usize {
            for i in 0..4usize {
                let k = format!("kv/gc:{w}:{i}");
                let v = store::ops::get_physical(&st2, k.as_bytes())
                    .unwrap()
                    .expect("key must persist");
                assert_eq!(v, format!("val:{w}:{i}").into_bytes());
            }
        }
    }
}
