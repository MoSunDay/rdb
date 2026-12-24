//! Batched PK lookup helper extracted from `scan.rs` to keep every modified
//! file strictly `<= 800` lines.

use std::collections::{BTreeMap, HashSet};

use crate::sql::index;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::store::{ops, Store};

use super::{keyspace_estimate, INTERVAL_WALK_MIN_KEYS};

pub(crate) fn rows_by_pks(
    store: &Store,
    schema: &TableSchema,
    pks: &[Vec<u8>],
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    if pks.len() <= 1 {
        let mut rows = Vec::with_capacity(pks.len());
        for pk in pks {
            if let Some(values) =
                index::visible_row_at_pk(store, schema, pk, read_ts).map_err(SqlError::from)?
            {
                rows.push(values);
            }
        }
        return Ok(rows);
    }
    if schema.ordered_native && pks.len() <= 8192 {
        return rows_by_pks_mget(store, schema, pks, read_ts);
    }
    let mut best: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    if pks.len() > 64 && schema.ordered_native {
        let wanted: HashSet<&[u8]> = pks.iter().map(Vec::as_slice).collect();
        let lo = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
        let hi = crate::store::key_upper_bound(&lo).unwrap_or_default();
        ops::for_each_range(store, &lo, &hi, &mut |key, val| {
            if let Some((tid, pk, ts)) =
                crate::storage_port::keyspace::parse_ordered_row_key_ref(key)
            {
                if tid == schema.id
                    && ts <= read_ts
                    && !row::is_prepared(val)
                    && wanted.contains(pk)
                    && !best.contains_key(pk)
                {
                    best.insert(pk.to_vec(), val.to_vec());
                }
            }
            true
        })
        .map_err(SqlError::from)?;
    } else if pks.len() > 64 && keyspace_estimate(store) < INTERVAL_WALK_MIN_KEYS {
        let wanted: HashSet<&[u8]> = pks.iter().map(Vec::as_slice).collect();
        let mut newest: BTreeMap<Vec<u8>, (u64, Vec<u8>)> = BTreeMap::new();
        ops::for_each_from(store, b"0/", false, &mut |key, val| {
            if let Some((_, tid, pk, ts)) = row::parse_version_key(key) {
                if tid == schema.id
                    && ts <= read_ts
                    && !row::is_prepared(val)
                    && wanted.contains(pk.as_slice())
                    && newest.get(&pk).is_none_or(|(prev, _)| ts > *prev)
                {
                    newest.insert(pk, (ts, val.to_vec()));
                }
            }
            true
        })
        .map_err(SqlError::from)?;
        for (pk, (_, raw)) in newest {
            best.insert(pk, raw);
        }
    } else {
        let mut prefixes: Vec<Vec<u8>> = pks
            .iter()
            .map(|pk| row::version_prefix_for(schema, pk))
            .collect();
        prefixes.sort();
        prefixes.dedup();
        ops::for_each_prefix(store, &prefixes, &mut |key, val| {
            if let Some((_, tid, pk, ts)) = row::parse_version_key(key) {
                if tid == schema.id
                    && ts <= read_ts
                    && !row::is_prepared(val)
                    && !best.contains_key(&pk)
                {
                    best.insert(pk, val.to_vec());
                }
            }
            true
        })
        .map_err(SqlError::from)?;
    }
    let mut rows = Vec::with_capacity(pks.len());
    for pk in pks {
        if let Some(raw) = best.get(pk) {
            let (header, values) = row::decode_version(schema, raw).map_err(SqlError::from)?;
            if header == row::HEADER_LIVE {
                rows.push(values);
            }
        }
    }
    Ok(rows)
}

/// Single-seek bounded PK range scan for `ordered_native` tables (06-3).
pub(crate) fn rows_by_pk_range(
    store: &Store,
    schema: &TableSchema,
    lo_key: &[u8],
    hi_key: &[u8],
    limit: Option<usize>,
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    rows_by_pk_range_filtered(store, schema, lo_key, hi_key, limit, read_ts, None)
}

