//! Zero-overhead autocommit PK point and dense integer PK range fast path (`06-3`).
//!
//! Fires only for plain single-table, non-txn, non-join, non-aggregate, non-distinct,
//! non-locking `SELECT <cols> FROM <table> WHERE pk = <lit>` or
//! `WHERE pk BETWEEN <lo> AND <hi> [ORDER BY pk ASC] [LIMIT K]` queries with no
//! subqueries or session functions — skipping AST cloning (`rewrite_query`,
//! `bind_query`), duplicate catalog lookups, `FromScope` HashMap construction,
//! redundant WHERE re-evaluation, and 32-shard MemTable merge scans.

use crate::sql::exec::expr::coerce;
use crate::sql::exec::ColMeta;
use crate::sql::parse::ast::{BinOp, Expr, Query, SelectItem, TableRef};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::storage::catalog;
use crate::sql::storage::latest::{decode_shadow, latest_key};
use crate::sql::storage::row;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::state::Shared;
use crate::store::{ops, Store};

const MAX_DENSE_MGET_SPAN: i64 = 256;

fn eval_const_lit(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Lit(v) => Some(v.clone()),
        Expr::Neg(inner) => match eval_const_lit(inner)? {
            Value::Int(i) => i.checked_neg().map(Value::Int),
            Value::Double(d) => Some(Value::Double(-d)),
            _ => None,
        },
        _ => None,
    }
}

fn col_matches(expr: &Expr, pk_name: &str, alias: Option<&str>, tbl_name: &str) -> bool {
    match expr {
        Expr::Col { table, name } => {
            name.eq_ignore_ascii_case(pk_name)
                && match table {
                    None => true,
                    Some(t) => {
                        t.eq_ignore_ascii_case(alias.unwrap_or(tbl_name))
                            || t.eq_ignore_ascii_case(tbl_name)
                    }
                }
        }
        _ => false,
    }
}

fn resolve_projection(
    items: &[SelectItem],
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<(Vec<ColMeta>, Vec<usize>)> {
    let mut metas = Vec::with_capacity(items.len());
    let mut idxs = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Wildcard => {
                for (i, c) in schema.columns.iter().enumerate() {
                    if c.name == "_rdb_rowid" {
                        continue;
                    }
                    metas.push(ColMeta {
                        table: schema.name.clone(),
                        name: c.name.clone(),
                        sql_type: c.sql_type,
                        nullable: c.nullable,
                        primary: schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name)),
                    });
                    idxs.push(i);
                }
            }
            SelectItem::Expr {
                expr: Expr::Col { table, name },
                alias: col_alias,
            } => {
                if let Some(t) = table {
                    if !t.eq_ignore_ascii_case(alias.unwrap_or(&schema.name))
                        && !t.eq_ignore_ascii_case(&schema.name)
                    {
                        return None;
                    }
                }
                let idx = schema.column_index(name)?;
                let c = &schema.columns[idx];
                metas.push(ColMeta {
                    table: schema.name.clone(),
                    name: col_alias.clone().unwrap_or_else(|| c.name.clone()),
                    sql_type: c.sql_type,
                    nullable: c.nullable,
                    primary: schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name)),
                });
                idxs.push(idx);
            }
            _ => return None,
        }
    }
    Some((metas, idxs))
}

fn project_row(values: Vec<Value>, idxs: &[usize]) -> Vec<Value> {
    let mut out = Vec::with_capacity(idxs.len());
    for &i in idxs {
        out.push(values.get(i).cloned().unwrap_or(Value::Null));
    }
    out
}

fn try_point_pk(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lit: &Value,
    idxs: &[usize],
) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let pk_idx = schema.column_index(&schema.pk[0])?;
    let coerced = coerce(lit.clone(), schema.columns[pk_idx].sql_type).ok()?;
    if matches!(coerced, Value::Null) {
        return Some(Ok(Vec::new()));
    }
    let pk_bytes = row::pk_encode(&coerced).ok()?;
    let sk = latest_key(schema.id, &pk_bytes);
    let buf = match ops::get_physical(store, &sk) {
        Ok(Some(b)) => b,
        Ok(None) => return None, // fall back to MVCC path for unshadowed/missing rows
        Err(e) => return Some(Err(SqlError::from(e))),
    };
    let (ts, raw) = decode_shadow(&buf)?;
    if ts > read_ts || row::is_prepared(raw) {
        return None;
    }
    match row::decode_version(schema, raw) {
        Ok((h, vals)) if h == row::HEADER_LIVE => Some(Ok(vec![project_row(vals, idxs)])),
        Ok(_) => Some(Ok(Vec::new())),
        Err(e) => Some(Err(SqlError::from(e))),
    }
}

