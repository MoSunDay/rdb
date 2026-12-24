//! Streaming MVCC table & PK-range scanners with callback `WHERE` pushdown
//! (`T04`) and two-stage projected column decoding (`T03`).

use crate::sql::exec::expr::{eval, truthy};
use crate::sql::exec::scan::FromScope;
use crate::sql::parse::ast::{Expr, Query, SelectItem};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::row_proj::decode_version_projected;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::store::{ops, Store};

/// Compute the column bitmask referenced anywhere in `q` for a single-table
/// query. Returns `None` when every column must be decoded (e.g. `SELECT *`,
/// subquery present, or all columns referenced).
pub(crate) fn query_column_mask(
    schema: &TableSchema,
    alias: Option<&str>,
    q: &Query,
) -> Option<Vec<bool>> {
    if q.items.iter().any(|i| matches!(i, SelectItem::Wildcard)) {
        return None;
    }
    let mut mask = vec![false; schema.columns.len()];
    let mut ok = true;
    for item in &q.items {
        if let SelectItem::Expr { expr, .. } = item {
            if !mark_expr_cols(schema, alias, expr, &mut mask) {
                ok = false;
                break;
            }
        }
    }
    if ok {
        if let Some(f) = &q.filter {
            ok &= mark_expr_cols(schema, alias, f, &mut mask);
        }
    }
    if ok {
        for g in &q.group_by {
            ok &= mark_expr_cols(schema, alias, g, &mut mask);
        }
    }
    if ok {
        if let Some(h) = &q.having {
            ok &= mark_expr_cols(schema, alias, h, &mut mask);
        }
    }
    if ok {
        for k in &q.order_by {
            ok &= mark_expr_cols(schema, alias, &k.expr, &mut mask);
        }
    }
    if !ok {
        return None;
    }
    if q.lock.is_some() {
        for pk in &schema.pk {
            if let Some(idx) = schema.column_index(pk) {
                mask[idx] = true;
            }
        }
    }
    if mask.iter().all(|&b| b) {
        None
    } else {
        Some(mask)
    }
}

/// Compute the column mask referenced by a single expression (such as `WHERE`).
pub(crate) fn expr_column_mask(
    schema: &TableSchema,
    alias: Option<&str>,
    expr: &Expr,
) -> Option<Vec<bool>> {
    let mut mask = vec![false; schema.columns.len()];
    if !mark_expr_cols(schema, alias, expr, &mut mask) {
        return None;
    }
    if mask.iter().all(|&b| b) {
        None
    } else {
        Some(mask)
    }
}

fn mark_expr_cols(
    schema: &TableSchema,
    alias: Option<&str>,
    expr: &Expr,
    mask: &mut [bool],
) -> bool {
    match expr {
        Expr::Col { table, name } => {
            if let Some(t) = table {
                let q = alias.unwrap_or(&schema.name);
                if !t.eq_ignore_ascii_case(q) && !t.eq_ignore_ascii_case(&schema.name) {
                    return false;
                }
            }
            if let Some(idx) = schema.column_index(name) {
                mask[idx] = true;
            }
            // Note: bare select-alias references in ORDER BY / GROUP BY are valid
            // and don't correspond to a base column; their underlying projection
            // expressions are already marked via q.items.
            true
        }
        Expr::Lit(_) | Expr::Placeholder | Expr::IndexedPlaceholder(_) => true,
        Expr::BinaryOp { left, right, .. } => {
            mark_expr_cols(schema, alias, left, mask) && mark_expr_cols(schema, alias, right, mask)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } | Expr::Cast { expr: x, .. } => {
            mark_expr_cols(schema, alias, x, mask)
        }
        Expr::InList { expr, list, .. } => {
            mark_expr_cols(schema, alias, expr, mask)
                && list.iter().all(|x| mark_expr_cols(schema, alias, x, mask))
        }
        Expr::InHashSet { expr, .. } => mark_expr_cols(schema, alias, expr, mask),
        Expr::Between {
            expr, low, high, ..
        } => {
            mark_expr_cols(schema, alias, expr, mask)
                && mark_expr_cols(schema, alias, low, mask)
                && mark_expr_cols(schema, alias, high, mask)
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            mark_expr_cols(schema, alias, expr, mask)
                && mark_expr_cols(schema, alias, pattern, mask)
        }
        Expr::Agg { arg, .. } => arg
            .as_deref()
            .is_none_or(|a| mark_expr_cols(schema, alias, a, mask)),
        Expr::Func { args, .. } => args.iter().all(|a| mark_expr_cols(schema, alias, a, mask)),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_none_or(|o| mark_expr_cols(schema, alias, o, mask))
                && branches.iter().all(|(c, t)| {
                    mark_expr_cols(schema, alias, c, mask) && mark_expr_cols(schema, alias, t, mask)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|el| mark_expr_cols(schema, alias, el, mask))
        }
        _ => false,
    }
}

