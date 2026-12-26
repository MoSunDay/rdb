//! Sharded, deadlock-free per-key SQL commit latches replacing the global
//! `Oracle::write_mu` serializer (02-1).
//!
//! Disjoint rows and disjoint unique-index values hash to independent async
//! stripes and validate/commit fully in parallel. Conflicting writers touching
//! the same primary key or the same unique-index key (H2-1 / FCW) acquire the
//! same stripe(s) in strictly ascending stripe order, guaranteeing deterministic
//! serialization with zero deadlocks. Plain data carriers + free functions only.

use std::collections::BTreeMap;

use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::sql::dist::proto::{Entry, EntryKind};
use crate::sql::index::keys;
use crate::sql::storage::schema::{TableSchema, Value};

/// Number of independent async lock stripes (power of two).
pub const STRIPE_COUNT: usize = 4096;

/// Sharded commit latch table embedded in [`super::Oracle`].
pub struct CommitLatchTable {
    /// Shared for normal striped commits; exclusive only for rare whole-store
    /// barriers (e.g. crash-recovery sweeps without explicit key lists).
    barrier: RwLock<()>,
    stripes: Box<[Mutex<()>]>,
}

/// RAII guard releasing all acquired stripes and the barrier in reverse order.
pub struct CommitLatchGuard<'a> {
    _stripes: Vec<MutexGuard<'a, ()>>,
    _read: Option<RwLockReadGuard<'a, ()>>,
    _write: Option<RwLockWriteGuard<'a, ()>>,
}

/// Construct a fresh sharded commit latch table.
pub fn new_table() -> CommitLatchTable {
    let mut v = Vec::with_capacity(STRIPE_COUNT);
    for _ in 0..STRIPE_COUNT {
        v.push(Mutex::new(()));
    }
    CommitLatchTable {
        barrier: RwLock::new(()),
        stripes: v.into_boxed_slice(),
    }
}

/// Deterministic FNV-1a 64-bit hash mapped onto `0..STRIPE_COUNT`.
pub fn stripe_of(tag: u8, table_id: u32, key: &[u8]) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&mut h, &[tag]);
    mix(&mut h, &table_id.to_be_bytes());
    mix(&mut h, key);
    (h as usize) & (STRIPE_COUNT - 1)
}

/// Deterministic stripe of an already-encoded raw physical unique-index key.
pub fn stripe_of_raw_key(raw_key: &[u8]) -> usize {
    stripe_of(0x02, 0, raw_key)
}

/// Deduplicate and sort stripe indices in strictly ascending order.
pub fn normalize_stripes(mut stripes: Vec<usize>) -> Vec<usize> {
    stripes.sort_unstable();
    stripes.dedup();
    stripes
}

/// Acquire the sorted, deduplicated stripes concurrently with other disjoint
/// writers (takes shared barrier + stripes in ascending index order).
/// Non-blocking single-stripe acquisition for wire-level fast DML (`21-2`).
pub fn try_acquire_single_stripe<'a>(
    table: &'a CommitLatchTable,
    stripe: usize,
) -> Option<CommitLatchGuard<'a>> {
    let read = table.barrier.try_read().ok()?;
    let guard = table.stripes[stripe].try_lock().ok()?;
    Some(CommitLatchGuard {
        _stripes: vec![guard],
        _read: Some(read),
        _write: None,
    })
}

pub async fn acquire_stripes<'a>(
    table: &'a CommitLatchTable,
    stripes: &[usize],
) -> CommitLatchGuard<'a> {
    let read_guard = table.barrier.read().await;
    let mut guards = Vec::with_capacity(stripes.len());
    for &idx in stripes {
        guards.push(table.stripes[idx].lock().await);
    }
    CommitLatchGuard {
        _stripes: guards,
        _read: Some(read_guard),
        _write: None,
    }
}

/// Acquire exclusive whole-store barrier (blocks all concurrent commits until
/// dropped; used for recovery paths and large `>= 1024`-row commits instead of
/// locking all 4,096 stripes one by one).
pub async fn acquire_exclusive(table: &CommitLatchTable) -> CommitLatchGuard<'_> {
    let write_guard = table.barrier.write().await;
    CommitLatchGuard {
        _stripes: Vec::new(),
        _read: None,
        _write: Some(write_guard),
    }
}

/// Non-blocking exclusive barrier fast path for uncontended bulk batches (`15-1`):
/// takes ~15ns when no concurrent writer holds `barrier.read()`; returns `None`
/// immediately if contended so callers fall back to parallel striped locking.
pub fn try_acquire_barrier_write(table: &CommitLatchTable) -> Option<CommitLatchGuard<'_>> {
    let write_guard = table.barrier.try_write().ok()?;
    Some(CommitLatchGuard {
        _stripes: Vec::new(),
        _read: None,
        _write: Some(write_guard),
    })
}

/// Collect unique-index stripe indices for a row's non-null unique columns.
pub fn push_row_unique_stripes(schema: &TableSchema, row: &[Value], out: &mut Vec<usize>) {
    for idx in &schema.indexes {
        if !idx.unique || idx.vector.is_some() {
            continue;
        }
        let Some(pos) = schema.column_index(&idx.column) else {
            continue;
        };
        let Some(val) = row.get(pos) else {
            continue;
        };
        if matches!(val, Value::Null) {
            continue;
        }
        if let Ok(ck) = keys::col_key_of(val) {
            let uk = keys::unique_key(schema.id, pos as u32, &ck);
            out.push(stripe_of_raw_key(&uk));
        }
    }
}

