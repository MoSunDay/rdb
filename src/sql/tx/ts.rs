//! Timestamp oracle for the MVCC version chains.
//!
//! Every SQL write batch stamps its row versions with a timestamp from
//! this oracle; readers pick, per primary key, the newest version with
//! `commit_ts <= read_ts` (snapshot reads). M1 hands out timestamps
//! from one node-local atomic counter; M3 swaps the allocation for
//! raft-authorized cluster-global blocks behind the same interface (see
//! [`global`]): once `enable_cluster` has installed a [`ClusterTs`]
//! core AND the topology reports `cluster_ready`, `alloc/alloc_n/now`
//! delegate to it; until then (and on every non-cluster node) the
//! exact M1 local-atomic behavior is kept. Mode switches are monotonic
//! in both directions: local grants are mirrored into the cluster's
//! `global_hi` and cluster grants bump the local counter.
//!
//! The oracle also tracks the set of live snapshot timestamps (M2:
//! explicit BEGIN..COMMIT sessions) so version GC knows the oldest
//! timestamp still readable (`watermark`).

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};

use super::commit_latch::{self, CommitLatchTable};
use super::global::ClusterTs;

/// Timestamp oracle + live-snapshot registry.
pub struct Oracle {
    next: AtomicU64,
    /// ts -> number of open snapshots at that ts (two BEGINs without an
    /// intervening write share one ts; refcounting keeps the watermark
    /// pinned until the LAST holder finishes).
    snaps: Mutex<BTreeMap<u64, u32>>,
    /// M3 cluster core, installed once by main after raft + topology
    /// exist (composition, no Arc cycles: `ClusterTs` holds narrow deps,
    /// never the `Shared`).
    cluster: OnceLock<Arc<ClusterTs>>,
    /// Sharded per-key commit latch table (02-1): disjoint row/unique-key
    /// writes commit concurrently while conflicting keys serialize deterministically.
    commit_latches: CommitLatchTable,
    /// Active in-flight local commit start timestamps (refcounted) so `now()`
    /// never advances past an uncommitted RocksDB batch write.
    in_flight: Mutex<BTreeMap<u64, u32>>,
    /// Lock-free fast check: 0 when no local batch write is in flight.
    in_flight_count: AtomicUsize,
    /// Highest timestamp guaranteed durable in RocksDB for all ts <= committed_hi.
    committed_hi: AtomicU64,
    /// Wakes commits that finished out-of-order once `committed_hi` advances past their `end_ts`.
    horizon_notify: tokio::sync::Notify,
    /// Shared 16-shard LRU SQL AST cache (T09), scoped to one `Shared` instance.
    ast_cache: crate::sql::parse::ast_cache::AstCache,
    group_commit: std::sync::Arc<super::group_commit::SqlGroupCommitter>,
    /// Lock-free count of active registered snapshots.
    active_snaps: AtomicUsize,
    /// Striped row-intent table for hotspot UPDATE serialization (`15-1`).
    row_intents: std::sync::Arc<super::row_intent::RowIntentTable>,
    /// Monotonic integer PK high-water mark per freshly-created table (`15-1`).
    monotone_pk_hwm: Mutex<std::collections::HashMap<u32, i64>>,
    /// Durable deferred-cleanup markers (`0x1C` namespace): tables whose `0x1D`
    /// shadow cache was range-invalidated and non-unique secondary indexes with
    /// pending lazy cleanup (`15-1`). Lock-free `has_any` fast path = 1ns when empty.
    deferred_loaded: AtomicBool,
    deferred_has_any: AtomicBool,
    invalidated_shadows: Mutex<HashSet<u32>>,
    dirty_indexes: Mutex<HashSet<(u32, u32)>>,
}

/// RAII handle that releases an in-flight commit timestamp on drop and advances
/// the safe read horizon (`committed_hi`).
pub struct CommitHorizonGuard<'a> {
    oracle: &'a Oracle,
    start_ts: u64,
    end_ts: u64,
    finished: bool,
}

impl CommitHorizonGuard<'_> {
    /// Release this commit's in-flight pin immediately and return its `end_ts`.
    pub fn finish_now(&mut self) -> u64 {
        if !self.finished {
            self.finished = true;
            self.oracle.finish_commit(self.start_ts);
        }
        self.end_ts
    }

    /// Release this commit's in-flight pin and wait until the oracle's safe
    /// read horizon reaches `end_ts`, guaranteeing strict linearizability
    /// (read-your-own-writes across all connections) once the caller replies OK.
    /// Callers MUST drop stripe commit latches before awaiting this method.
    pub async fn finish_and_await_visible(mut self) {
        let target = self.finish_now();
        self.oracle.await_visible(target).await;
    }
}