/// True when `filter_mask` decodes strictly fewer columns than `out_mask`,
/// making two-stage filter-then-decode profitable on wide rows.
fn should_two_stage(filter_mask: Option<&[bool]>, out_mask: Option<&[bool]>) -> bool {
    let Some(fm) = filter_mask else {
        return false;
    };
    match out_mask {
        None => fm.iter().any(|&b| !b),
        Some(om) => om.iter().zip(fm.iter()).any(|(&o, &f)| o && !f),
    }
}

/// Single-pass streaming table scan for `ordered_native` tables with callback
/// `WHERE` evaluation and two-stage projected decoding (`T03` + `T04`).
pub(crate) fn visible_rows_filtered(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    filter: Option<(&Expr, &FromScope)>,
    filter_mask: Option<&[bool]>,
    out_mask: Option<&[bool]>,
) -> SqlResult<Vec<Vec<Value>>> {
    let lo = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let hi = crate::store::key_upper_bound(&lo).unwrap_or_default();
    rows_by_pk_range_projected(
        store,
        schema,
        &lo,
        &hi,
        None,
        read_ts,
        filter,
        filter_mask,
        out_mask,
    )
}

/// Single-seek bounded PK-range scan with callback `WHERE` pushdown and
/// two-stage projected column decoding (`T03` + `T04`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn rows_by_pk_range_projected(
    store: &Store,
    schema: &TableSchema,
    lo_key: &[u8],
    hi_key: &[u8],
    limit: Option<usize>,
    read_ts: u64,
    filter: Option<(&Expr, &FromScope)>,
    filter_mask: Option<&[bool]>,
    out_mask: Option<&[bool]>,
) -> SqlResult<Vec<Vec<Value>>> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let two_stage = filter.is_some() && should_two_stage(filter_mask, out_mask);
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(limit.unwrap_or(64).min(4096));
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut scan_err: Option<SqlError> = None;

    ops::for_each_range(store, lo_key, hi_key, &mut |key, val| {
        let Some((tid, pk, ts)) = crate::storage_port::keyspace::parse_ordered_row_key_ref(key)
        else {
            return true;
        };
        if tid != schema.id || ts > read_ts || row::is_prepared(val) {
            return true;
        }
        if have_pk && pk == last_pk.as_slice() {
            return true;
        }
        last_pk.clear();
        last_pk.extend_from_slice(pk);
        have_pk = true;

        if !val.first().copied().is_some_and(row::is_live_header) {
            return true;
        }

        if let Some((f, scope)) = filter {
            if two_stage {
                let fmask = filter_mask.expect("two_stage requires filter_mask");
                let f_row = match decode_version_projected(schema, val, fmask) {
                    Ok((_, v)) => v,
                    Err(e) => {
                        scan_err = Some(SqlError::from(e));
                        return false;
                    }
                };
                match eval(f, scope, &f_row).and_then(|v| truthy(&v)) {
                    Ok(true) => {}
                    Ok(false) => return true,
                    Err(e) => {
                        scan_err = Some(e);
                        return false;
                    }
                }
                let out_row = match out_mask {
                    Some(om) => decode_version_projected(schema, val, om),
                    None => row::decode_version(schema, val),
                };
                match out_row {
                    Ok((_, v)) => rows.push(v),
                    Err(e) => {
                        scan_err = Some(SqlError::from(e));
                        return false;
                    }
                }
            } else {
                let decoded = match out_mask {
                    Some(om) => decode_version_projected(schema, val, om),
                    None => row::decode_version(schema, val),
                };
                let values = match decoded {
                    Ok((_, v)) => v,
                    Err(e) => {
                        scan_err = Some(SqlError::from(e));
                        return false;
                    }
                };
                match eval(f, scope, &values).and_then(|v| truthy(&v)) {
                    Ok(true) => rows.push(values),
                    Ok(false) => return true,
                    Err(e) => {
                        scan_err = Some(e);
                        return false;
                    }
                }
            }
        } else {
            let decoded = match out_mask {
                Some(om) => decode_version_projected(schema, val, om),
                None => row::decode_version(schema, val),
            };
            match decoded {
                Ok((_, v)) => rows.push(v),
                Err(e) => {
                    scan_err = Some(SqlError::from(e));
                    return false;
                }
            }
        }

        if let Some(lim) = limit {
            if rows.len() >= lim {
                return false;
            }
        }
        true
    })
    .map_err(SqlError::from)?;

    if let Some(e) = scan_err {
        return Err(e);
    }
    Ok(rows)
}

