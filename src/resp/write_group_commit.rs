//! Cross-connection RESP write Group-Commit coordinator with ORkv Aether ELR
//! and sub-millisecond `Condvar` hrtimer coalescing (`15-2` / `17-2`).
//!
//! Runs a persistent per-burst Leader loop on a single blocking worker thread
//! (zero per-wave `spawn_blocking` hops, zero tokio 1ms timer-wheel rounding):
//! - `c=1`: `0µs` wait, immediate `stage_batch_elr -> wait_staged_durable`.
//! - `c >= 2`: microsecond-precision `Condvar::wait_timeout(220µs)` woken in
//!   ~5µs once `pending.len() >= target_wave`, collapsing all concurrent writers
//!   into ONE atomic `LsmWriteBatch` + ONE strict `fdatasync` (`RPO=0`).
//! - Keeps ORkv `staged_waiters == 1` so ORkv's internal Stage-B coalescer adds
//!   `0µs` extra wait.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::store::batch::WriteBatch;
use crate::store::ops;
use crate::store::rocksdb::Store;
#[cfg(feature = "backend-orkv")]
use crate::store::rocksdb::SyncMode;

const MAX_WAVE_BATCHES: usize = 256;
const MAX_WAVE_BYTES: usize = 8 * 1024 * 1024;
const COALESCE_BUDGET: Duration = Duration::from_micros(220);
const BURST_LINGER: Duration = Duration::from_micros(250);
const IDLE_DECAY_US: u64 = 15_000;

#[inline]
fn mono_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

enum PendingWork {
    Batch(WriteBatch),
    #[cfg(feature = "backend-orkv")]
    Staged(orkv_lsm::write::StagedWrite),
}

struct PendingRespWrite {
    work: PendingWork,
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
    cv: Condvar,
    waves_total: AtomicU64,
    batches_total: AtomicU64,
    inflight_writers: AtomicUsize,
    last_wave_len: AtomicUsize,
    last_wave_at_us: AtomicU64,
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

#[inline]
fn target_wave_len(c: &RespGroupCommitter) -> usize {
    let active = c.inflight_writers.load(Ordering::Acquire);
    let now = mono_us();
    let last_at = c.last_wave_at_us.load(Ordering::Acquire);
    let prev = if active <= 1 && now.saturating_sub(last_at) > IDLE_DECAY_US {
        c.last_wave_len.store(1, Ordering::Release);
        1
    } else {
        c.last_wave_len.load(Ordering::Acquire)
    };
    active.max(prev).min(MAX_WAVE_BATCHES)
}

/// Commit a RESP `WriteBatch` through cross-connection Leader-Follower Group Commit.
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
    let batch_bytes = batch.size_in_bytes();
    enqueue_work(store, committer, PendingWork::Batch(batch), batch_bytes).await
}

/// 2-Stage Aether ELR commit (`19-3`): executes Stage A (WAL pwrite + MemTable apply, ~5µs)
/// while holding `guard`, drops `guard` IMMEDIATELY, and awaits strict `fdatasync` (`RPO=0`)
/// in the shared Leader-Follower wave so concurrent same-key writers share ONE `fdatasync`.
pub async fn commit_resp_batch_elr<G>(
    store: Arc<Store>,
    batch: WriteBatch,
    guard: G,
) -> Result<(), String> {
    if batch.is_empty() {
        drop(guard);
        return Ok(());
    }
    #[cfg(feature = "backend-orkv")]
    #[allow(irrefutable_let_patterns)]
    if let Store::Orkv(orkv) = &*store {
        if crate::store::orkv_store::supports_elr(orkv) {
            let batch_bytes = batch.size_in_bytes();
            let staged = crate::store::orkv_store::stage_batch_elr(orkv, batch)?;
            drop(guard);
            let Some(sw) = staged else {
                return Ok(());
            };
            let committer = crate::store::orkv_store::resp_group_committer(orkv);
            return enqueue_work(store, committer, PendingWork::Staged(sw), batch_bytes).await;
        }
    }
    let res = commit_resp_batch(store, batch).await;
    drop(guard);
    res
}

