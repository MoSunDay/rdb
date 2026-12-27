//! Zero-clone parameterized SQL fast path (`19-1`).
//!
//! Executes cached `&Statement` directly against `&[Value]` (zero `Statement::clone`,
//! zero `bind_placeholders` tree rewrite) for point-PK integer UPDATE (1..=4 cols),
//! single-row positional INSERT, and point-PK SELECT.

use crate::sql::exec::expr::coerce;
use crate::sql::exec::write_apply::{self, FastIntOp, RowWrite};
use crate::sql::exec::{is_sql_mutating, txn_ddl, ColMeta, ExecOutcome, SqlSession};
use crate::sql::parse::ast::{
    BinOp, ConflictAction, Expr, IndexHint, InsertSource, Query, SelectItem, Statement, TableRef,
};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{SqlType, Value};
use crate::sql::tx;
use crate::state::Shared;

#[inline]
fn next_param<'a>(params: &'a [Value], cursor: &mut usize) -> Option<&'a Value> {
    let v = params.get(*cursor)?;
    *cursor += 1;
    Some(v)
}

#[inline]
fn resolve_value_ref<'a>(expr: &'a Expr, params: &'a [Value], cursor: &mut usize) -> Option<&'a Value> {
    match expr {
        Expr::Lit(v) => Some(v),
        Expr::Placeholder => next_param(params, cursor),
        Expr::IndexedPlaceholder(idx) => idx.checked_sub(1).and_then(|i| params.get(i)),
        _ => None,
    }
}

#[inline]
fn resolve_i64(expr: &Expr, params: &[Value], cursor: &mut usize) -> Option<i64> {
    match expr {
        Expr::Lit(Value::Int(n)) => Some(*n),
        Expr::Placeholder => match next_param(params, cursor) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        },
        Expr::IndexedPlaceholder(idx) => match idx.checked_sub(1).and_then(|i| params.get(i)) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        },
        Expr::Neg(inner) => resolve_i64(inner, params, cursor).and_then(i64::checked_neg),
        _ => None,
    }
}

#[inline]
fn cluster_spans_remote(shared: &Shared) -> bool {
    crate::sql::dist::routing(shared).is_some_and(|r| r.addrs.iter().any(|a| a != &r.host))
}

#[inline]
fn encode_int_pk(pk_id: i64) -> Vec<u8> {
    let mut pk = Vec::with_capacity(9);
    pk.push(0x02);
    pk.extend_from_slice(&((pk_id as u64) ^ (1u64 << 63)).to_be_bytes());
    pk
}

/// Attempt zero-clone parameterized execution of `stmt` with `params`.
/// Returns `Ok(None)` when outside fast shapes (caller falls back to full bind + execute).
pub async fn try_execute_param_fast(
    shared: &Shared,
    sess: &mut SqlSession,
    stmt: &Statement,
    params: &[Value],
) -> SqlResult<Option<ExecOutcome>> {
    if sess.pragmas.query_only && is_sql_mutating(stmt) && !matches!(stmt, Statement::Commit) {
        return Err(SqlError::new(
            ErrorCode::Unknown,
            "attempt to write a readonly database (query_only)",
        ));
    }
    if cluster_spans_remote(shared) || sess.txn.as_ref().is_some_and(|t| !t.bulk_deletes.is_empty()) {
        return Ok(None);
    }
    match stmt {
        Statement::Update { table, assignments, filter, order_by, limit, returning, or_ignore } => {
            if !order_by.is_empty() || limit.is_some() || !returning.is_empty()
                || *or_ignore || assignments.is_empty() || assignments.len() > 4
            {
                return Ok(None);
            }
            try_param_update(shared, sess, table, assignments, filter.as_ref(), params).await
        }
        Statement::Insert {
            table, columns, source: InsertSource::Values(rows),
            conflict: ConflictAction::Error, returning,
        } => {
            if rows.len() != 1 || !returning.is_empty() {
                return Ok(None);
            }
            try_param_insert(shared, sess, table, columns, &rows[0], params).await
        }
        Statement::Select(q) if sess.pending_elr.is_none() => try_param_point_select(shared, sess, q, params),
        _ => Ok(None),
    }
}