impl Drop for CommitHorizonGuard<'_> {
    fn drop(&mut self) {
        self.finish_now();
    }
}

impl Default for Oracle {
    fn default() -> Self {
        Self::new()
    }
}

impl Oracle {
    pub fn new() -> Oracle {
        Oracle {
            next: AtomicU64::new(1),
            snaps: Mutex::new(BTreeMap::new()),
            cluster: OnceLock::new(),
            commit_latches: commit_latch::new_table(),
            in_flight: Mutex::new(BTreeMap::new()),
            in_flight_count: AtomicUsize::new(0),
            committed_hi: AtomicU64::new(0),
            horizon_notify: tokio::sync::Notify::new(),
            ast_cache: crate::sql::parse::ast_cache::AstCache::default(),
            group_commit: std::sync::Arc::new(super::group_commit::new_group_committer()),
            active_snaps: AtomicUsize::new(0),
            row_intents: std::sync::Arc::new(super::row_intent::RowIntentTable::new()),
            monotone_pk_hwm: Mutex::new(std::collections::HashMap::new()),
            deferred_loaded: AtomicBool::new(false),
            deferred_has_any: AtomicBool::new(false),
            invalidated_shadows: Mutex::new(HashSet::new()),
            dirty_indexes: Mutex::new(HashSet::new()),
        }
    }

    /// Shared sharded LRU SQL AST cache scoped to this `Shared` instance.
    pub fn ast_cache(&self) -> &crate::sql::parse::ast_cache::AstCache {
        &self.ast_cache
    }

    /// Shared Leader-Follower SQL group committer (`13-1`).
    pub fn group_committer(&self) -> std::sync::Arc<super::group_commit::SqlGroupCommitter> {
        std::sync::Arc::clone(&self.group_commit)
    }

    /// Shared hotspot row-intent table (`15-1`).
    pub fn row_intents(&self) -> &std::sync::Arc<super::row_intent::RowIntentTable> {
        &self.row_intents
    }

    /// Seed a newly created empty table with monotonic integer PK HWM = 0 (`15-1`).
    pub fn seed_monotone_pk(&self, table_id: u32) {
        self.monotone_pk_hwm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(table_id, 0);
    }