#[allow(clippy::too_many_arguments)]
fn try_dense_int_range(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: i64,
    hi: i64,
    limit: Option<usize>,
    idxs: &[usize],
) -> Option<SqlResult<Vec<Vec<Value>>>> {
    if lo > hi {
        return Some(Ok(Vec::new()));
    }
    let span = hi.checked_sub(lo)?;
    if span > MAX_DENSE_MGET_SPAN {
        return None;
    }
    let count = (span as usize) + 1;
    let mut keys = Vec::with_capacity(count);
    for pk_val in lo..=hi {
        let pk_bytes = row::pk_encode(&Value::Int(pk_val)).ok()?;
        keys.push(latest_key(schema.id, &pk_bytes));
    }
    let found = match crate::store::multi_get_physical(store, &keys) {
        Ok(v) => v,
        Err(e) => return Some(Err(SqlError::from(e))),
    };
    let cap = limit.map_or(count, |l| l.min(count));
    let mut out = Vec::with_capacity(cap);
    for entry in found {
        let Some(buf) = entry else {
            continue;
        };
        let (ts, raw) = decode_shadow(&buf)?;
        if ts > read_ts || row::is_prepared(raw) {
            return None;
        }
        match row::decode_version(schema, raw) {
            Ok((h, vals)) if h == row::HEADER_LIVE => {
                out.push(project_row(vals, idxs));
                if let Some(lim) = limit {
                    if out.len() >= lim {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Some(Err(SqlError::from(e))),
        }
    }
    Some(Ok(out))
}

/// Attempt zero-overhead single-table autocommit PK point/range execution.
/// Returns `None` for any non-matching query so the general SQL pipeline handles it.
pub type FastSelectOut = SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)>;

pub fn try_fast_select(shared: &Shared, read_ts: u64, q: &Query) -> Option<FastSelectOut> {
    if q.distinct
        || !q.group_by.is_empty()
        || q.having.is_some()
        || q.lock.is_some()
        || q.offset != crate::sql::parse::ast::LimitValue::Const(0)
    {
        return None;
    }
    let TableRef::Table {
        name,
        alias,
        index_hint,
    } = &q.from
    else {
        return None;
    };
    if !matches!(index_hint, crate::sql::parse::ast::IndexHint::Auto) {
        return None;
    }
    if crate::sql::dist::gather::headline(shared, &q.from).is_some() {
        return None;
    }
    let schema = match catalog::lookup(shared, name) {
        Ok(Some(s)) => s,
        _ => return None,
    };
    if !schema.ordered_native || schema.engine.is_columnar() || schema.pk.len() != 1 {
        return None;
    }
    let (metas, idxs) = resolve_projection(&q.items, &schema, alias.as_deref())?;
    let pk_name = &schema.pk[0];
    let filter = q.filter.as_ref()?;
    let limit = match &q.limit {
        Some(e) => Some(limit_u64(e).ok()? as usize),
        None => None,
    };

    // Case 1: WHERE pk = <lit>
    if q.order_by.is_empty() {
        if let Expr::BinaryOp {
            left,
            op: BinOp::Eq,
            right,
        } = filter
        {
            let lit = if col_matches(left, pk_name, alias.as_deref(), &schema.name) {
                eval_const_lit(right)
            } else if col_matches(right, pk_name, alias.as_deref(), &schema.name) {
                eval_const_lit(left)
            } else {
                None
            };
            if let Some(v) = lit {
                if limit == Some(0) {
                    return Some(Ok((metas, Vec::new())));
                }
                return Some(
                    try_point_pk(&shared.store, &schema, read_ts, &v, &idxs)?.map(|r| (metas, r)),
                );
            }
        }
    }

    // Case 2: WHERE pk BETWEEN <lo> AND <hi> [ORDER BY pk ASC] [LIMIT K]
    let order_ok = q.order_by.is_empty()
        || (q.order_by.len() == 1
            && q.order_by[0].asc
            && col_matches(&q.order_by[0].expr, pk_name, alias.as_deref(), &schema.name));
    if !order_ok {
        return None;
    }
    let pk_idx = schema.column_index(pk_name)?;
    if schema.columns[pk_idx].sql_type != SqlType::Int {
        return None;
    }
    if let Expr::Between {
        expr,
        low,
        high,
        negated: false,
    } = filter
    {
        if col_matches(expr, pk_name, alias.as_deref(), &schema.name) {
            if let (Some(Value::Int(lo)), Some(Value::Int(hi))) =
                (eval_const_lit(low), eval_const_lit(high))
            {
                if limit == Some(0) {
                    return Some(Ok((metas, Vec::new())));
                }
                return Some(
                    try_dense_int_range(&shared.store, &schema, read_ts, lo, hi, limit, &idxs)?
                        .map(|r| (metas, r)),
                );
            }
        }
    }
    None
}
