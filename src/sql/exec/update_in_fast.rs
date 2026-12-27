//! Index-direct `UPDATE tbl SET ... WHERE <pk_col> IN (...)` fast path (`30-3`).
//!
//! Eliminates full-table scan on single-column PK `IN (...)` (and `=`) updates by
//! deduplicating/encoding literal PK keys, fetching only matched rows in 512-key
//! `multi_get_physical_bytes` chunks, applying expressions with full `NOT NULL` /
//! `CHECK` / `UNIQUE` / secondary-index / MVCC validation, and committing via
//! `write_apply::apply_writes` in ONE atomic `WriteBatch` (`1x fdatasync`, `RPO=0`).
//! Complex predicates, subqueries, triggers, FK constraints, PK moves, `RETURNING`,
//! `ORDER BY`, `LIMIT`, `OR IGNORE`, or multi-node clusters fall back losslessly.

use std::collections::HashSet;

use crate::sql::exec::delete_fast::has_any_referencing_fk;
use crate::sql::exec::write::{apply_assignments, apply_writes, single_table_scope, RowWrite};
use crate::sql::exec::write_apply::cluster_spans_remote;
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index;
use crate::sql::parse::ast::{BinOp, Expr, LimitValue, OrderKey, SelectItem};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::latest;
use crate::sql::storage::row;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::sql::tx::TxnWrite;
use crate::state::Shared;
use crate::store;

const MGET_CHUNK: usize = 512;

fn col_matches_pk(schema: &TableSchema, table: &Option<String>, name: &str) -> bool {
    if schema.pk.len() != 1 || !schema.pk[0].eq_ignore_ascii_case(name) {
        return false;
    }
    table.as_deref().is_none_or(|t| t.eq_ignore_ascii_case(&schema.name))
}

fn eval_const_pk_lit(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Lit(v) => Some(v.clone()),
        Expr::Neg(inner) => match inner.as_ref() {
            Expr::Lit(Value::Int(n)) => n.checked_neg().map(Value::Int),
            Expr::Lit(Value::Double(f)) => Some(Value::Double(-*f)),
            _ => None,
        },
        _ => None,
    }
}

fn exact_pk_value_matches_type(val: &Value, ty: SqlType) -> bool {
    matches!(
        (val, ty),
        (Value::Int(_), SqlType::Int)
            | (Value::Str(_), SqlType::VarChar)
            | (Value::Bool(_), SqlType::Bool)
            | (Value::Double(_), SqlType::Double)
    )
}

/// Extract sorted, deduplicated encoded primary keys from `WHERE <pk_col> IN (lit1, ...)`
/// or `WHERE <pk_col> = lit` on a single-column PK table. Returns `Ok(None)` if the filter
/// does not strictly match literal PK lookups (triggering lossless general fallback).
pub(crate) fn extract_pk_in_keys(
    schema: &TableSchema,
    filter: &Expr,
) -> SqlResult<Option<Vec<Vec<u8>>>> {
    if schema.pk.len() != 1 {
        return Ok(None);
    }
    let Some(pk_idx) = schema.column_index(&schema.pk[0]) else {
        return Ok(None);
    };
    let pk_type = schema.columns[pk_idx].sql_type;

    let raw_vals: Vec<Value> = match filter {
        Expr::InList { expr, list, negated: false } => {
            let Expr::Col { table, name } = expr.as_ref() else { return Ok(None) };
            if !col_matches_pk(schema, table, name) {
                return Ok(None);
            }
            let mut vals = Vec::with_capacity(list.len());
            for item in list {
                let Some(v) = eval_const_pk_lit(item) else { return Ok(None) };
                if matches!(v, Value::Null) {
                    continue;
                }
                if !exact_pk_value_matches_type(&v, pk_type) {
                    return Ok(None);
                }
                vals.push(v);
            }
            vals
        }
        Expr::BinaryOp { op: BinOp::Eq, left, right } => {
            let lit_expr = match (left.as_ref(), right.as_ref()) {
                (Expr::Col { table, name }, rhs) if col_matches_pk(schema, table, name) => rhs,
                (lhs, Expr::Col { table, name }) if col_matches_pk(schema, table, name) => lhs,
                _ => return Ok(None),
            };
            let Some(v) = eval_const_pk_lit(lit_expr) else { return Ok(None) };
            if matches!(v, Value::Null) {
                Vec::new()
            } else if exact_pk_value_matches_type(&v, pk_type) {
                vec![v]
            } else {
                return Ok(None);
            }
        }
        _ => return Ok(None),
    };

    let mut seen: HashSet<Vec<u8>> = HashSet::with_capacity(raw_vals.len());
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(raw_vals.len());
    for v in raw_vals {
        let encoded = crate::sql::storage::codec::encode_key(&v).map_err(SqlError::from)?;
        if seen.insert(encoded.clone()) {
            keys.push(encoded);
        }
    }
    keys.sort_unstable();
    Ok(Some(keys))
}

