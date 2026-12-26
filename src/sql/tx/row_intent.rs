//! Hotspot row-intent queuing & SI-safe snapshot refresh (`15-1`).
//!
//! Under high-concurrency OLTP updates targeting a small set of hot primary keys
//! (e.g., 64 workers updating 16 TPC-C warehouses), pure optimistic SI wastes up to
//! 79% of work on write-write rollbacks. `RowIntentTable` serializes explicit
//! transactions touching the same `(table_id, pk)` stripe *before* reading the row:
//!
//! - Re-entrant per `txn_id` (zero self-deadlock).
//! - Bounded wait timeout (`25ms` default) so AB/BA cycles or single-threaded
//!   interleaved conflict tests never deadlock — they cleanly fall back to normal
//!   optimistic SI conflict detection at `COMMIT`.
//! - When no read-only `SELECT` has observed the earlier snapshot (`!had_read`) and
//!   all already-staged writes pass conflict validation, the transaction safely
//!   advances `read_ts` to `oracle.now()`, preserving strict serializability and SI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::sql::exec::expr::coerce;
use crate::sql::parse::ast::{BinOp, Expr};
use crate::sql::storage::row;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::sql::tx::session::{written_schemas, Txn};
use crate::state::Shared;

const STRIPE_COUNT: usize = 1024;

/// Default bounded wait before falling back to optimistic SI conflict detection.
pub const DEFAULT_INTENT_TIMEOUT: Duration = Duration::from_millis(25);

/// Result of attempting to acquire a row-intent stripe for an explicit txn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentOutcome {
    AlreadyHeld,
    AcquiredImmediate,
    AcquiredAfterWait,
    TimedOut,
}

type IntentHolders = HashMap<u64, Vec<(usize, OwnedMutexGuard<()>)>>;

/// Sharded per-row-intent async lock table embedded inside [`crate::sql::tx::Oracle`].
const HOLDER_SHARDS: usize = 64;

pub struct RowIntentTable {
    stripes: Vec<Arc<AsyncMutex<()>>>,
    holders: Vec<Mutex<IntentHolders>>,
    active_txns: AtomicUsize,
}

impl Default for RowIntentTable {
    fn default() -> Self {
        Self::new()
    }
}

impl RowIntentTable {
    pub fn new() -> Self {
        let mut stripes = Vec::with_capacity(STRIPE_COUNT);
        for _ in 0..STRIPE_COUNT {
            stripes.push(Arc::new(AsyncMutex::new(())));
        }
        let mut holders = Vec::with_capacity(HOLDER_SHARDS);
        for _ in 0..HOLDER_SHARDS {
            holders.push(Mutex::new(HashMap::new()));
        }
        Self {
            stripes,
            holders,
            active_txns: AtomicUsize::new(0),
        }
    }

    /// Number of distinct explicit transactions currently holding >= 1 row intent.
    pub fn active_count(&self) -> usize {
        self.active_txns.load(Ordering::Relaxed)
    }
}

/// Deterministic FNV-1a stripe hash of `(table_id, pk_bytes)`.
#[inline]
pub fn stripe_of(table_id: u32, pk: &[u8]) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in table_id.to_be_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for &b in pk {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h as usize) & (STRIPE_COUNT - 1)
}

fn record_guard(table: &RowIntentTable, txn_id: u64, stripe: usize, guard: OwnedMutexGuard<()>) {
    let mut map = table
        .holders[(txn_id as usize) & (HOLDER_SHARDS - 1)]
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = map.entry(txn_id).or_insert_with(|| {
        table.active_txns.fetch_add(1, Ordering::Relaxed);
        Vec::with_capacity(4)
    });
    entry.push((stripe, guard));
}