async fn enqueue_work(
    store: Arc<Store>,
    committer: Arc<RespGroupCommitter>,
    work: PendingWork,
    batch_bytes: usize,
) -> Result<(), String> {
    let (tx, rx) = oneshot::channel();
    let active_now = committer.inflight_writers.fetch_add(1, Ordering::AcqRel) + 1;
    let target = active_now
        .max(committer.last_wave_len.load(Ordering::Acquire))
        .min(MAX_WAVE_BATCHES);
    let become_leader = {
        let mut st = committer
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.pending_bytes += batch_bytes;
        st.pending.push(PendingRespWrite { work, tx });
        let cur_len = st.pending.len();
        let cur_bytes = st.pending_bytes;
        if !st.flushing {
            st.flushing = true;
            true
        } else {
            if cur_len == 1
                || cur_len >= target
                || cur_len >= MAX_WAVE_BATCHES
                || cur_bytes >= MAX_WAVE_BYTES
            {
                committer.cv.notify_one();
            }
            false
        }
    };
    if become_leader {
        let store_weak = Arc::downgrade(&store);
        let comm_bg = Arc::clone(&committer);
        tokio::task::spawn_blocking(move || run_flush_loop_blocking(store_weak, comm_bg));
    }
    let out = rx
        .await
        .map_err(|_| "resp group commit wave cancelled".to_string())?;
    committer.inflight_writers.fetch_sub(1, Ordering::AcqRel);
    out
}

