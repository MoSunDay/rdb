//! Sharded per-key latches serializing read-modify-write sequences.
//!
//! Free-function API over plain data carriers (no methods with business
//! logic): [`lock`] hands out a RAII [`KeyGuard`] for one physical root
//! key; the guard releases the key on drop.
//!
//! ASYNC: each key is a `tokio::sync::Semaphore` with one permit, so a
//! waiter parks a TASK (not an OS thread) and the guard's drop wakes the
//! next waiter FIFO. This is load-bearing: handlers hold guards across
//! `.await` points (e.g. the commit after a blocked pop), which under a
//! Condvar latch would pin tokio worker threads.
//!
//! Deadlock rule: operations touching MULTIPLE keys must sort the root
//! keys bytewise and lock them in that order (see the RENAME handler);
//! single-key operations are always safe.
//!
//! Growth: entries are never pruned -- the map grows to the number of
//! distinct latched roots (bounded by live keys, one `Arc` each). The
//! simpler-safe choice; opportunistic pruning risks a race where a waiter
//! is dropped along with the entry it is queued on.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Shard count; 256 keeps shard-mutex contention negligible.
pub const SHARDS: usize = 256;

type ShardMap = Arc<Mutex<HashMap<Vec<u8>, Arc<Semaphore>>>>;

/// Latch table: fixed shards of root-key -> semaphore maps. One permit
/// per key semaphore = at most one holder at a time. Idle entries are
/// pruned race-freely when the last guard releases under the shard mutex.
pub struct Latch {
    shards: Vec<ShardMap>,
}

impl Latch {
    pub fn new() -> Latch {
        Latch {
            shards: (0..SHARDS)
                .map(|_| Arc::new(Mutex::new(HashMap::new())))
                .collect(),
        }
    }
}

impl Default for Latch {
    fn default() -> Self {
        Latch::new()
    }
}

/// RAII holder of one latched key; dropping the permit releases the key
/// and hands the permit to the next queued waiter (semaphores are
/// FIFO-fair and wake on release). When no concurrent waiters reference
/// the semaphore, the idle map entry is removed under the shard mutex.
pub struct KeyGuard {
    permit: Option<OwnedSemaphorePermit>,
    /// Key this acquisition registered in the task-local EXEC tracking
    /// set; dropped guards unregister it. `None` for untracked (normal
    /// path) or reentrant (EXEC already holds the key) guards.
    tracked: Option<Vec<u8>>,
    /// Shard map + key for race-free idle cleanup on drop.
    cleanup: Option<(ShardMap, Vec<u8>)>,
}

impl Drop for KeyGuard {
    fn drop(&mut self) {
        if let Some(key) = self.tracked.take() {
            HELD.try_with(|held| {
                if let Some(set) = held.borrow_mut().as_mut() {
                    set.remove(&key);
                }
            })
            .ok();
        }
        let permit = self.permit.take();
        if let Some((shard_mu, key)) = self.cleanup.take() {
            let mut shard = shard_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(permit);
            if shard
                .get(&key)
                .is_some_and(|sem| Arc::strong_count(sem) == 1)
            {
                shard.remove(&key);
            }
        } else {
            drop(permit);
        }
    }
}

/// FNV-1a over the key bytes, folded into the shard range.
pub fn shard_of(key: &[u8]) -> usize {
    let mut hash: u32 = 0x811c9dc5;
    for &b in key {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x01000193);
    }
    (hash as usize) % SHARDS
}

/// Acquire (async) the latch for `key`. The shard mutex is held only for
/// the map lookup; the semaphore wait parks AFTER it is released, so a
/// blocked waiter never stalls unrelated keys in the same shard.
pub async fn lock(latch: &Latch, key: &[u8]) -> KeyGuard {
    // EXEC replay: keys already held by this task's transaction are
    // reentrant no-ops; newly touched keys are registered so a second
    // handler in the same replay also sees them as held. Outside an
    // EXEC (or without a connection scope) tracking is skipped entirely
    // -- the normal path pays only a task-local lookup.
    let shard_mu = Arc::clone(&latch.shards[shard_of(key)]);
    match tracking_mode(key) {
        Tracking::Reentrant => KeyGuard {
            permit: None,
            tracked: None,
            cleanup: None,
        },
        Tracking::Owned => {
            let mut guard = KeyGuard {
                permit: None,
                tracked: Some(key.to_vec()),
                cleanup: Some((Arc::clone(&shard_mu), key.to_vec())),
            };
            guard.permit = Some(acquire(&shard_mu, key).await);
            guard
        }
        Tracking::Untracked => KeyGuard {
            permit: Some(acquire(&shard_mu, key).await),
            tracked: None,
            cleanup: Some((shard_mu, key.to_vec())),
        },
    }
}