fn expr_has_subquery(e: &Expr) -> bool {
    match e {
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::Correlated { .. } => true,
        Expr::BinaryOp { left, right, .. } => expr_has_subquery(left) || expr_has_subquery(right),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } => expr_has_subquery(x),
        Expr::InList { expr, list, .. } => expr_has_subquery(expr) || list.iter().any(expr_has_subquery),
        Expr::InHashSet { expr, .. } => expr_has_subquery(expr),
        Expr::Between { expr, low, high, .. } => {
            expr_has_subquery(expr) || expr_has_subquery(low) || expr_has_subquery(high)
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            expr_has_subquery(expr) || expr_has_subquery(pattern)
        }
        Expr::Case { operand, branches, else_expr } => {
            operand.as_deref().is_some_and(expr_has_subquery)
                || branches.iter().any(|(w, t)| expr_has_subquery(w) || expr_has_subquery(t))
                || else_expr.as_deref().is_some_and(expr_has_subquery)
        }
        Expr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_has_subquery),
        Expr::Cast { expr, .. } => expr_has_subquery(expr),
        Expr::Func { args, .. } => args.iter().any(expr_has_subquery),
        _ => false,
    }
}

/// Attempt index-direct `UPDATE tbl SET ... WHERE <pk_col> IN (...)` via batched `mget`.
/// Returns `Ok(Some(ExecOutcome))` if handled, or `Ok(None)` for lossless general fallback.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_fast_pk_in_update(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    assignments: &[(String, Expr)],
    filter: Option<&Expr>,
    order_by: &[OrderKey],
    limit: Option<&LimitValue>,
    returning: &[SelectItem],
    or_ignore: bool,
) -> SqlResult<Option<ExecOutcome>> {
    if !order_by.is_empty()
        || limit.is_some()
        || !returning.is_empty()
        || or_ignore
        || assignments.is_empty()
        || !schema.ordered_native
        || schema.engine.is_columnar()
        || schema.pk.len() != 1
        || cluster_spans_remote(shared)
    {
        return Ok(None);
    }
    let Some(filter) = filter else { return Ok(None) };
    // Any trigger, FK constraint, vector index, PK mutation, or subquery falls back cleanly.
    if crate::sql::exec::trigger::has_triggers_for(
        shared,
        sess,
        &schema.name,
        crate::sql::storage::constraints_schema::TriggerEvent::Update,
    ) {
        return Ok(None);
    }
    if sess.pragmas.foreign_keys
        && (!schema.foreign_keys.is_empty()
            || has_any_referencing_fk(shared, sess.txn.as_ref(), &schema.name))
    {
        return Ok(None);
    }
    if schema.indexes.iter().any(|ix| ix.vector.is_some()) {
        return Ok(None);
    }
    let pk_col = &schema.pk[0];
    if assignments.iter().any(|(c, e)| c.eq_ignore_ascii_case(pk_col) || expr_has_subquery(e)) {
        return Ok(None);
    }

    let Some(mut pk_keys) = extract_pk_in_keys(schema, filter)? else {
        return Ok(None);
    };
    if pk_keys.is_empty() {
        return Ok(Some(ExecOutcome::Affected(0)));
    }

    let read_ts = sess.txn.as_ref().map(|t| t.read_ts).unwrap_or_else(|| {
        shared.sql_ts.sync_cursor_frontier();
        crate::sql::tx::pipeline_elr::session_read_ts(shared, sess)
    });
    let mut matched: Vec<(Vec<u8>, Vec<Value>)> = Vec::with_capacity(pk_keys.len());
    if let Some(txn) = sess.txn.as_ref() {
        let mut keep = Vec::with_capacity(pk_keys.len());
        for pk in pk_keys {
            if let Some(w) = txn.writes.get(&(schema.id, pk.clone())) {
                if let TxnWrite::Row(vals) = w {
                    matched.push((pk, vals.clone()));
                }
            } else {
                keep.push(pk);
            }
        }
        pk_keys = keep;
    }

    let shadow_ok = !shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id);
    for chunk in pk_keys.chunks(MGET_CHUNK) {
        let shadow_keys: Vec<Vec<u8>> =
            chunk.iter().map(|pk| latest::latest_key(schema.id, pk)).collect();
        let fetched =
            store::multi_get_physical_published_bytes(&shared.store, &shadow_keys).map_err(SqlError::from)?;
        for (pk, raw_opt) in chunk.iter().zip(fetched) {
            let row_opt = match raw_opt {
                Some(raw) => match latest::decode_shadow(&raw) {
                    Some((ts, ver)) if ts <= read_ts => {
                        if ver.first().copied() == Some(row::HEADER_TOMBSTONE) {
                            None
                        } else {
                            let (_, vals) = row::decode_version(schema, ver).map_err(SqlError::from)?;
                            Some(vals)
                        }
                    }
                    _ => index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                        .map_err(SqlError::from)?,
                },
                None if shadow_ok => None,
                None => index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                    .map_err(SqlError::from)?,
            };
            if let Some(vals) = row_opt {
                matched.push((pk.clone(), vals));
            }
        }
    }

    if matched.is_empty() {
        return Ok(Some(ExecOutcome::Affected(0)));
    }
    let scope = single_table_scope(schema);
    let matched_len = matched.len();
    let mut writes: Vec<RowWrite> = Vec::with_capacity(matched_len);
    for (pk, old) in matched {
        let new = apply_assignments(schema, &scope, &old, assignments)?;
        if new == old {
            continue;
        }
        writes.push(RowWrite { deletes: vec![(pk, old)], put: Some(new) });
    }
    if writes.is_empty() {
        let n = if sess.strict_pk { matched_len as u64 } else { 0 };
        return Ok(Some(ExecOutcome::Affected(n)));
    }
    let affected = if sess.strict_pk { matched_len } else { writes.len() } as u64;
    let out = apply_writes(shared, sess, schema, writes, read_ts, affected).await?;
    Ok(Some(out))
}