    /// Disable the monotonic PK fast check for `table_id` (called by general writes/DDL).
    pub fn invalidate_monotone_pk(&self, table_id: u32) {
        self.monotone_pk_hwm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&table_id);
    }

    /// Durable marker key indicating `0x1D` latest-row shadow cache for `table_id` was
    /// range-invalidated by a bulk delete (`0x1C || 0x01 || table_id_be`).
    pub fn shadow_inv_marker_key(table_id: u32) -> Vec<u8> {
        let mut k = Vec::with_capacity(6);
        k.push(crate::storage_port::keyspace::NAMESPACE_SQL_META);
        k.push(0x01);
        k.extend_from_slice(&table_id.to_be_bytes());
        k
    }

    /// Durable marker key indicating non-unique secondary index `(table_id, col_pos)`
    /// has pending lazy deletes (`0x1C || 0x02 || table_id_be || col_pos_be`).
    pub fn dirty_idx_marker_key(table_id: u32, col_pos: u32) -> Vec<u8> {
        let mut k = Vec::with_capacity(10);
        k.push(crate::storage_port::keyspace::NAMESPACE_SQL_META);
        k.push(0x02);
        k.extend_from_slice(&table_id.to_be_bytes());
        k.extend_from_slice(&col_pos.to_be_bytes());
        k
    }

    /// Lazily load any persisted `0x1C` deferred markers once per `Oracle` lifetime.
    fn ensure_deferred_loaded(&self, store: &crate::store::Store) {
        if self.deferred_loaded.load(Ordering::Acquire) {
            return;
        }
        let mut sh = self
            .invalidated_shadows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut di = self
            .dirty_indexes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.deferred_loaded.load(Ordering::Acquire) {
            return;
        }
        let pfx = [crate::storage_port::keyspace::NAMESPACE_SQL_META];
        let mut any = !sh.is_empty() || !di.is_empty();
        let _ = crate::store::ops::for_each_prefix(store, &[pfx.to_vec()], &mut |k, _| {
            if k.len() == 6 && k[0] == pfx[0] && k[1] == 0x01 {
                if let Ok(b) = k[2..6].try_into() {
                    sh.insert(u32::from_be_bytes(b));
                    any = true;
                }
            } else if k.len() == 10 && k[0] == pfx[0] && k[1] == 0x02 {
                if let (Ok(tb), Ok(cb)) = (k[2..6].try_into(), k[6..10].try_into()) {
                    di.insert((u32::from_be_bytes(tb), u32::from_be_bytes(cb)));
                    any = true;
                }
            }
            true
        });
        if any {
            self.deferred_has_any.store(true, Ordering::Release);
        }
        self.deferred_loaded.store(true, Ordering::Release);
    }

    pub fn mark_shadow_invalidated(&self, table_id: u32) {
        self.invalidated_shadows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(table_id);
        self.deferred_has_any.store(true, Ordering::Release);
    }

    pub fn mark_index_dirty(&self, table_id: u32, col_pos: u32) {
        self.dirty_indexes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((table_id, col_pos));
        self.deferred_has_any.store(true, Ordering::Release);
    }

    #[inline]
    pub fn is_shadow_invalidated(&self, store: &crate::store::Store, table_id: u32) -> bool {
        if !self.deferred_loaded.load(Ordering::Acquire) {
            self.ensure_deferred_loaded(store);
        }
        if !self.deferred_has_any.load(Ordering::Acquire) {
            return false;
        }
        self.invalidated_shadows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&table_id)
    }

    #[inline]
    pub fn is_index_dirty(&self, store: &crate::store::Store, table_id: u32, col_pos: u32) -> bool {
        if !self.deferred_loaded.load(Ordering::Acquire) {
            self.ensure_deferred_loaded(store);
        }
        if !self.deferred_has_any.load(Ordering::Acquire) {
            return false;
        }
        self.dirty_indexes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&(table_id, col_pos))
    }

    #[inline]
    pub fn has_dirty_index_on_table(&self, store: &crate::store::Store, table_id: u32) -> bool {
        if !self.deferred_loaded.load(Ordering::Acquire) {
            self.ensure_deferred_loaded(store);
        }
        if !self.deferred_has_any.load(Ordering::Acquire) {
            return false;
        }
        self.dirty_indexes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(t, _)| *t == table_id)
    }

    /// Atomically claim `[first_id..=last_id]` if `table_id` is tracked and
    /// `first_id > prev_hwm`. Returns `true` iff disk duplicate check can be skipped safely.
    pub fn try_claim_monotone_pk_range(&self, table_id: u32, first_id: i64, last_id: i64) -> bool {
        let mut map = self
            .monotone_pk_hwm
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(hwm) = map.get_mut(&table_id) else {
            return false;
        };
        if first_id > *hwm && last_id >= first_id {
            *hwm = last_id;
            true
        } else {
            false
        }
    }

    /// Unbounded allocated timestamp (O(1) atomic read for clean-snapshot conflict bypass).
    pub fn raw_now_ts(&self) -> u64 {
        self.raw_now()
    }

    /// Start a commit horizon tracked by raw `start_ts` (paired with [`Self::finish_commit_raw`]).
    pub fn begin_commit_raw(&self, n: u64, floor: u64) -> std::ops::Range<u64> {
        let (ts, hg) = self.begin_commit(n, floor);
        std::mem::forget(hg);
        ts
    }

    /// Release an in-flight commit horizon started by [`Self::begin_commit_raw`].
    pub fn finish_commit_raw(&self, start_ts: u64) {
        self.finish_commit(start_ts);
    }

    /// Batch-release all in-flight commit horizons from one ELR wave under a single
    /// mutex lock and single `horizon_notify` broadcast (`17-5`).
    /// Return how many in-flight commit horizons currently have `start_ts <= max_ts` (`17-5`).
    /// Used by `SqlElrHub` to wait a few microseconds for any Stage-A straggler whose
    /// smaller `start_ts` would otherwise pin `oracle.now()` and stall the whole wave.
    pub fn count_in_flight_le(&self, max_ts: u64) -> usize {
        let inflight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inflight
            .range(..=max_ts)
            .map(|(_, &cnt)| cnt as usize)
            .sum()
    }

    pub fn finish_commit_batch_raw(&self, start_tss: &[u64]) {
        if start_tss.is_empty() {
            return;
        }
        {
            let mut inflight = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &start_ts in start_tss {
                if let Some(c) = inflight.get_mut(&start_ts) {
                    *c -= 1;
                    if *c == 0 {
                        inflight.remove(&start_ts);
                    }
                }
            }
            let safe = match inflight.keys().next().copied() {
                Some(min_pending) => min_pending.saturating_sub(1),
                None => self.raw_now(),
            };
            self.committed_hi.fetch_max(safe, Ordering::SeqCst);
            self.in_flight_count
                .fetch_sub(start_tss.len(), Ordering::SeqCst);
        }
        self.horizon_notify.notify_waiters();
    }

    /// Lock-free count of active explicit transaction snapshots.
    pub fn active_snapshot_count(&self) -> usize {
        self.active_snaps.load(Ordering::Relaxed)
    }

    /// Atomically move a registered snapshot pin from `old_ts` to `new_ts`.
    pub fn refresh_snapshot(&self, old_ts: u64, new_ts: u64) {
        if old_ts == new_ts {
            return;
        }
        let mut s = self.snaps.lock().expect("oracle snaps lock poisoned");
        *s.entry(new_ts).or_insert(0) += 1;
        if let Some(c) = s.get_mut(&old_ts) {
            *c -= 1;
            if *c == 0 {
                s.remove(&old_ts);
            }
        }
    }

    /// Sharded per-key commit latch table (never hold across remote RPCs).
    pub fn commit_latches(&self) -> &CommitLatchTable {
        &self.commit_latches
    }

    /// Allocate `n` commit timestamps above `floor` AND pin `range.start` in
    /// the in-flight commit tracker until the returned guard completes after
    /// the batch write lands, ensuring concurrent readers never observe a
    /// `read_ts` above an uncommitted write batch.
    pub fn begin_commit(
        &self,
        n: u64,
        floor: u64,
    ) -> (std::ops::Range<u64>, CommitHorizonGuard<'_>) {
        let mut inflight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Pin `committed_hi` and increment `in_flight_count` BEFORE advancing
        // `next` (`SeqCst`) so a concurrent reader in `now()` can never read
        // the newly allocated uncommitted timestamp via `raw_now()`.
        if inflight.is_empty() {
            self.committed_hi
                .fetch_max(self.raw_now(), Ordering::SeqCst);
        }
        self.in_flight_count.fetch_add(1, Ordering::SeqCst);
        let range = self.alloc_n_above(n, floor);
        let start_ts = range.start;
        let end_ts = range.end.saturating_sub(1);
        *inflight.entry(start_ts).or_insert(0) += 1;
        (
            range,
            CommitHorizonGuard {
                oracle: self,
                start_ts,
                end_ts,
                finished: false,
            },
        )
    }

    /// Wait until the oracle's safe read horizon reaches `target`.
    pub async fn await_visible(&self, target: u64) {
        while self.now() < target {
            let notified = self.horizon_notify.notified();
            if self.now() >= target {
                break;
            }
            notified.await;
        }
    }

    fn finish_commit(&self, start_ts: u64) {
        {
            let mut inflight = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(c) = inflight.get_mut(&start_ts) {
                *c -= 1;
                if *c == 0 {
                    inflight.remove(&start_ts);
                }
            }
            let safe = match inflight.keys().next().copied() {
                Some(min_pending) => min_pending.saturating_sub(1),
                None => self.raw_now(),
            };
            self.committed_hi.fetch_max(safe, Ordering::SeqCst);
            self.in_flight_count.fetch_sub(1, Ordering::SeqCst);
        }
        self.horizon_notify.notify_waiters();
    }

    /// Unbounded allocated timestamp (may include currently in-flight batches).
    fn raw_now(&self) -> u64 {
        match self.cluster_core() {
            Some(core) => core.now(),
            None => self.next.load(Ordering::SeqCst).saturating_sub(1),
        }
    }

    /// Install the M3 cluster core (first install wins; later calls are
    /// no-ops). Seeds the cluster's floor with the local counter (and
    /// the local counter with the cluster's) so the local->cluster and
    /// cluster->local switches can never reuse a timestamp.
    pub fn enable_cluster(&self, ts: Arc<ClusterTs>) -> bool {
        ts.observe_floor(self.now());
        let installed = self.cluster.set(ts).is_ok();
        if let Some(c) = self.cluster.get() {
            self.next.fetch_max(c.now() + 1, Ordering::SeqCst);
        }
        installed
    }

    /// The installed cluster core when cluster mode is ACTIVE
    /// (`topology.cluster_ready`); `None` keeps local-atomic behavior.
    fn cluster_core(&self) -> Option<&Arc<ClusterTs>> {
        let core = self.cluster.get()?;
        core.active().then_some(core)
    }

    /// Allocate one fresh timestamp.
    pub fn alloc(&self) -> u64 {
        self.alloc_n(1).start
    }

    /// Reserve `n` consecutive timestamps at once (one write batch stamps
    /// many versions); the range is `[start, start+n)`.
    pub fn alloc_n(&self, n: u64) -> std::ops::Range<u64> {
        match self.cluster.get() {
            Some(core) if core.active() => {
                let r = core.alloc_n(n);
                // Keep the local counter above every cluster grant so a
                // later cluster->local switch stays monotonic.
                self.next.fetch_max(r.end, Ordering::SeqCst);
                r
            }
            Some(core) => {
                // Core installed but cluster not ready yet: local grants,
                // mirrored into the cluster floor for the same reason.
                let start = self.next.fetch_add(n, Ordering::SeqCst);
                core.observe_floor(start + n.max(1) - 1);
                start..start + n
            }
            None => {
                let start = self.next.fetch_add(n, Ordering::SeqCst);
                start..start + n
            }
        }
    }

    /// Like [`Self::alloc_n`] but the range is guaranteed to sit strictly
    /// above `floor` (the statement's read point). Snapshot isolation:
    /// a write must stamp versions NEWER than everything it read, even
    /// when the locally reserved block was granted before commits this
    /// node observed since the snapshot (2PC participant `advance_to`).
    pub fn alloc_n_above(&self, n: u64, floor: u64) -> std::ops::Range<u64> {
        match self.cluster.get() {
            Some(core) if core.active() => {
                let r = core.alloc_above(n, floor);
                self.next.fetch_max(r.end, Ordering::SeqCst);
                r
            }
            Some(core) => {
                self.next.fetch_max(floor + 1, Ordering::SeqCst);
                let start = self.next.fetch_add(n, Ordering::SeqCst);
                core.observe_floor(start + n.max(1) - 1);
                start..start + n
            }
            None => {
                self.next.fetch_max(floor + 1, Ordering::SeqCst);
                let start = self.next.fetch_add(n, Ordering::SeqCst);
                start..start + n
            }
        }
    }

    /// Pre-commit hook (cluster mode): make the locally reserved block
    /// serve timestamps above `floor` by folding in the raft-replicated
    /// cursor and re-leasing past a stale tail. `strict` (the write set
    /// has a remote slot owner: the commit runs as 2PC) surfaces an
    /// unreachable ts authority as a RETRYABLE 1213 instead of letting
    /// the alloc degrade to the GAP fallback -- distributed commits
    /// must never stamp fallback versions. Lenient callers (purely
    /// local writes) keep the degraded fallback. No-op in local mode.
    pub async fn reserve_write_frontier(
        &self,
        floor: u64,
        want: u64,
        strict: bool,
    ) -> SqlResult<()> {
        if let Some(core) = self.cluster_core() {
            core.reserve_write_frontier(floor, want, strict)
                .await
                .map_err(|e| SqlError::new(ErrorCode::WriteConflict, e))?;
        }
        Ok(())
    }

    /// Fold the raft-replicated cursor into this node's read-point
    /// horizon (see [`ClusterTs::sync_cursor_frontier`]). No-op in
    /// local mode.
    pub fn sync_cursor_frontier(&self) {
        if let Some(core) = self.cluster_core() {
            core.sync_cursor_frontier();
        }
    }

    /// Latest timestamp handed out (a safe read point for new snapshots:
    /// every version with `ts <= now()` is committed). In cluster mode
    /// this is the node's LOCAL knowledge of the global sequence
    /// (`global_hi`); it may lag cluster-wide grants by up to one block
    /// + one refresh, which is safe for snapshot reads.
    pub fn now(&self) -> u64 {
        // Read `raw_now()` BEFORE checking `in_flight_count` (`SeqCst`): since
        // `begin_commit` increments `in_flight_count` BEFORE bumping `next`,
        // observing `in_flight_count == 0` here proves `hi` includes no
        // uncommitted local write.
        let hi = self.raw_now();
        if self.in_flight_count.load(Ordering::SeqCst) == 0 {
            hi
        } else {
            self.committed_hi.load(Ordering::SeqCst)
        }
    }

    /// Raise this node's knowledge of the global sequence past `ts`
    /// (a 2PC participant applying a commit decided elsewhere: without
    /// this, a node that never allocated timestamps itself would hand
    /// out snapshots below the commit ts and never see the rows it
    /// just flipped visible).
    pub fn advance_to(&self, ts: u64) {
        if let Some(core) = self.cluster.get() {
            core.observe_floor(ts);
        }
        self.next.fetch_max(ts.saturating_add(1), Ordering::SeqCst);
        if self.in_flight_count.load(Ordering::Acquire) == 0 {
            self.committed_hi.fetch_max(ts, Ordering::Release);
        }
    }

    /// Register an open snapshot (M2 BEGIN); refcounted per ts.
    pub fn register_snapshot(&self, ts: u64) {
        *self.snaps.lock().unwrap().entry(ts).or_insert(0) += 1;
        self.active_snaps.fetch_add(1, Ordering::Relaxed);
    }

    /// Drop one finished snapshot holder (COMMIT/ROLLBACK/connection
    /// end); the ts leaves the registry only when the last holder is
    /// gone. Unregistering an unregistered ts is a no-op.
    pub fn unregister_snapshot(&self, ts: u64) {
        let mut snaps = self.snaps.lock().unwrap();
        if let Some(count) = snaps.get_mut(&ts) {
            *count -= 1;
            if *count == 0 {
                snaps.remove(&ts);
            }
            self.active_snaps.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Oldest still-registered snapshot, or the current `now()` when no
    /// snapshot is open: versions strictly older than the newest version
    /// at or below the watermark are garbage-collectable.
    pub fn watermark(&self) -> u64 {
        let snaps = self.snaps.lock().unwrap();
        snaps.keys().next().copied().unwrap_or_else(|| self.now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_is_monotonic_and_dense() {
        let o = Oracle::new();
        assert_eq!(o.alloc(), 1);
        assert_eq!(o.alloc(), 2);
        let r = o.alloc_n(3);
        assert_eq!(r, 3..6);
        assert_eq!(o.alloc(), 6);
        assert_eq!(o.now(), 6);
    }

    #[test]
    fn watermark_tracks_registered_snapshots() {
        let o = Oracle::new();
        o.alloc_n(10);
        assert_eq!(o.watermark(), 10);
        o.register_snapshot(4);
        o.register_snapshot(7);
        assert_eq!(o.watermark(), 4);
        o.unregister_snapshot(4);
        assert_eq!(o.watermark(), 7);
        o.unregister_snapshot(7);
        assert_eq!(o.watermark(), 10);
    }

    #[test]
    fn advance_to_floor_keeps_allocations_above_it() {
        // Boot recovery: the persisted floor replays through the same
        // entry point 2PC participants use; a raised floor must keep
        // every later grant strictly above it (kill -9 restart never
        // rewinds the clock past committed rows).
        let o = Oracle::new();
        assert_eq!(o.alloc(), 1);
        o.advance_to(500);
        assert!(o.alloc() > 500);
        assert!(o.now() > 500);
        // Idempotent and monotonic: replaying a LOWER floor is a no-op.
        o.advance_to(499);
        let prev = o.now();
        assert!(o.alloc() > prev);
    }

    #[tokio::test]
    async fn out_of_order_finish_awaits_visibility_linearizably() {
        let oracle = Oracle::new();
        let (r1, g1) = oracle.begin_commit(1, 0);
        let (r2, g2) = oracle.begin_commit(1, 0);
        let (r3, g3) = oracle.begin_commit(1, 0);
        assert_eq!(r1, 1..2);
        assert_eq!(r2, 2..3);
        assert_eq!(r3, 3..4);
        assert_eq!(oracle.now(), 0, "readers must not see uncommitted ts 1..3");

        let done2 = std::sync::atomic::AtomicBool::new(false);
        let fut2 = async {
            g2.finish_and_await_visible().await;
            done2.store(true, Ordering::SeqCst);
        };
        let fut1 = async {
            tokio::task::yield_now().await;
            assert!(
                !done2.load(Ordering::SeqCst),
                "g2 must wait until earlier commit g1 is visible"
            );
            assert_eq!(oracle.now(), 0);
            g1.finish_and_await_visible().await;
        };
        tokio::join!(fut2, fut1);
        assert!(done2.load(Ordering::SeqCst));
        assert_eq!(
            oracle.now(),
            2,
            "horizon advances to 2 while g3 (ts 3) is still pending"
        );
        g3.finish_and_await_visible().await;
        assert_eq!(oracle.now(), 3);
    }
}