/// Raw semaphore acquisition shared by every tracking mode.
async fn acquire(shard_mu: &ShardMap, key: &[u8]) -> OwnedSemaphorePermit {
    loop {
        let sem = {
            let mut shard = shard_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shard
                .entry(key.to_vec())
                .or_insert_with(|| Arc::new(Semaphore::new(1)))
                .clone()
        };
        if let Ok(permit) = sem.acquire_owned().await {
            return permit;
        }
        let mut shard = shard_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shard.insert(key.to_vec(), Arc::new(Semaphore::new(1)));
    }
}

/// Opportunistic (non-awaiting) twin of [`lock`] for callers that
/// cannot park a task -- the sync background sweeps parked on the
/// blocking pool.
pub fn try_lock(latch: &Latch, key: &[u8]) -> Option<KeyGuard> {
    let shard_mu = Arc::clone(&latch.shards[shard_of(key)]);
    let sem = {
        let mut shard = shard_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shard
            .entry(key.to_vec())
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone()
    };
    let permit = match sem.try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            let mut shard = shard_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if shard.get(key).is_some_and(|s| Arc::strong_count(s) == 1) {
                shard.remove(key);
            }
            return None;
        }
    };
    match tracking_mode(key) {
        Tracking::Reentrant => {
            drop(permit);
            Some(KeyGuard {
                permit: None,
                tracked: None,
                cleanup: None,
            })
        }
        Tracking::Owned => Some(KeyGuard {
            permit: Some(permit),
            tracked: Some(key.to_vec()),
            cleanup: Some((shard_mu, key.to_vec())),
        }),
        Tracking::Untracked => Some(KeyGuard {
            permit: Some(permit),
            tracked: None,
            cleanup: Some((shard_mu, key.to_vec())),
        }),
    }
}

/// How this acquisition participates in task-local EXEC tracking.
enum Tracking {
    /// EXEC already holds the key: pure no-op guard.
    Reentrant,
    /// Register the key; drop unregisters.
    Owned,
    /// No EXEC tracking (normal single-command path).
    Untracked,
}

fn tracking_mode(key: &[u8]) -> Tracking {
    HELD.try_with(|held| {
        let mut held = held.borrow_mut();
        match held.as_mut() {
            None => Tracking::Untracked,
            Some(set) if set.contains(key) => Tracking::Reentrant,
            Some(set) => {
                set.insert(key.to_vec());
                Tracking::Owned
            }
        }
    })
    .unwrap_or(Tracking::Untracked)
}

tokio::task_local! {
    /// Keys held by the current task's EXEC replay. `None` outside a
    /// transaction; `Some(set)` between [`exec_begin`]/[`exec_end`] on a
    /// connection task. Only meaningful on the connection task itself
    /// (see [`with_conn_scope`]).
    static HELD: RefCell<Option<HashSet<Vec<u8>>>>;
}

/// Run a connection's whole lifetime inside a task-local scope so the
/// latch can recognize reentrant acquisitions during EXEC replays.
/// Costs nothing on the normal path (the set stays `None`).
pub async fn with_conn_scope<F: Future>(fut: F) -> F::Output {
    HELD.scope(RefCell::new(None), fut).await
}

/// Activate EXEC tracking with the transaction's latch keys pre-populated.
pub fn exec_begin(keys: HashSet<Vec<u8>>) {
    HELD.try_with(|held| *held.borrow_mut() = Some(keys)).ok();
}