/// Filtered streaming SeqScan entry point used by `scan::materialize` (e.g. JOIN sides)
/// so pushed-down predicates filter & skip unreferenced wide columns inside the scan
/// callback instead of materializing all table rows first.
pub(crate) fn seq_scan_for_materialize(
    store: &Store,
    schema: &TableSchema,
    alias: &Option<String>,
    read_ts: u64,
    txn: Option<&crate::sql::tx::Txn>,
    filter: Option<&Expr>,
) -> SqlResult<Vec<Vec<Value>>> {
    let has_txn_writes = txn.is_some_and(|t| t.writes.keys().any(|(tid, _)| *tid == schema.id));
    let has_subq = filter.is_some_and(crate::sql::exec::correlated::expr_has_subquery);
    if let (true, false, false, Some(f)) = (schema.ordered_native, has_txn_writes, has_subq, filter)
    {
        let mut pscope = FromScope::default();
        pscope
            .sides
            .push(crate::sql::exec::scan::table_side(schema, alias));
        let fmask = expr_column_mask(schema, alias.as_deref(), f);
        return visible_rows_filtered(
            store,
            schema,
            read_ts,
            Some((f, &pscope)),
            fmask.as_deref(),
            None,
        );
    }
    crate::sql::exec::scan::visible_rows(store, schema, read_ts)
}

/// Single-seek slot-free table scan for `ordered_native` tables: every row
/// lives contiguously under `0x1F || table_id` already sorted by PK then
/// newest-first ts — zero 16,384-slot scatter and zero merge sort needed.
pub(crate) fn visible_versions_ordered_native(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let prefix = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let mut runs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut cur_pk: Vec<u8> = Vec::new();
    let mut cur_raw: Vec<u8> = Vec::new();
    let mut locked = false;
    ops::for_each_prefix(store, &[prefix], &mut |key, val| {
        if let Some((_slot, table_id, pk, ts)) = row::parse_version_key(key) {
            if table_id == schema.id && ts <= read_ts && !row::is_prepared(val) {
                if locked && pk != cur_pk {
                    runs.push((std::mem::take(&mut cur_pk), std::mem::take(&mut cur_raw)));
                    locked = false;
                }
                if !locked {
                    cur_pk = pk;
                    cur_raw = val.to_vec();
                    locked = true;
                }
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    if locked {
        runs.push((cur_pk, cur_raw));
    }
    runs.retain(|(_, raw)| raw.first().copied().is_some_and(row::is_live_header));
    Ok(runs)
}
