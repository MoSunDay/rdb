//! Zero-materialization projected streaming scalar `AVG/SUM/MIN/MAX` (`13-2`).

use crate::sql::dist::gather;
use crate::sql::exec::ColMeta;
use crate::sql::parse::ast::{AggFunc, Expr, Query, SelectItem, TableRef};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::row;
use crate::sql::storage::row_proj::decode_version_projected;
use crate::sql::storage::schema::{SqlType, Value};
use crate::state::Shared;
use crate::store::ops;

pub(crate) type FastAggOut = SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)>;

/// Zero-materialization projected streaming `AVG(col) / SUM(col) / MIN(col) / MAX(col)`.
pub(crate) fn try_fast_scalar_agg(
    shared: &Shared,
    read_ts: u64,
    q: &Query,
) -> Option<FastAggOut> {
    if !q.group_by.is_empty()
        || q.having.is_some()
        || q.lock.is_some()
        || q.filter.is_some()
        || q.items.len() != 1
    {
        return None;
    }
    let SelectItem::Expr {
        expr:
            Expr::Agg {
                func,
                arg: Some(arg_expr),
                distinct: false,
                ..
            },
        alias: col_alias,
    } = &q.items[0]
    else {
        return None;
    };
    if !matches!(func, AggFunc::Avg | AggFunc::Sum | AggFunc::Min | AggFunc::Max) {
        return None;
    }
    let Expr::Col { table: qt, name: cname } = arg_expr.as_ref() else {
        return None;
    };
    let TableRef::Table { name, alias, .. } = &q.from else {
        return None;
    };
    if gather::headline(shared, &q.from).is_some()
        || crate::sql::exec::sqlite_meta::is_meta_table(name)
    {
        return None;
    }
    let schema = catalog::lookup(shared, name).ok()??;
    if schema.engine.is_columnar() || !schema.ordered_native {
        return None;
    }
    if let Some(t) = qt {
        if !(t.eq_ignore_ascii_case(&schema.name)
            || alias.as_deref().is_some_and(|a| t.eq_ignore_ascii_case(a)))
        {
            return None;
        }
    }
    let col_idx = schema.column_index(cname)?;
    let col_ty = schema.columns[col_idx].sql_type;
    if !matches!(col_ty, SqlType::Int | SqlType::Double) {
        return None;
    }
    let mut mask = vec![false; schema.columns.len()];
    mask[col_idx] = true;

    let prefix = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut cnt = 0u64;
    let mut sum_i = 0i128;
    let mut sum_f = 0.0f64;
    let mut best: Option<Value> = None;
    let mut scan_err: Option<SqlError> = None;

    if let Err(e) = ops::for_each_prefix(&shared.store, &[prefix], &mut |key, val| {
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
        if !val.first().copied().is_some_and(row::is_live_header) { return true; }
        match decode_version_projected(&schema, val, &mask) {
            Ok((_, row_vals)) => {
                match &row_vals[col_idx] {
                    Value::Int(n) => {
                        cnt += 1;
                        sum_i += *n as i128;
                        sum_f += *n as f64;
                        if matches!(func, AggFunc::Min | AggFunc::Max) {
                            best = Some(match best.take() {
                                None => Value::Int(*n),
                                Some(Value::Int(b)) => Value::Int(if matches!(func, AggFunc::Min) { b.min(*n) } else { b.max(*n) }),
                                Some(other) => other,
                            });
                        }
                    }
                    Value::Double(d) => {
                        cnt += 1;
                        sum_f += *d;
                        if matches!(func, AggFunc::Min | AggFunc::Max) {
                            best = Some(match best.take() {
                                None => Value::Double(*d),
                                Some(Value::Double(b)) => Value::Double(if matches!(func, AggFunc::Min) { b.min(*d) } else { b.max(*d) }),
                                Some(other) => other,
                            });
                        }
                    }
                    _ => {}
                }
                true
            }
            Err(e) => {
                scan_err = Some(SqlError::from(e));
                false
            }
        }
    }) {
        return Some(Err(SqlError::from(e)));
    }
    if let Some(e) = scan_err {
        return Some(Err(e));
    }

    let (out_val, out_ty) = if cnt == 0 {
        (Value::Null, SqlType::Double)
    } else {
        match func {
            AggFunc::Avg => (Value::Double(sum_f / cnt as f64), SqlType::Double),
            AggFunc::Sum => match col_ty {
                SqlType::Int => match i64::try_from(sum_i) {
                    Ok(v) => (Value::Int(v), SqlType::Int),
                    Err(_) => {
                        return Some(Err(crate::sql::parse::error::SqlError::new(
                            crate::sql::parse::error::ErrorCode::WrongValue,
                            "BIGINT value is out of range in 'SUM'",
                        )));
                    }
                },
                _ => (Value::Double(sum_f), SqlType::Double),
            },
            AggFunc::Min | AggFunc::Max => (best.unwrap_or(Value::Null), col_ty),
            _ => unreachable!(),
        }
    };
    let out_name = col_alias
        .clone()
        .unwrap_or_else(|| crate::sql::exec::render::expr_display(match &q.items[0] {
            SelectItem::Expr { expr, .. } => expr,
            SelectItem::Wildcard => unreachable!(),
        }));
    let meta = vec![ColMeta {
        table: String::new(),
        name: out_name,
        sql_type: out_ty,
        nullable: true,
        primary: false,
    }];
    Some(Ok((meta, vec![vec![out_val]])))
}

