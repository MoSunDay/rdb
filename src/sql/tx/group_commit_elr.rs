//! Double-buffered pipelined SQL Aether ELR Stage-B durability hub (`17-5`).
//!
//! Stage A (`stage_batch_elr`, ~5us) runs synchronously under striped row/commit
//! latches and immediately enqueues into this hub before dropping latches.
//! The single persistent blocking flusher thread uses:
//! - `0us` wait for single-writer (`c=1`) and autocommit (`active_snaps == 0`)
//!   workloads (preserving `13.4k` c16 / `20.5k` c32 / `37.8k` c64 MySQL write);
//! - 45us inter-arrival idle-gap coalescing (320us cap, `target = snaps - in_wave`)
//!   for concurrent explicit transactions (`BEGIN..COMMIT`) so all active peers
//!   share ONE `fdatasync` wave and batch-advance `Oracle` visibility under one lock.

#[cfg(feature = "backend-orkv")]
use std::collections::HashMap;
#[cfg(feature = "backend-orkv")]
use std::path::PathBuf;
#[cfg(feature = "backend-orkv")]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "backend-orkv")]
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
#[cfg(feature = "backend-orkv")]
use std::time::{Duration, Instant};

#[cfg(feature = "backend-orkv")]
use orkv_lsm::write::StagedWrite;
#[cfg(feature = "backend-orkv")]
use tokio::sync::oneshot;

#[cfg(feature = "backend-orkv")]
use crate::sql::tx::ts::Oracle;
#[cfg(feature = "backend-orkv")]
use crate::store::{self, Store};

#[cfg(feature = "backend-orkv")]
const IDLE_GAP: Duration = Duration::from_micros(80);
#[cfg(feature = "backend-orkv")]
const IDLE_GAP_HIGH: Duration = Duration::from_micros(90);
#[cfg(feature = "backend-orkv")]
const COALESCE_CAP: Duration = Duration::from_micros(420);
#[cfg(feature = "backend-orkv")]
const COALESCE_CAP_HIGH: Duration = Duration::from_micros(700);
#[cfg(feature = "backend-orkv")]
const IDLE_EXIT: Duration = Duration::from_secs(30);
#[cfg(feature = "backend-orkv")]
const MAX_WAVE: usize = 512;

#[cfg(feature = "backend-orkv")]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StoreKey {
    store_ptr: usize,
    db_path: PathBuf,
}

#[cfg(feature = "backend-orkv")]
struct Waiter {
    staged: StagedWrite,
    horizon: Option<(Arc<Oracle>, u64)>,
    tx: oneshot::Sender<Result<usize, String>>,
}

#[cfg(feature = "backend-orkv")]
struct HubState {
    worker_alive: bool,
    pending: Vec<Waiter>,
    last_oracle: Option<Weak<Oracle>>,
}

#[cfg(feature = "backend-orkv")]
struct SqlElrHub {
    store: Weak<Store>,
    in_elr_wave: AtomicUsize,
    active_hint: AtomicUsize,
    mu: Mutex<HubState>,
    cv: Condvar,
}

#[cfg(feature = "backend-orkv")]
impl SqlElrHub {
    #[inline]
    fn explicit_target(&self, st: &HubState) -> usize {
        let snaps = st
            .last_oracle
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or(0, |o| o.active_snapshot_count());
        let hinted = self.active_hint.load(Ordering::Relaxed);
        let conc = snaps.max(hinted);
        if conc <= 1 {
            return 1;
        }
        let in_wave = self.in_elr_wave.load(Ordering::Relaxed);
        conc.saturating_sub(in_wave).clamp(1, MAX_WAVE)
    }
}

/// No-op RAII guard retained for API parity with `write_apply.rs`.
#[cfg(feature = "backend-orkv")]
pub struct AutocommitElrGuard;

#[cfg(feature = "backend-orkv")]
#[inline]
pub fn enter_autocommit_elr(_store: &Arc<Store>) -> AutocommitElrGuard {
    AutocommitElrGuard
}

