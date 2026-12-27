//! AUTO_INCREMENT id allocation and `LAST_INSERT_ID()`.
//!
//! The next-value counter is per-table raft-replicated state under
//! `sql_sequence/<table>` (see `storage/catalog.rs`) -- the SAME
//! control-plane path CREATE TABLE uses, so cluster allocation is
//! leader-only and linearizable like every other catalog write.
//!
//! Gaps are accepted (MySQL gaps too): each statement that auto-allocates
//! reserves a batch of [`RESERVE_BATCH`] ids ahead, so multi-row INSERTs
//! pay ONE raft round-trip per 64 ids instead of one per row; ids in the
//! reserved-but-unused tail are burned. Explicit values at or above the
//! counter raise it to `value + 1` (MySQL behavior). Rolled-back
//! transactions also burn their reserved ids -- same as MySQL.
//!
//! `LAST_INSERT_ID()` semantics: the per-connection truth lives on
//! [`crate::sql::exec::SqlSession::last_insert_id`] (set by the write
//! path); the expression evaluator cannot see the session yet (the
//! SELECT pipeline evaluates against pure row scopes), so
//! [`last_insert_id_value`] reads a process-wide mirror updated
//! alongside the session field. Deviation documented in COMPAT.md.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::Value;
use crate::state::{self, Shared};

/// What one AUTO_INCREMENT assign round returns from the blocking
/// pool: the stamped rows, the session's first auto id, and the queued
/// counter bump (if any) to commit after the raft guard is dropped.
type AssignOutcome = (Vec<Vec<Value>>, Option<i64>, Vec<catalog::QueuedApply>);

/// Ids reserved per raft round-trip when a statement auto-allocates.
/// Multi-row INSERTs of up to this size cost one replicated write.
pub const RESERVE_BATCH: i64 = 64;

/// Result of walking one statement's rows over the counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Walk {
    /// Next id a FOLLOWING statement would allocate (floor after this
    /// walk, including explicit-value bumps).
    pub next: i64,
    /// First auto-generated id of THIS statement (`None` when every row
    /// carried an explicit value).
    pub first_auto: Option<i64>,
}

/// Walk `rows` in order, assigning ids to the AUTO_INCREMENT slot `ai`
/// (full-width rows, values already coerced to the column type):
/// NULL or 0 -> next consecutive id (MySQL default mode auto-allocates
/// on 0 too); a positive explicit value is KEPT and, when at or above
/// the running floor, raises it to `value + 1` immediately -- later rows
/// in the same statement then continue above it, so an explicit value
/// never collides with an auto id of the same statement.
/// Non-positive explicit values other than 0 are kept verbatim and never
/// bump (MySQL does not auto-allocate on them).
pub fn assign(rows: &mut [Vec<Value>], ai: usize, floor: i64) -> Walk {
    assign_with_zero_mode(rows, ai, floor, true)
}

pub fn assign_with_zero_mode(
    rows: &mut [Vec<Value>],
    ai: usize,
    floor: i64,
    zero_triggers_auto: bool,
) -> Walk {
    let mut next = floor.max(1);
    let mut first_auto = None;
    for row in rows.iter_mut() {
        match row.get(ai).cloned().unwrap_or(Value::Null) {
            Value::Null => {
                row[ai] = Value::Int(next);
                if first_auto.is_none() {
                    first_auto = Some(next);
                }
                next = next.saturating_add(1);
            }
            Value::Int(0) if zero_triggers_auto => {
                row[ai] = Value::Int(next);
                if first_auto.is_none() {
                    first_auto = Some(next);
                }
                next = next.saturating_add(1);
            }
            Value::Int(n) if n >= next => next = n.saturating_add(1),
            _ => {
                // Explicit value below the floor, or a non-integer that
                // coercion will have rejected earlier: no bump.
            }
        }
    }
    Walk { next, first_auto }
}

/// Persisted counter after a walk: statements that auto-allocated
/// reserve a batch ahead (one raft round-trip per 64 ids); pure-explicit
/// statements persist exactly `value + 1` like MySQL.
pub fn persist_target(floor: i64, walk: &Walk) -> i64 {
    match walk.first_auto {
        Some(_) => walk.next.max(floor.max(1).saturating_add(RESERVE_BATCH)),
        None => walk.next,
    }
}

