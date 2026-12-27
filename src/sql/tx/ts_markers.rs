//! Oracle monotone-PK HWM, deferred shadow/index invalidation markers, and batch horizon helpers (`18-4` split).

use super::*;

impl Oracle {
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
        let mut s = self.snaps.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *s.entry(new_ts).or_insert(0) += 1;
        if let Some(c) = s.get_mut(&old_ts) {
            *c -= 1;
            if *c == 0 {
                s.remove(&old_ts);
            }
        }
    }
}