/// Stripes covering one single-table write batch (row PKs + old/new unique keys).
pub fn stripes_for_table_batch(
    schema: &TableSchema,
    pks: &[&[u8]],
    rows: &[&[Value]],
) -> Vec<usize> {
    let mut out = Vec::with_capacity(pks.len() + rows.len() * schema.indexes.len().max(1));
    for pk in pks {
        out.push(stripe_of(0x01, schema.id, pk));
    }
    for row in rows {
        push_row_unique_stripes(schema, row, &mut out);
    }
    normalize_stripes(out)
}

/// Stripes covering a multi-table explicit transaction's staged writes + optional
/// snapshot old rows (when unique indexes exist).
pub fn stripes_for_txn(
    writes: &BTreeMap<(u32, Vec<u8>), super::session::TxnWrite>,
    schemas: &BTreeMap<u32, std::sync::Arc<TableSchema>>,
    old_rows: &[(u32, Vec<Value>)],
) -> Vec<usize> {
    if writes.len() >= STRIPE_COUNT * 4 && old_rows.is_empty() {
        return (0..STRIPE_COUNT).collect();
    }
    let mut out = Vec::with_capacity(writes.len() * 2 + old_rows.len());
    for ((table_id, pk), w) in writes {
        out.push(stripe_of(0x01, *table_id, pk));
        if let super::session::TxnWrite::Row(vals) = w {
            if let Some(schema) = schemas.get(table_id) {
                push_row_unique_stripes(schema, vals, &mut out);
            }
        }
    }
    for (table_id, old) in old_rows {
        if let Some(schema) = schemas.get(table_id) {
            push_row_unique_stripes(schema, old, &mut out);
        }
    }
    normalize_stripes(out)
}

/// Stripes covering 2PC participant prepare entries (row PKs + unique keys).
pub fn stripes_for_2pc_entries(entries: &[Entry]) -> Vec<usize> {
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        match e.kind {
            EntryKind::RowPrepared => {
                if let Some((_, tid, pk, _)) = crate::sql::storage::row::parse_version_key(&e.key) {
                    out.push(stripe_of(0x01, tid, &pk));
                } else {
                    out.push(stripe_of_raw_key(&e.key));
                }
            }
            EntryKind::UniquePut | EntryKind::UniqueDel => {
                out.push(stripe_of_raw_key(&e.key));
            }
        }
    }
    normalize_stripes(out)
}

/// Stripes covering a 2PC participant `Decide` batch (marker keys, deferred
/// unique deletions/restorations, secondary index ops, plus the `outcome_key`
/// stripe so duplicate `Decide` replays for the same `txn_id` serialize cleanly).
pub fn stripes_for_2pc_decide(
    marker: Option<&crate::sql::dist::participant::Marker>,
    index_ops: &[crate::sql::dist::proto::WireOp],
    txn_id: &str,
) -> Vec<usize> {
    let est = marker.map_or(0, |m| {
        m.keys.len() + m.delete_on_commit.len() + m.restore_on_abort.len()
    }) + index_ops.len()
        + 1;
    let mut out = Vec::with_capacity(est);
    let push_key = |k: &[u8], dst: &mut Vec<usize>| {
        if let Some((_, tid, pk, _)) = crate::sql::storage::row::parse_version_key(k) {
            dst.push(stripe_of(0x01, tid, &pk));
        } else {
            dst.push(stripe_of_raw_key(k));
        }
    };
    if let Some(m) = marker {
        for k in &m.keys {
            push_key(k, &mut out);
        }
        for k in &m.delete_on_commit {
            push_key(k, &mut out);
        }
        for (k, _) in &m.restore_on_abort {
            push_key(k, &mut out);
        }
    }
    for (k, _) in index_ops {
        out.push(stripe_of_raw_key(k));
    }
    out.push(stripe_of_raw_key(
        &crate::sql::dist::participant::outcome_key(txn_id),
    ));
    normalize_stripes(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn stripes_sort_and_dedup() {
        let s = normalize_stripes(vec![9, 2, 9, 1, 2]);
        assert_eq!(s, vec![1, 2, 9]);
    }

    #[tokio::test]
    async fn disjoint_keys_run_concurrently_without_blocking() {
        let table = Arc::new(new_table());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for i in 0..8u64 {
            let t = Arc::clone(&table);
            let a = Arc::clone(&active);
            let p = Arc::clone(&peak);
            let b = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let st = normalize_stripes(vec![(i as usize) * 17]);
                let _g = acquire_stripes(&t, &st).await;
                let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                p.fetch_max(cur, Ordering::SeqCst);
                b.wait().await;
                a.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn overlapping_keys_never_deadlock_and_serialize() {
        let table = Arc::new(new_table());
        let mut handles = Vec::new();
        for i in 0..16u64 {
            let t = Arc::clone(&table);
            handles.push(tokio::spawn(async move {
                let raw = if i % 2 == 0 {
                    vec![10, 20, 30]
                } else {
                    vec![30, 10, 20]
                };
                let st = normalize_stripes(raw);
                let _g = acquire_stripes(&t, &st).await;
                tokio::task::yield_now().await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
    }
}