/// Deactivate EXEC tracking (keys touched during the replay are dropped
/// with it; the outer EXEC guards release separately).
pub fn exec_end() {
    HELD.try_with(|held| *held.borrow_mut() = None).ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_of_is_stable_and_bounded() {
        assert_eq!(shard_of(b""), shard_of(b""));
        assert_eq!(shard_of(b"70/k"), shard_of(b"70/k"));
        assert_ne!(shard_of(b"70/k"), shard_of(b"70/j"));
        for k in ["a", "70/\x02\x00\x00\x00\x01k", "long root key bytes"] {
            assert!(shard_of(k.as_bytes()) < SHARDS);
        }
    }

    #[tokio::test]
    async fn same_key_serializes_different_keys_do_not() {
        let latch = Latch::new();
        {
            let _g1 = lock(&latch, b"70/k").await;
            {
                let _g2 = lock(&latch, b"71/other").await;
                // different roots: both held simultaneously without deadlock
            }
            // re-locking the SAME key here would self-deadlock; asserted
            // across tasks below instead.
        }
        // dropped guards release: a fresh lock succeeds immediately.
        let _g3 = lock(&latch, b"70/k").await;
    }

    /// A guard held ACROSS an await must not block the runtime: another
    /// task acquires a different key, then the same key once released.
    #[tokio::test]
    async fn held_across_await_does_not_stall_other_tasks() {
        let latch = Arc::new(Latch::new());
        let holder = tokio::spawn({
            let l = Arc::clone(&latch);
            async move {
                let _g = lock(&l, b"70/k").await;
                // park WITH the guard held (the commit-across-await shape)
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        // unrelated key: immediate even while 70/k is held.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let _other = lock(&latch, b"71/x").await;
        })
        .await
        .expect("different key must not wait on 70/k");
        holder.await.unwrap();
        // after release the same key is lockable again.
        tokio::time::timeout(std::time::Duration::from_secs(2), lock(&latch, b"70/k"))
            .await
            .expect("release must wake the next waiter");
    }

    #[tokio::test]
    async fn mutual_exclusion_across_tasks() {
        let latch = Arc::new(Latch::new());
        let counter = Arc::new(Mutex::new(0usize));
        let inside = Arc::new(Mutex::new(0usize));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let (l, c, i) = (
                Arc::clone(&latch),
                Arc::clone(&counter),
                Arc::clone(&inside),
            );
            handles.push(tokio::spawn(async move {
                for _ in 0..200 {
                    let _g = lock(&l, b"70/hot").await;
                    {
                        let mut seen = i.lock().unwrap();
                        *seen += 1;
                        assert_eq!(*seen, 1, "two tasks inside the latch");
                    }
                    *c.lock().unwrap() += 1;
                    {
                        let mut seen = i.lock().unwrap();
                        *seen -= 1;
                    }
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(*counter.lock().unwrap(), 8 * 200);
    }

    #[tokio::test]
    async fn reentrant_lock_is_noop_inside_exec_scope() {
        let latch = Latch::new();
        with_conn_scope(async {
            // simulate an EXEC holding the key
            let mut set = HashSet::new();
            set.insert(b"70/k".to_vec());
            exec_begin(set);
            {
                let _outer = lock(&latch, b"70/k").await;
                // reentrant acquisition while "held": returns immediately
                // even though the outer permit is (pretend) held elsewhere.
                let _inner = lock(&latch, b"70/k").await;
                // a second distinct key acquires for real and is tracked
                let _new = lock(&latch, b"70/z").await;
            }
            exec_end();
            // after exec_end tracking is off; a plain lock must contend
            // normally again (acquire works fine).
            let _plain = lock(&latch, b"70/k").await;
        })
        .await;
    }

    #[tokio::test]
    async fn tracked_keys_unregister_on_drop() {
        let latch = Latch::new();
        with_conn_scope(async {
            exec_begin(HashSet::new());
            {
                let _g = lock(&latch, b"70/t").await; // Owned: tracked
            }
            // guard dropped: re-locking must be a REAL acquisition now,
            // otherwise this would deadlock against the just-dropped one
            // -- instead it succeeds and we can hold both sequentially.
            let _again = lock(&latch, b"70/t").await;
            exec_end();
        })
        .await;
    }

    #[test]
    fn untracked_outside_scope_is_plain() {
        // no scope: tracking_mode must not panic and stays untracked.
        assert!(matches!(tracking_mode(b"x"), Tracking::Untracked));
    }

    #[tokio::test]
    async fn idle_latch_entries_are_reclaimed_on_drop() {
        let latch = Latch::new();
        for i in 0..500u32 {
            let key = format!("70/tmp-{i}");
            let _g = lock(&latch, key.as_bytes()).await;
        }
        let total: usize = latch.shards.iter().map(|s| s.lock().unwrap().len()).sum();
        assert_eq!(total, 0, "idle latch entries must be reclaimed after drop");
    }
}