pub(crate) fn rows_by_pk_range_filtered(
    store: &Store,
    schema: &TableSchema,
    lo_key: &[u8],
    hi_key: &[u8],
    limit: Option<usize>,
    read_ts: u64,
    filter: Option<(
        &crate::sql::parse::ast::Expr,
        &crate::sql::exec::scan::FromScope,
    )>,
) -> SqlResult<Vec<Vec<Value>>> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(limit.unwrap_or(64).min(4096));
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut decode_err: Option<SqlError> = None;
    ops::for_each_range(store, lo_key, hi_key, &mut |key, val| {
        let Some((_, tid, pk, ts)) = row::parse_version_key(key) else {
            return true;
        };
        if tid != schema.id || ts > read_ts || row::is_prepared(val) {
            return true;
        }
        if have_pk && pk == last_pk {
            return true;
        }
        last_pk = pk;
        have_pk = true;
        match row::decode_version(schema, val) {
            Ok((header, values)) => {
                if header == row::HEADER_LIVE {
                    if let Some((f, scope)) = filter {
                        match crate::sql::exec::expr::eval(f, scope, &values)
                            .and_then(|v| crate::sql::exec::expr::truthy(&v))
                        {
                            Ok(true) => {}
                            Ok(false) => return true,
                            Err(e) => {
                                decode_err = Some(e);
                                return false;
                            }
                        }
                    }
                    rows.push(values);
                    if let Some(lim) = limit {
                        if rows.len() >= lim {
                            return false;
                        }
                    }
                }
            }
            Err(e) => {
                decode_err = Some(SqlError::from(e));
                return false;
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    if let Some(e) = decode_err {
        return Err(e);
    }
    Ok(rows)
}

pub(crate) fn pushdown_for_side(
    filter: &crate::sql::parse::ast::Expr,
    side: &crate::sql::parse::ast::TableRef,
) -> Option<crate::sql::parse::ast::Expr> {
    let crate::sql::parse::ast::TableRef::Table { name, alias, .. } = side else {
        return None;
    };
    let qualifier = alias.as_deref().unwrap_or(name.as_str());
    let mut conjuncts = Vec::new();
    split_and_conjuncts(filter, &mut conjuncts);
    let mut picked: Vec<crate::sql::parse::ast::Expr> = Vec::new();
    for c in conjuncts {
        if expr_only_qualifier(c, qualifier)
            && expr_has_qualifier_col(c, qualifier)
            && !expr_is_nondeterministic(c)
        {
            picked.push(c.clone());
        }
    }
    let mut it = picked.into_iter();
    let mut acc = it.next()?;
    for next in it {
        acc = crate::sql::parse::ast::Expr::BinaryOp {
            left: Box::new(acc),
            op: crate::sql::parse::ast::BinOp::And,
            right: Box::new(next),
        };
    }
    Some(acc)
}

fn split_and_conjuncts<'a>(
    e: &'a crate::sql::parse::ast::Expr,
    out: &mut Vec<&'a crate::sql::parse::ast::Expr>,
) {
    if let crate::sql::parse::ast::Expr::BinaryOp {
        left,
        op: crate::sql::parse::ast::BinOp::And,
        right,
    } = e
    {
        split_and_conjuncts(left, out);
        split_and_conjuncts(right, out);
    } else {
        out.push(e);
    }
}

fn expr_only_qualifier(e: &crate::sql::parse::ast::Expr, qualifier: &str) -> bool {
    match e {
        crate::sql::parse::ast::Expr::Col { table: Some(t), .. } => {
            t.eq_ignore_ascii_case(qualifier)
        }
        crate::sql::parse::ast::Expr::Col { table: None, .. } => false,
        crate::sql::parse::ast::Expr::Lit(_)
        | crate::sql::parse::ast::Expr::Placeholder
        | crate::sql::parse::ast::Expr::IndexedPlaceholder(_) => true,
        crate::sql::parse::ast::Expr::BinaryOp { left, right, .. } => {
            expr_only_qualifier(left, qualifier) && expr_only_qualifier(right, qualifier)
        }
        crate::sql::parse::ast::Expr::Not(x)
        | crate::sql::parse::ast::Expr::Neg(x)
        | crate::sql::parse::ast::Expr::IsNull { expr: x, .. }
        | crate::sql::parse::ast::Expr::Cast { expr: x, .. } => expr_only_qualifier(x, qualifier),
        crate::sql::parse::ast::Expr::InList { expr, list, .. } => {
            expr_only_qualifier(expr, qualifier)
                && list.iter().all(|x| expr_only_qualifier(x, qualifier))
        }
        crate::sql::parse::ast::Expr::InHashSet { expr, .. } => {
            expr_only_qualifier(expr, qualifier)
        }
        crate::sql::parse::ast::Expr::Between {
            expr, low, high, ..
        } => {
            expr_only_qualifier(expr, qualifier)
                && expr_only_qualifier(low, qualifier)
                && expr_only_qualifier(high, qualifier)
        }
        crate::sql::parse::ast::Expr::Like { expr, pattern, .. }
        | crate::sql::parse::ast::Expr::Regexp { expr, pattern, .. } => {
            expr_only_qualifier(expr, qualifier) && expr_only_qualifier(pattern, qualifier)
        }
        crate::sql::parse::ast::Expr::Func { args, .. } => {
            args.iter().all(|a| expr_only_qualifier(a, qualifier))
        }
        crate::sql::parse::ast::Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_none_or(|o| expr_only_qualifier(o, qualifier))
                && branches.iter().all(|(c, t)| {
                    expr_only_qualifier(c, qualifier) && expr_only_qualifier(t, qualifier)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|el| expr_only_qualifier(el, qualifier))
        }
        _ => false,
    }
}

pub(crate) fn filter_source(
    mut src: crate::sql::exec::scan::Source,
    filter: Option<&crate::sql::parse::ast::Expr>,
) -> SqlResult<crate::sql::exec::scan::Source> {
    if let Some(f) = filter {
        let mut kept = Vec::with_capacity(src.rows.len());
        for row in src.rows {
            if crate::sql::exec::expr::truthy(&crate::sql::exec::expr::eval(f, &src.scope, &row)?)?
            {
                kept.push(row);
            }
        }
        src.rows = kept;
    }
    Ok(src)
}

fn expr_has_qualifier_col(e: &crate::sql::parse::ast::Expr, qualifier: &str) -> bool {
    use crate::sql::parse::ast::Expr;
    match e {
        Expr::Col { table: Some(t), .. } => t.eq_ignore_ascii_case(qualifier),
        Expr::BinaryOp { left, right, .. } => {
            expr_has_qualifier_col(left, qualifier) || expr_has_qualifier_col(right, qualifier)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } | Expr::Cast { expr: x, .. } => {
            expr_has_qualifier_col(x, qualifier)
        }
        Expr::InList { expr, list, .. } => {
            expr_has_qualifier_col(expr, qualifier)
                || list.iter().any(|x| expr_has_qualifier_col(x, qualifier))
        }
        Expr::InHashSet { expr, .. } => expr_has_qualifier_col(expr, qualifier),
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_has_qualifier_col(expr, qualifier)
                || expr_has_qualifier_col(low, qualifier)
                || expr_has_qualifier_col(high, qualifier)
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            expr_has_qualifier_col(expr, qualifier) || expr_has_qualifier_col(pattern, qualifier)
        }
        Expr::Func { args, .. } => args.iter().any(|a| expr_has_qualifier_col(a, qualifier)),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|o| expr_has_qualifier_col(o, qualifier))
                || branches.iter().any(|(c, t)| {
                    expr_has_qualifier_col(c, qualifier) || expr_has_qualifier_col(t, qualifier)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|el| expr_has_qualifier_col(el, qualifier))
        }
        _ => false,
    }
}