/// Read the floor, assign ids and persist the raised counter as ONE
/// serialized read-modify-write: the floor RMW is serialized by
/// `exec::ddl::CATALOG_MUX`, held across floor read -> queue ->
/// commit-await. The raft WRITE guard still only spans
/// read + assign + queue and never crosses an await (deadlock rule,
/// see `exec::ddl::catalog_apply`); the mux -- not the guard -- is
/// what guarantees two concurrent INSERTs never hand out the same
/// floor, because the floor read observes only FSM-APPLIED bumps and a
/// queued-but-unapplied bump stays invisible until its commit lands.
/// Returns the rewritten rows plus the first auto-generated id of the
/// statement (for `LAST_INSERT_ID()`).
pub async fn allocate(
    shared: &Shared,
    table: &str,
    rows: Vec<Vec<Value>>,
    ai: usize,
) -> SqlResult<(Vec<Vec<Value>>, Option<i64>)> {
    allocate_with_zero_mode(shared, table, rows, ai, true).await
}

pub async fn allocate_with_zero_mode(
    shared: &Shared,
    table: &str,
    mut rows: Vec<Vec<Value>>,
    ai: usize,
    zero_triggers_auto: bool,
) -> SqlResult<(Vec<Vec<Value>>, Option<i64>)> {
    // Serialize the whole floor RMW (the plain tokio mutex is MADE to
    // be held across awaits); the raft write guard below stays
    // short-lived.
    let _catalog = crate::sql::exec::ddl::CATALOG_MUX.lock().await;
    let raft = Arc::clone(&shared.raft);
    let table = table.to_string();
    // Queue the counter bump under the raft write guard, await the
    // commit after the guard is dropped: the guard must never span an
    // await (see `exec::ddl::catalog_apply`).
    let (rows, first_auto, queued) =
        tokio::task::spawn_blocking(move || -> SqlResult<AssignOutcome> {
            let mut guard = raft.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            let floor = catalog::sequence_next_state(&guard, &table);
            let walk = assign_with_zero_mode(&mut rows, ai, floor, zero_triggers_auto);
            // Local/embedded sink has no Raft round-trip overhead: persist exact `walk.next`
            // so SQLite/MySQL AUTOINCREMENT stays dense (1, 2, 3...) without 64-id gaps.
            let target = if guard.local_sink.is_some() {
                walk.next
            } else {
                persist_target(floor, &walk)
            };
            let hwm_key = format!("sql_sequence_hwm/{table}");
            let prev_hwm = state::raft_get(&guard, &hwm_key)
                .parse::<i64>()
                .unwrap_or(0);
            let max_in_rows = rows
                .iter()
                .filter_map(|r| match r.get(ai) {
                    Some(Value::Int(i)) if *i > 0 => Some(*i),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            let new_hwm = prev_hwm.max(max_in_rows);
            let mut entries = Vec::new();
            if target > floor {
                entries.push((catalog::sequence_key(&table), target.to_string()));
            }
            if new_hwm > prev_hwm {
                entries.push((hwm_key, new_hwm.to_string()));
            }
            let queued = if !entries.is_empty() {
                let mut txn = catalog::begin(&mut guard, "AUTO_INCREMENT allocation")
                    .map_err(SqlError::from)?;
                txn.queue_entries_atomic(&entries).map_err(SqlError::from)?
            } else {
                Vec::new()
            };
            Ok((rows, walk.first_auto, queued))
        })
        .await
        .map_err(|e| SqlError::new(ErrorCode::Unknown, e.to_string()))??;
    for q in queued {
        state::raft_apply_await(q.ticket)
            .await
            .map_err(SqlError::from)?;
    }
    Ok((rows, first_auto))
}

/// Allocate AUTO_INCREMENT values inside an open local transaction without
/// touching Raft/ORkv until COMMIT (so ROLLBACK restores the sequence cleanly
/// and multi-row transactional loops avoid per-row fsyncs).
pub fn allocate_in_txn(
    shared: &Shared,
    txn: &mut crate::sql::tx::Txn,
    table: &str,
    mut rows: Vec<Vec<Value>>,
    ai: usize,
    zero_triggers_auto: bool,
) -> (Vec<Vec<Value>>, Option<i64>) {
    let guard = shared.raft.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let disk_floor = catalog::sequence_next_state(&guard, table);
    let hwm_key = format!("sql_sequence_hwm/{table}");
    let disk_hwm = state::raft_get(&guard, &hwm_key)
        .parse::<i64>()
        .unwrap_or(0);
    let (staged_next, staged_hwm) = txn.staged_sequences.get(table).copied().unwrap_or((0, 0));
    let mut floors = guard.sql_seq_floors.lock();
    let entry = floors.entry(table.to_string()).or_insert(disk_floor);
    let floor = (*entry).max(disk_floor).max(staged_next);
    let walk = assign_with_zero_mode(&mut rows, ai, floor, zero_triggers_auto);
    let new_next = walk.next.max(floor);
    *entry = new_next;
    drop(floors);
    drop(guard);

    let max_in_rows = rows
        .iter()
        .filter_map(|r| match r.get(ai) {
            Some(Value::Int(i)) if *i > 0 => Some(*i),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let prev_hwm = disk_hwm.max(staged_hwm);
    let new_hwm = prev_hwm.max(max_in_rows);
    if new_next > disk_floor || new_hwm > disk_hwm || txn.staged_sequences.contains_key(table) {
        txn.staged_sequences
            .insert(table.to_string(), (new_next, new_hwm));
    }
    (rows, walk.first_auto)
}

/// Persist all staged transactional sequence bumps in one atomic catalog batch at COMMIT.
pub async fn flush_staged_sequences(
    shared: &Shared,
    staged: &std::collections::BTreeMap<String, (i64, i64)>,
) -> SqlResult<()> {
    if staged.is_empty() {
        return Ok(());
    }
    let entries: Vec<(String, i64, i64)> = staged
        .iter()
        .map(|(k, &(n, h))| (k.clone(), n, h))
        .collect();
    let _catalog = crate::sql::exec::ddl::CATALOG_MUX.lock().await;
    let raft = Arc::clone(&shared.raft);
    let queued = tokio::task::spawn_blocking(move || -> SqlResult<Vec<catalog::QueuedApply>> {
        let mut guard = raft.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut to_put: Vec<(String, String)> = Vec::new();
        for (table, next_val, hwm_val) in entries {
            let cur = catalog::sequence_next_state(&guard, &table);
            if next_val > cur {
                to_put.push((catalog::sequence_key(&table), next_val.to_string()));
            }
            let hwm_key = format!("sql_sequence_hwm/{table}");
            let prev_hwm = state::raft_get(&guard, &hwm_key)
                .parse::<i64>()
                .unwrap_or(0);
            if hwm_val > prev_hwm {
                to_put.push((hwm_key, hwm_val.to_string()));
            }
        }
        let mut out = Vec::new();
        if !to_put.is_empty() {
            let mut txn =
                catalog::begin(&mut guard, "AUTO_INCREMENT commit").map_err(SqlError::from)?;
            for (k, v) in to_put {
                out.push(txn.queue_put_kv(&k, &v).map_err(SqlError::from)?);
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| SqlError::new(ErrorCode::Unknown, e.to_string()))??;
    for q in queued {
        state::raft_apply_await(q.ticket)
            .await
            .map_err(SqlError::from)?;
    }
    Ok(())
}

/// In local/embedded mode (no Raft apply channel), embed staged sequence bumps
/// directly into the row commit `WriteBatch` so row data and `AUTOINCREMENT`
/// counters commit atomically in ONE WAL write with zero crash/handoff window.
/// Returns `Some(updates)` when embedded into `batch`, or `None` when the caller
/// must fall back to Raft `flush_staged_sequences`.
pub fn stage_local_sequences_in_batch(
    shared: &Shared,
    staged: &std::collections::BTreeMap<String, (i64, i64)>,
    batch: &mut crate::store::WriteBatch,
) -> Option<Vec<(String, i64)>> {
    if staged.is_empty() {
        return Some(Vec::new());
    }
    let guard = shared.raft.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.apply_tx.is_some() || guard.local_sink.is_none() {
        return None;
    }
    let floors = guard.sql_seq_floors.lock();
    let mut updates: Vec<(String, i64)> = Vec::with_capacity(staged.len() * 2);
    for (table, &(next_val, hwm_val)) in staged {
        let cur = catalog::sequence_next_state(&guard, table);
        let mem_floor = floors.get(table).copied().unwrap_or(0);
        let target_next = next_val.max(mem_floor);
        if target_next > cur {
            let k = catalog::sequence_key(table);
            let v = target_next.to_string();
            let mut full_k = Vec::with_capacity(state::EMBEDDED_CATALOG_PREFIX.len() + k.len());
            full_k.extend_from_slice(state::EMBEDDED_CATALOG_PREFIX);
            full_k.extend_from_slice(k.as_bytes());
            batch.put(&full_k, v.as_bytes());
            updates.push((k, target_next));
        }
        let hwm_key = format!("sql_sequence_hwm/{table}");
        let prev_hwm = state::raft_get(&guard, &hwm_key)
            .parse::<i64>()
            .unwrap_or(0);
        if hwm_val > prev_hwm {
            let v = hwm_val.to_string();
            let mut full_k =
                Vec::with_capacity(state::EMBEDDED_CATALOG_PREFIX.len() + hwm_key.len());
            full_k.extend_from_slice(state::EMBEDDED_CATALOG_PREFIX);
            full_k.extend_from_slice(hwm_key.as_bytes());
            batch.put(&full_k, v.as_bytes());
            updates.push((hwm_key, hwm_val));
        }
    }
    Some(updates)
}

/// Mirror atomically committed local sequence bumps into in-memory `raft.kv`.
pub fn apply_local_sequence_updates(shared: &Shared, updates: Vec<(String, i64)>) {
    if updates.is_empty() {
        return;
    }
    let mut guard = shared.raft.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    for (k, val) in updates {
        let prev = state::raft_get(&guard, &k).parse::<i64>().unwrap_or(0);
        if val > prev {
            guard.kv.insert(k, val.to_string());
        }
    }
}

tokio::task_local! {
    /// Per-statement task-local mirror of `SqlSession::last_insert_id`,
    /// scoped around `exec::execute` so concurrent connections never share
    /// or overwrite each other's `LAST_INSERT_ID()`.
    static TASK_LAST_INSERT_ID: Arc<AtomicI64>;
}

thread_local! {
    /// Fallback slot for synchronous unit tests calling
    /// `last_insert_id_value` outside an async `exec::execute` scope.
    static FALLBACK_LAST_INSERT_ID: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Run `fut` with a session-isolated `LAST_INSERT_ID()` cell initialized
/// to `initial`, returning `(output, updated_last_insert_id)`.
pub async fn with_session_last_insert_id<F, T>(initial: i64, fut: F) -> (T, i64)
where
    F: std::future::Future<Output = T>,
{
    let cell = Arc::new(AtomicI64::new(initial));
    let out = TASK_LAST_INSERT_ID.scope(Arc::clone(&cell), fut).await;
    (out, cell.load(Ordering::Relaxed))
}

/// Record `id` as the current session's `LAST_INSERT_ID()` (called by the
/// write path right after it sets `SqlSession::last_insert_id`).
pub fn note_last_insert_id(id: i64) {
    if TASK_LAST_INSERT_ID
        .try_with(|c| c.store(id, Ordering::Relaxed))
        .is_err()
    {
        FALLBACK_LAST_INSERT_ID.with(|c| c.set(id));
    }
}

/// `LAST_INSERT_ID()`: the value of the last auto-allocated id (0 when
/// none); `LAST_INSERT_ID(n)` SETS it to `n` and returns `n` (MySQL).
pub fn last_insert_id_value(args: &[Value]) -> SqlResult<Value> {
    match args {
        [] => {
            let v = TASK_LAST_INSERT_ID
                .try_with(|c| c.load(Ordering::Relaxed))
                .unwrap_or_else(|_| FALLBACK_LAST_INSERT_ID.with(|c| c.get()));
            Ok(Value::Int(v))
        }
        [Value::Int(n)] => {
            note_last_insert_id(*n);
            Ok(Value::Int(*n))
        }
        _ => Err(SqlError::new(
            ErrorCode::NotSupported,
            "LAST_INSERT_ID takes no arguments or one integer",
        )),
    }
}

#[cfg(test)]
#[path = "sequence_tests.rs"]
mod tests;