#[cfg(feature = "backend-orkv")]
fn release_horizons(wave: &mut [Waiter]) {
    let mut first_oracle: Option<Arc<Oracle>> = None;
    let mut batch: Vec<u64> = Vec::with_capacity(wave.len());
    for w in wave.iter_mut() {
        let Some((orc, ts)) = w.horizon.take() else {
            continue;
        };
        match &first_oracle {
            None => {
                first_oracle = Some(orc);
                batch.push(ts);
            }
            Some(existing) if Arc::ptr_eq(existing, &orc) => batch.push(ts),
            Some(_) => orc.finish_commit_raw(ts),
        }
    }
    if let Some(orc) = first_oracle {
        orc.finish_commit_batch_raw(&batch);
    }
}

#[cfg(feature = "backend-orkv")]
struct WorkerGuard {
    hub: Arc<SqlElrHub>,
}

#[cfg(feature = "backend-orkv")]
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.hub.in_elr_wave.store(0, Ordering::Relaxed);
        let mut drained = {
            let mut st = self.hub.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.worker_alive = false;
            std::mem::take(&mut st.pending)
        };
        release_horizons(&mut drained);
        for w in drained {
            let _ = w.tx.send(Err("sql elr worker exited unexpectedly".into()));
        }
    }
}

#[cfg(feature = "backend-orkv")]
fn hubs() -> &'static Mutex<HashMap<StoreKey, Arc<SqlElrHub>>> {
    static HUBS: OnceLock<Mutex<HashMap<StoreKey, Arc<SqlElrHub>>>> = OnceLock::new();
    HUBS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(feature = "backend-orkv")]
fn hub_for(store: &Arc<Store>) -> Arc<SqlElrHub> {
    let key = StoreKey {
        store_ptr: Arc::as_ptr(store) as usize,
        db_path: store::db_path(store).to_path_buf(),
    };
    let mut map = hubs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = map.get(&key) {
        if existing.store.strong_count() > 0 {
            return Arc::clone(existing);
        }
    }
    map.retain(|_, h| h.store.strong_count() > 0);
    let hub = Arc::new(SqlElrHub {
        store: Arc::downgrade(store),
        in_elr_wave: AtomicUsize::new(0),
        active_hint: AtomicUsize::new(0),
        mu: Mutex::new(HubState {
            worker_alive: false,
            pending: Vec::with_capacity(64),
            last_oracle: None,
        }),
        cv: Condvar::new(),
    });
    map.insert(key, Arc::clone(&hub));
    hub
}

#[cfg(feature = "backend-orkv")]
fn run_elr_flusher(hub: Arc<SqlElrHub>) {
    let _guard = WorkerGuard { hub: Arc::clone(&hub) };
    loop {
        let mut wave: Vec<Waiter> = {
            let mut st = hub.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while st.pending.is_empty() {
                if hub.store.strong_count() == 0 {
                    st.worker_alive = false;
                    return;
                }
                let (next_st, timeout) = hub
                    .cv
                    .wait_timeout(st, IDLE_EXIT)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st = next_st;
                if timeout.timed_out() && st.pending.is_empty() {
                    st.worker_alive = false;
                    return;
                }
            }
            let target = hub.explicit_target(&st);
            if target > 1 && st.pending.len() < target {
                let (cap, gap) = if target >= 32 {
                    (COALESCE_CAP_HIGH, IDLE_GAP_HIGH)
                } else {
                    (COALESCE_CAP, IDLE_GAP)
                };
                let hard_deadline = Instant::now() + cap;
                loop {
                    let cur_len = st.pending.len();
                    let cur_target = hub.explicit_target(&st);
                    if cur_len >= cur_target {
                        break;
                    }
                    let rem = hard_deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let (next_st, timeout) = hub
                        .cv
                        .wait_timeout(st, rem.min(gap))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = next_st;
                    if timeout.timed_out() && st.pending.len() == cur_len {
                        break;
                    }
                }
            }
            let take = st.pending.len().min(MAX_WAVE);
            let drained: Vec<Waiter> = st.pending.drain(..take).collect();
            hub.in_elr_wave.store(drained.len(), Ordering::Relaxed);
            drained
        };

        let wave_len = wave.len();
        let mut merged = wave[0].staged;
        for w in &wave[1..] {
            if w.staged.base_seq < merged.base_seq {
                merged.base_seq = w.staged.base_seq;
            }
            if w.staged.commit_seq > merged.commit_seq {
                merged.commit_seq = w.staged.commit_seq;
            }
            if w.staged.wal_lsn > merged.wal_lsn {
                merged.wal_lsn = w.staged.wal_lsn;
            }
            merged.need_flush |= w.staged.need_flush;
        }

        let res = if let Some(store_arc) = hub.store.upgrade() {
            #[allow(irrefutable_let_patterns)]
            let r = if let Store::Orkv(orkv) = &*store_arc {
                crate::store::orkv_store::wait_staged_durable(orkv, merged)
            } else {
                Ok(())
            };
            drop(store_arc);
            r
        } else {
            Err("store closed before ELR flush".into())
        };

        release_horizons(&mut wave);
        hub.in_elr_wave.store(0, Ordering::Relaxed);

        match res {
            Ok(()) => {
                for w in wave {
                    let _ = w.tx.send(Ok(wave_len));
                }
            }
            Err(e) => {
                for w in wave {
                    let _ = w.tx.send(Err(e.clone()));
                }
            }
        }
    }
}