fn expr_is_nondeterministic(e: &crate::sql::parse::ast::Expr) -> bool {
    use crate::sql::parse::ast::Expr;
    match e {
        Expr::Func { name, args } => {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "random" | "rand" | "uuid" | "last_insert_rowid" | "changes"
            ) || args.iter().any(expr_is_nondeterministic)
        }
        Expr::BinaryOp { left, right, .. } => {
            expr_is_nondeterministic(left) || expr_is_nondeterministic(right)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } | Expr::Cast { expr: x, .. } => {
            expr_is_nondeterministic(x)
        }
        Expr::InList { expr, list, .. } => {
            expr_is_nondeterministic(expr) || list.iter().any(expr_is_nondeterministic)
        }
        Expr::InHashSet { expr, .. } => expr_is_nondeterministic(expr),
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_is_nondeterministic(expr)
                || expr_is_nondeterministic(low)
                || expr_is_nondeterministic(high)
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            expr_is_nondeterministic(expr) || expr_is_nondeterministic(pattern)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_is_nondeterministic)
                || branches
                    .iter()
                    .any(|(c, t)| expr_is_nondeterministic(c) || expr_is_nondeterministic(t))
                || else_expr.as_deref().is_some_and(expr_is_nondeterministic)
        }
        _ => false,
    }
}

fn rows_by_pks_mget(
    store: &Store,
    schema: &TableSchema,
    pks: &[Vec<u8>],
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    use crate::sql::storage::latest::{decode_shadow, latest_key};
    let mut rows = Vec::with_capacity(pks.len());
    for chunk in pks.chunks(512) {
        let skeys: Vec<Vec<u8>> = chunk.iter().map(|pk| latest_key(schema.id, pk)).collect();
        let fetched = crate::store::multi_get_physical(store, &skeys).map_err(SqlError::from)?;
        for (pk, maybe_buf) in chunk.iter().zip(fetched) {
            if let Some(buf) = maybe_buf {
                if let Some((ts, raw)) = decode_shadow(&buf) {
                    if ts <= read_ts && !row::is_prepared(raw) {
                        let (header, values) =
                            row::decode_version(schema, raw).map_err(SqlError::from)?;
                        if header == row::HEADER_LIVE {
                            rows.push(values);
                        }
                        continue;
                    }
                }
            }
            if let Some(values) =
                index::visible_row_at_pk(store, schema, pk, read_ts).map_err(SqlError::from)?
            {
                rows.push(values);
            }
        }
    }
    Ok(rows)
}

#[cfg(test)]
#[path = "scan_pk_tests.rs"]
mod tests;