async fn try_param_update(
    shared: &Shared,
    sess: &mut SqlSession,
    table: &str,
    assignments: &[(String, Expr)],
    filter: Option<&Expr>,
    params: &[Value],
) -> SqlResult<Option<ExecOutcome>> {
    let Some(schema) = txn_ddl::lookup_effective_arc(shared, sess.txn.as_ref(), table)? else {
        return Ok(None);
    };
    if !schema.ordered_native || schema.engine.is_columnar()
        || !schema.checks.is_empty() || !schema.foreign_keys.is_empty()
        || crate::sql::exec::trigger::has_triggers_for(
            shared, sess, &schema.name, crate::sql::storage::constraints_schema::TriggerEvent::Update,
        )
    {
        return Ok(None);
    }
    let pk_indices = schema.pk_indices();
    if pk_indices.len() != 1 || schema.columns[pk_indices[0]].sql_type != SqlType::Int {
        return Ok(None);
    }
    // Evaluate assignments FIRST in left-to-right order so positional `?` matches `bind_stmt`.
    let mut cursor = 0usize;
    let mut ops = [(0usize, FastIntOp::Set(0)); 4];
    for (slot, (col_in, expr)) in ops.iter_mut().zip(assignments.iter()) {
        let Some(col_idx) = schema.column_index(col_in) else { return Ok(None); };
        if col_idx == pk_indices[0] || schema.columns[col_idx].sql_type != SqlType::Int {
            return Ok(None);
        }
        let col_name = &schema.columns[col_idx].name;
        if schema.indexes.iter().any(|ix| {
            ix.predicate.is_some()
                || ix.column.eq_ignore_ascii_case(col_name)
                || ix.columns.iter().any(|c| c.expr_sql.is_some() || c.name.eq_ignore_ascii_case(col_name))
        }) {
            return Ok(None);
        }
        let op = if let Some(v) = resolve_i64(expr, params, &mut cursor) {
            FastIntOp::Set(v)
        } else if let Expr::BinaryOp { op, left, right } = expr {
            if !matches!(op, BinOp::Add | BinOp::Sub) { return Ok(None); }
            match left.as_ref() {
                Expr::Col { table: None, name } if name.eq_ignore_ascii_case(col_name) => {
                    let Some(d) = resolve_i64(right, params, &mut cursor) else { return Ok(None); };
                    if matches!(op, BinOp::Add) { FastIntOp::Add(d) } else { FastIntOp::Sub(d) }
                }
                _ => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        *slot = (col_idx, op);
    }
    let pk_col = &schema.columns[pk_indices[0]].name;
    let Some(Expr::BinaryOp { op: BinOp::Eq, left, right }) = filter else { return Ok(None); };
    let pk_id = match (left.as_ref(), right.as_ref()) {
        (Expr::Col { table: None, name }, rhs) if name.eq_ignore_ascii_case(pk_col) => {
            let Some(v) = resolve_i64(rhs, params, &mut cursor) else { return Ok(None); };
            v
        }
        (lhs, Expr::Col { table: None, name }) if name.eq_ignore_ascii_case(pk_col) => {
            let Some(v) = resolve_i64(lhs, params, &mut cursor) else { return Ok(None); };
            v
        }
        _ => return Ok(None),
    };
    if let Some(txn) = sess.txn.as_mut() {
        tx::session::cache_schema(txn, &schema);
    }
    let Some(out) = write_apply::apply_fast_point_int_updates(
        shared, sess, &schema, pk_id, &ops[..assignments.len()],
    ).await? else {
        return Ok(None);
    };
    if let ExecOutcome::Affected(n) = out {
        sess.last_row_count = n as i64;
        sess.total_changes = sess.total_changes.saturating_add(n as i64);
    }
    Ok(Some(out))
}

async fn try_param_insert(
    shared: &Shared,
    sess: &mut SqlSession,
    table: &str,
    columns: &[String],
    row_exprs: &[Expr],
    params: &[Value],
) -> SqlResult<Option<ExecOutcome>> {
    let Some(schema) = txn_ddl::lookup_effective_arc(shared, sess.txn.as_ref(), table)? else {
        return Ok(None);
    };
    if !schema.ordered_native || schema.engine.is_columnar()
        || !schema.checks.is_empty() || !schema.foreign_keys.is_empty()
        || schema.auto_increment.is_some() || !columns.is_empty()
        || row_exprs.len() != schema.columns.len()
        || schema.indexes.iter().any(|ix| ix.unique)
        || crate::sql::exec::trigger::has_triggers_for(
            shared, sess, &schema.name, crate::sql::storage::constraints_schema::TriggerEvent::Insert,
        )
    {
        return Ok(None);
    }
    let pk_indices = schema.pk_indices();
    if pk_indices.len() != 1 || schema.columns[pk_indices[0]].sql_type != SqlType::Int {
        return Ok(None);
    }
    let mut cursor = 0usize;
    let mut vals = Vec::with_capacity(schema.columns.len());
    for (expr, col) in row_exprs.iter().zip(&schema.columns) {
        let Some(raw_v) = resolve_value_ref(expr, params, &mut cursor) else { return Ok(None); };
        let coerced = if matches!(raw_v, Value::Null) {
            if !col.nullable { return Ok(None); }
            Value::Null
        } else {
            match coerce(raw_v.clone(), col.sql_type) {
                Ok(v) => v,
                Err(_) => return Ok(None),
            }
        };
        vals.push(coerced);
    }
    let Value::Int(pk_id) = vals[pk_indices[0]] else { return Ok(None); };
    let pk = encode_int_pk(pk_id);
    let read_ts = sess.txn.as_ref().map_or_else(|| crate::sql::tx::pipeline_elr::session_read_ts(shared, sess), |t| t.read_ts);
    if let Some(txn) = sess.txn.as_mut() {
        let existing = if let Some(staged) = txn.writes.get(&(schema.id, pk.clone())) {
            matches!(staged, tx::TxnWrite::Row(_))
        } else {
            write_apply::read_point_row_fast(shared, &schema, &pk, read_ts)?.is_some()
        };
        if existing {
            return Err(SqlError::new(
                ErrorCode::DupEntry,
                format!("Duplicate entry '{pk_id}' for key '{}.PRIMARY'", schema.name),
            ));
        }
        tx::session::stage_upsert_arc_pk(txn, &schema, pk, vals, None)?;
        sess.last_row_count = 1;
        sess.total_changes = sess.total_changes.saturating_add(1);
        return Ok(Some(ExecOutcome::Affected(1)));
    }
    if write_apply::read_point_row_fast(shared, &schema, &pk, read_ts)?.is_some() {
        return Err(SqlError::new(
            ErrorCode::DupEntry,
            format!("Duplicate entry '{pk_id}' for key '{}.PRIMARY'", schema.name),
        ));
    }
    let writes = vec![RowWrite { deletes: Vec::new(), put: Some(vals) }];
    let out = write_apply::apply_writes(shared, sess, &schema, writes, read_ts, 1).await?;
    if let ExecOutcome::Affected(n) = out {
        sess.last_row_count = n as i64;
        sess.total_changes = sess.total_changes.saturating_add(n as i64);
    }
    Ok(Some(out))
}

fn try_param_point_select(
    shared: &Shared,
    sess: &mut SqlSession,
    q: &Query,
    params: &[Value],
) -> SqlResult<Option<ExecOutcome>> {
    if !q.group_by.is_empty() || q.having.is_some() || !q.order_by.is_empty()
        || q.distinct || q.limit.is_some() || q.lock.is_some()
    {
        return Ok(None);
    }
    let TableRef::Table { name: table, alias, index_hint: IndexHint::Auto } = &q.from else {
        return Ok(None);
    };
    let Some(schema) = txn_ddl::lookup_effective_arc(shared, sess.txn.as_ref(), table)? else {
        return Ok(None);
    };
    if !schema.ordered_native || schema.engine.is_columnar() {
        return Ok(None);
    }
    let pk_indices = schema.pk_indices();
    if pk_indices.len() != 1 || schema.columns[pk_indices[0]].sql_type != SqlType::Int {
        return Ok(None);
    }
    let pk_idx = pk_indices[0];
    let pk_col = &schema.columns[pk_idx].name;
    let qual = alias.as_deref().unwrap_or(table);
    let mut proj: Vec<(usize, ColMeta)> = Vec::with_capacity(q.items.len());
    for item in &q.items {
        match item {
            SelectItem::Wildcard => {
                for (i, c) in schema.columns.iter().enumerate() {
                    proj.push((i, ColMeta {
                        table: schema.name.clone(), name: c.name.clone(),
                        sql_type: c.sql_type, nullable: c.nullable, primary: i == pk_idx,
                    }));
                }
            }
            SelectItem::Expr { expr: Expr::Col { table: t, name }, alias: col_alias }
                if t.as_deref().is_none_or(|qn| qn.eq_ignore_ascii_case(qual)) =>
            {
                let Some(ci) = schema.column_index(name) else { return Ok(None); };
                let c = &schema.columns[ci];
                proj.push((ci, ColMeta {
                    table: schema.name.clone(),
                    name: col_alias.clone().unwrap_or_else(|| c.name.clone()),
                    sql_type: c.sql_type, nullable: c.nullable, primary: ci == pk_idx,
                }));
            }
            _ => return Ok(None),
        }
    }
    let Some(Expr::BinaryOp { op: BinOp::Eq, left, right }) = q.filter.as_ref() else {
        return Ok(None);
    };
    let matches_pk = |t: &Option<String>, n: &str| {
        n.eq_ignore_ascii_case(pk_col)
            && t.as_deref().is_none_or(|qn| qn.eq_ignore_ascii_case(qual))
    };
    let mut cursor = 0usize;
    let pk_id = match (left.as_ref(), right.as_ref()) {
        (Expr::Col { table: t, name }, rhs) if matches_pk(t, name) => {
            let Some(v) = resolve_i64(rhs, params, &mut cursor) else { return Ok(None); };
            v
        }
        (lhs, Expr::Col { table: t, name }) if matches_pk(t, name) => {
            let Some(v) = resolve_i64(lhs, params, &mut cursor) else { return Ok(None); };
            v
        }
        _ => return Ok(None),
    };
    if sess.txn.is_some() {
        sess.txn_had_read = true;
    }
    let read_ts = sess.txn.as_ref().map_or_else(|| crate::sql::tx::pipeline_elr::session_read_ts(shared, sess), |t| t.read_ts);
    let pk = encode_int_pk(pk_id);
    let row_opt = if let Some(txn) = sess.txn.as_ref() {
        if let Some(staged) = txn.writes.get(&(schema.id, pk.clone())) {
            match staged {
                tx::TxnWrite::Row(r) => Some(r.clone()),
                tx::TxnWrite::Tombstone => None,
            }
        } else {
            write_apply::read_point_row_fast(shared, &schema, &pk, read_ts)?
        }
    } else {
        write_apply::read_point_row_fast(shared, &schema, &pk, read_ts)?
    };
    let columns: Vec<ColMeta> = proj.iter().map(|(_, cm)| cm.clone()).collect();
    let rows = match row_opt {
        Some(vals) => vec![proj.iter().map(|(i, _)| vals[*i].clone()).collect()],
        None => Vec::new(),
    };
    sess.last_row_count = -1;
    Ok(Some(ExecOutcome::Rows { columns, rows }))
}

#[cfg(test)]
#[path = "param_fast_tests.rs"]
mod tests;