/// Synchronously enqueue into the ELR flusher immediately after `stage_batch_elr` (`17-5`).
#[cfg(feature = "backend-orkv")]
pub fn enqueue_elr_with_horizon(
    store: &Arc<Store>,
    staged: StagedWrite,
    oracle: Arc<Oracle>,
    start_ts: u64,
) -> oneshot::Receiver<Result<usize, String>> {
    enqueue_inner(store, staged, Some((oracle, start_ts)))
}

#[cfg(feature = "backend-orkv")]
pub async fn wait_elr_durable(
    store: Arc<Store>,
    staged: StagedWrite,
) -> Result<usize, String> {
    let rx = enqueue_inner(&store, staged, None);
    drop(store);
    rx.await.map_err(|_| "sql elr waiter cancelled".to_string())?
}

/// Per-store RAII scope tracking concurrent 2PC operations on THIS store (`21-1`).
/// Guarantees `active_hint == 1` (`0us` wait) for `c=1` even when multiple nodes
/// share one process, and coalesces all concurrent peers on THIS store when `c > 1`.
#[cfg(feature = "backend-orkv")]
pub struct StoreElrScope {
    hub: Arc<SqlElrHub>,
}

#[cfg(feature = "backend-orkv")]
impl Drop for StoreElrScope {
    fn drop(&mut self) {
        self.hub.active_hint.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(feature = "backend-orkv")]
pub fn enter_store_elr_scope(store: &Arc<Store>) -> StoreElrScope {
    let hub = hub_for(store);
    hub.active_hint.fetch_add(1, Ordering::Relaxed);
    StoreElrScope { hub }
}

#[cfg(feature = "backend-orkv")]
pub async fn wait_elr_durable_with_horizon(
    store: Arc<Store>,
    staged: StagedWrite,
    oracle: Arc<Oracle>,
    start_ts: u64,
) -> Result<usize, String> {
    let rx = enqueue_inner(&store, staged, Some((oracle, start_ts)));
    drop(store);
    rx.await.map_err(|_| "sql elr waiter cancelled".to_string())?
}

#[cfg(feature = "backend-orkv")]
fn enqueue_inner(
    store: &Arc<Store>,
    staged: StagedWrite,
    horizon: Option<(Arc<Oracle>, u64)>,
) -> oneshot::Receiver<Result<usize, String>> {
    let hub = hub_for(store);
    let (tx, rx) = oneshot::channel();
    let spawn_worker = {
        let mut st = hub.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((ref orc, _)) = horizon {
            st.last_oracle = Some(Arc::downgrade(orc));
        }
        st.pending.push(Waiter { staged, horizon, tx });
        let need_spawn = !st.worker_alive;
        if need_spawn {
            st.worker_alive = true;
        }
        hub.cv.notify_one();
        need_spawn
    };
    if spawn_worker {
        let hub_bg = Arc::clone(&hub);
        let _ = std::thread::Builder::new()
            .name("rdb-sql-elr".into())
            .spawn(move || run_elr_flusher(hub_bg));
    }
    rx
}