/// Streaming projected single-table scan for `SELECT c1, c2, ... FROM tbl WHERE col = lit`
/// (accelerates CTEs like `WITH paid AS (SELECT o_w_id, o_d_id, o_amount FROM orders WHERE o_status = PAID)`).
pub(crate) fn try_fast_filtered_project(
    shared: &Shared,
    read_ts: u64,
    q: &Query,
) -> Option<FastAggOut> {
    if q.distinct
        || !q.group_by.is_empty()
        || q.having.is_some()
        || q.lock.is_some()
        || !q.order_by.is_empty()
        || q.limit.is_some()
        || q.offset != crate::sql::parse::ast::LimitValue::Const(0)
        || q.items.is_empty()
    {
        return None;
    }
    let TableRef::Table { name, alias, index_hint } = &q.from else {
        return None;
    };
    if !matches!(index_hint, crate::sql::parse::ast::IndexHint::Auto)
        || gather::headline(shared, &q.from).is_some()
        || crate::sql::exec::sqlite_meta::is_meta_table(name)
    {
        return None;
    }
    let Expr::BinaryOp { left, op: crate::sql::parse::ast::BinOp::Eq, right } = q.filter.as_ref()? else {
        return None;
    };
    let schema = catalog::lookup(shared, name).ok()??;
    if schema.engine.is_columnar() || !schema.ordered_native {
        return None;
    }
    let resolve_col = |e: &Expr| -> Option<usize> {
        let Expr::Col { table: qt, name: cn } = e else { return None; };
        if let Some(t) = qt {
            if !(t.eq_ignore_ascii_case(&schema.name) || alias.as_deref().is_some_and(|a| t.eq_ignore_ascii_case(a))) {
                return None;
            }
        }
        schema.column_index(cn)
    };
    let (fcol_idx, flit) = match (resolve_col(left), right.as_ref(), resolve_col(right), left.as_ref()) {
        (Some(ci), Expr::Lit(v), _, _) => (ci, v),
        (_, _, Some(ci), Expr::Lit(v)) => (ci, v),
        _ => return None,
    };
    let fcol_name = &schema.columns[fcol_idx].name;
    let has_usable_index = schema
        .pk
        .first()
        .is_some_and(|pk| pk.eq_ignore_ascii_case(fcol_name))
        || schema.indexes.iter().any(|idx| {
            idx.vector.is_none()
                && idx.predicate.is_none()
                && idx
                    .effective_columns()
                    .first()
                    .is_some_and(|c| c.expr_sql.is_none() && c.name.eq_ignore_ascii_case(fcol_name))
        });
    if has_usable_index {
        return None;
    }
    if matches!(flit, Value::Null) {
        return None;
    }
    let coerced_lit = crate::sql::exec::expr::coerce(flit.clone(), schema.columns[fcol_idx].sql_type).ok()?;

    let mut proj_idxs = Vec::with_capacity(q.items.len());
    let mut metas = Vec::with_capacity(q.items.len());
    let mut mask = vec![false; schema.columns.len()];
    mask[fcol_idx] = true;
    for it in &q.items {
        let SelectItem::Expr { expr, alias: al } = it else { return None; };
        let ci = resolve_col(expr)?;
        mask[ci] = true;
        proj_idxs.push(ci);
        let col = &schema.columns[ci];
        metas.push(ColMeta {
            table: alias.clone().unwrap_or_else(|| schema.name.clone()),
            name: al.clone().unwrap_or_else(|| col.name.clone()),
            sql_type: col.sql_type,
            nullable: col.nullable,
            primary: false,
        });
    }

    let prefix = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut scan_err: Option<SqlError> = None;

    if let Err(e) = ops::for_each_prefix(&shared.store, &[prefix], &mut |key, val| {
        let Some((tid, pk, ts)) = crate::storage_port::keyspace::parse_ordered_row_key_ref(key) else {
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
        match decode_version_projected(&schema, val, &mask) {
            Ok((_, mut rvals)) => {
                if matches!(crate::sql::exec::expr::cmp_values(&rvals[fcol_idx], &coerced_lit), Ok(std::cmp::Ordering::Equal)) {
                    let mut out_row = Vec::with_capacity(proj_idxs.len());
                    for &ci in &proj_idxs {
                        out_row.push(std::mem::replace(&mut rvals[ci], Value::Null));
                    }
                    rows.push(out_row);
                }
                true
            }
            Err(e) => {
                scan_err = Some(SqlError::from(e));
                false
            }
        }
    }) {
        return Some(Err(SqlError::from(e)));
    }
    if let Some(e) = scan_err {
        return Some(Err(e));
    }
    Some(Ok((metas, rows)))
}