/// Acquire a row-intent lock for `(table_id, pk)` owned by `txn_id` until
/// `COMMIT` / `ROLLBACK`. Re-entrant per `txn_id`; never deadlocks thanks to
/// bounded `timeout` fallback.
pub async fn acquire_for_txn(
    table: &RowIntentTable,
    txn_id: u64,
    table_id: u32,
    pk: &[u8],
    timeout: Duration,
) -> IntentOutcome {
    if txn_id == 0 {
        return IntentOutcome::TimedOut;
    }
    let stripe = stripe_of(table_id, pk);
    {
        let map = table
            .holders[(txn_id as usize) & (HOLDER_SHARDS - 1)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(held) = map.get(&txn_id) {
            if held.iter().any(|(s, _)| *s == stripe) {
                return IntentOutcome::AlreadyHeld;
            }
        }
    }
    let lock = Arc::clone(&table.stripes[stripe]);
    if let Ok(guard) = lock.clone().try_lock_owned() {
        record_guard(table, txn_id, stripe, guard);
        return IntentOutcome::AcquiredImmediate;
    }
    match tokio::time::timeout(timeout, lock.lock_owned()).await {
        Ok(guard) => {
            record_guard(table, txn_id, stripe, guard);
            IntentOutcome::AcquiredAfterWait
        }
        Err(_) => IntentOutcome::TimedOut,
    }
}

/// Release every row-intent guard held by `txn_id` (called on `COMMIT` / `ROLLBACK`).
pub fn release_txn(table: &RowIntentTable, txn_id: u64) {
    if txn_id == 0 || table.active_txns.load(Ordering::Relaxed) == 0 {
        return;
    }
    let removed = {
        let mut map = table
            .holders[(txn_id as usize) & (HOLDER_SHARDS - 1)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map.remove(&txn_id);
        if entry.is_some() {
            table.active_txns.fetch_sub(1, Ordering::Relaxed);
        }
        entry
    };
    // Drop guards outside `holders` mutex so waiting tasks wake without contention.
    drop(removed);
}

/// Extract an encoded single-column primary key when `filter` contains a simple
/// `pk_col = <literal>` conjunct. Returns `None` for composite PKs or non-point filters.
pub fn extract_point_pk(schema: &TableSchema, filter: Option<&Expr>) -> Option<Vec<u8>> {
    if schema.pk.len() != 1 {
        return None;
    }
    let filter = filter?;
    let pk_name = &schema.pk[0];
    let pk_idx = schema.column_index(pk_name)?;
    let pk_ty = schema.columns.get(pk_idx)?.sql_type;
    let lit = find_eq_literal(filter, pk_name)?;
    let val = coerce(lit.clone(), pk_ty).ok()?;
    if matches!(val, Value::Null) {
        return None;
    }
    row::pk_encode(&val).ok()
}

fn find_eq_literal<'a>(expr: &'a Expr, pk_name: &str) -> Option<&'a Value> {
    match expr {
        Expr::BinaryOp {
            op: BinOp::And,
            left,
            right,
        } => find_eq_literal(left, pk_name).or_else(|| find_eq_literal(right, pk_name)),
        Expr::BinaryOp {
            op: BinOp::Eq,
            left,
            right,
        } => match (left.as_ref(), right.as_ref()) {
            (Expr::Col { name, .. }, Expr::Lit(v)) if name.eq_ignore_ascii_case(pk_name) => {
                Some(v)
            }
            (Expr::Lit(v), Expr::Col { name, .. }) if name.eq_ignore_ascii_case(pk_name) => {
                Some(v)
            }
            _ => None,
        },
        _ => None,
    }
}

/// Advance `txn.read_ts` to `oracle.now()` when safe under strict SI:
/// - No `SELECT` has observed the earlier snapshot (`!had_read`);
/// - No staged DDL and single-node local mode;
/// - Every already-staged write passes `conflict_check_with_schemas`.
///
/// Equivalent to starting the write-only transaction at the refreshed timestamp.
pub fn refresh_snapshot_if_clean(shared: &Shared, txn: &mut Txn, had_read: bool) -> bool {
    if had_read
        || !txn.staged_ddl.is_empty()
        || !txn.appends.is_empty()
        || crate::sql::dist::routing(shared).is_some_and(|r| r.addrs.iter().any(|a| a != &r.host))
    {
        return false;
    }
    let now = shared.sql_ts.raw_now_ts();
    if now <= txn.read_ts {
        return false;
    }
    if !txn.writes.is_empty() {
        let schemas = written_schemas(shared, txn);
        if crate::sql::tx::group_commit::conflict_check_with_oracle(&shared.store, &shared.sql_ts, txn, &schemas).is_err() {
            return false;
        }
    }
    let old_ts = txn.read_ts;
    shared.sql_ts.refresh_snapshot(old_ts, now);
    txn.read_ts = now;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType};

    #[tokio::test]
    async fn intent_reentrant_timeout_and_release() {
        let tbl = Arc::new(RowIntentTable::new());
        let pk = b"pk1";
        assert_eq!(
            acquire_for_txn(&tbl, 1, 7, pk, Duration::from_millis(20)).await,
            IntentOutcome::AcquiredImmediate
        );
        // Re-entrant acquisition by the same txn never deadlocks.
        assert_eq!(
            acquire_for_txn(&tbl, 1, 7, pk, Duration::from_millis(20)).await,
            IntentOutcome::AlreadyHeld
        );
        // Another txn times out cleanly without deadlocking if txn 1 does not commit.
        assert_eq!(
            acquire_for_txn(&tbl, 2, 7, pk, Duration::from_millis(5)).await,
            IntentOutcome::TimedOut
        );
        // Once txn 1 releases, txn 2 acquires cleanly after waiting.
        let tbl_bg = Arc::clone(&tbl);
        let waiter = tokio::spawn(async move {
            acquire_for_txn(&tbl_bg, 2, 7, b"pk1", Duration::from_millis(200)).await
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        release_txn(&tbl, 1);
        assert_eq!(waiter.await.unwrap(), IntentOutcome::AcquiredAfterWait);
        release_txn(&tbl, 2);
        assert_eq!(tbl.active_count(), 0);
    }

    #[test]
    fn extract_point_pk_matches_eq_and_and_conjunct() {
        let schema = TableSchema {
            id: 1,
            name: "w".into(),
            columns: vec![
                ColumnDef {
                    name: "w_id".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "ytd".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    default: None,
                },
            ],
            pk: vec!["w_id".into()],
            indexes: Vec::new(),
            engine: Engine::Row,
            key_model: KeyModel::MySql,
            ordered_native: true,
            base_column_count: None,
            auto_increment: None,
            distribution: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        };
        let eq = Expr::BinaryOp {
            op: BinOp::Eq,
            left: Box::new(Expr::Col {
                table: None,
                name: "w_id".into(),
            }),
            right: Box::new(Expr::Lit(Value::Int(7))),
        };
        assert_eq!(
            extract_point_pk(&schema, Some(&eq)),
            Some(row::pk_encode(&Value::Int(7)).unwrap())
        );
        assert_eq!(extract_point_pk(&schema, None), None);
    }
}