fn reply_all(waiters: Vec<oneshot::Sender<Result<(), String>>>, res: Result<(), String>) {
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

struct FlushGuard {
    committer: Arc<RespGroupCommitter>,
    active: bool,
}

impl Drop for FlushGuard {
    fn drop(&mut self) {
        if self.active {
            let mut st = self
                .committer
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.flushing = false;
            st.pending_bytes = 0;
            for item in std::mem::take(&mut st.pending) {
                let _ = item.tx.send(Err("resp group commit leader stopped".to_string()));
            }
        }
    }
}

#[cfg(feature = "backend-orkv")]
fn flush_mixed_wave(
    store: &Store,
    merged: Option<WriteBatch>,
    mut staged: Option<orkv_lsm::write::StagedWrite>,
) -> Result<(), String> {
    #[allow(irrefutable_let_patterns)]
    if let Store::Orkv(orkv) = store {
        if crate::store::orkv_store::supports_elr(orkv) {
            if let Some(wb) = merged {
                if let Some(sw) = crate::store::orkv_store::stage_batch_elr(orkv, wb)? {
                    staged = Some(match staged {
                        None => sw,
                        Some(mut m) => {
                            if sw.base_seq < m.base_seq { m.base_seq = sw.base_seq; }
                            if sw.commit_seq > m.commit_seq { m.commit_seq = sw.commit_seq; }
                            if sw.wal_lsn > m.wal_lsn { m.wal_lsn = sw.wal_lsn; }
                            m.need_flush |= sw.need_flush;
                            m
                        }
                    });
                }
            }
            return match staged {
                Some(sw) => crate::store::orkv_store::wait_staged_durable(orkv, sw),
                None => Ok(()),
            };
        }
    }
    match merged {
        Some(wb) => ops::batch_write(store, wb),
        None => Ok(()),
    }
}

#[cfg(not(feature = "backend-orkv"))]
fn flush_one_wave(store: &Store, merged: WriteBatch) -> Result<(), String> {
    ops::batch_write(store, merged)
}

fn run_flush_loop_blocking(store_weak: Weak<Store>, committer: Arc<RespGroupCommitter>) {
    let mut fg = FlushGuard {
        committer: Arc::clone(&committer),
        active: true,
    };

    loop {
        let wave = {
            let mut st = committer
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            // If queue is empty right after a multi-client wave, linger briefly on hrtimer
            // Condvar (woken in ~5us when the first peer of the next round arrives) so we
            // avoid spawning a brand-new blocking task per wave.
            if st.pending.is_empty() {
                if committer.last_wave_len.load(Ordering::Acquire) > 1
                    && store_weak.strong_count() > 0
                {
                    let (g, _) = committer
                        .cv
                        .wait_timeout(st, BURST_LINGER)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = g;
                }
                if st.pending.is_empty() {
                    st.flushing = false;
                    fg.active = false;
                    return;
                }
            }

            // Sub-millisecond hrtimer coalescing for concurrent bursts (`c=1` skips with 0us wait).
            let target = target_wave_len(&committer);
            if target > 1
                && st.pending.len() < target
                && st.pending.len() < MAX_WAVE_BATCHES
                && st.pending_bytes < MAX_WAVE_BYTES
            {
                let deadline = Instant::now() + COALESCE_BUDGET;
                loop {
                    let cur_target = target_wave_len(&committer);
                    if st.pending.len() >= cur_target
                        || st.pending.len() >= MAX_WAVE_BATCHES
                        || st.pending_bytes >= MAX_WAVE_BYTES
                    {
                        break;
                    }
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (g, to) = committer
                        .cv
                        .wait_timeout(st, rem)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = g;
                    if to.timed_out() {
                        break;
                    }
                }
            }

            st.pending_bytes = 0;
            std::mem::take(&mut st.pending)
        };

        let wave_len = wave.len();
        let mut waiters = Vec::with_capacity(wave_len);
        let mut batches: Vec<WriteBatch> = Vec::new();
        #[cfg(feature = "backend-orkv")]
        let mut staged_merged: Option<orkv_lsm::write::StagedWrite> = None;
        for item in wave {
            waiters.push(item.tx);
            match item.work {
                PendingWork::Batch(wb) => batches.push(wb),
                #[cfg(feature = "backend-orkv")]
                PendingWork::Staged(sw) => {
                    staged_merged = Some(match staged_merged {
                        None => sw,
                        Some(mut m) => {
                            if sw.base_seq < m.base_seq { m.base_seq = sw.base_seq; }
                            if sw.commit_seq > m.commit_seq { m.commit_seq = sw.commit_seq; }
                            if sw.wal_lsn > m.wal_lsn { m.wal_lsn = sw.wal_lsn; }
                            m.need_flush |= sw.need_flush;
                            m
                        }
                    });
                }
            }
        }

        let Some(store) = store_weak.upgrade() else {
            reply_all(waiters, Err("store closed".to_string()));
            continue;
        };

        let merged_batch = if batches.is_empty() {
            None
        } else if batches.len() == 1 {
            batches.pop()
        } else {
            let total_ops: usize = batches.iter().map(WriteBatch::len).sum();
            let mut m = WriteBatch::with_capacity(total_ops);
            for b in batches {
                m.extend_batch(b);
            }
            Some(m)
        };
        #[cfg(feature = "backend-orkv")]
        let res = flush_mixed_wave(&store, merged_batch, staged_merged);
        #[cfg(not(feature = "backend-orkv"))]
        let res = match merged_batch {
            Some(m) => flush_one_wave(&store, m),
            None => Ok(()),
        };
        // Drop Arc<Store> BEFORE waking waiters so immediate drop+reopen never sees LOCK held.
        drop(store);

        let cur_inflight = committer.inflight_writers.load(Ordering::Acquire);
        let prev = committer.last_wave_len.load(Ordering::Acquire);
        let peak = wave_len.max(cur_inflight).min(MAX_WAVE_BATCHES);
        let next_est = if peak >= prev {
            peak
        } else if wave_len <= 1 && cur_inflight == 0 {
            1
        } else {
            prev.saturating_sub(1).max(peak).max(1)
        };
        committer.last_wave_len.store(next_est, Ordering::Release);
        committer.last_wave_at_us.store(mono_us(), Ordering::Release);
        committer.waves_total.fetch_add(1, Ordering::Relaxed);
        committer
            .batches_total
            .fetch_add(wave_len as u64, Ordering::Relaxed);
        reply_all(waiters, res);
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
