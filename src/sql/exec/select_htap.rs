//! Transparent automatic Columnar AVX2 HTAP cache & query router (`19-4`).
//!
//! Lazily builds a per-`(store, table_id)` dense columnar snapshot for
//! `ordered_native` tables with `>= 4,096` rows on the first eligible analytical
//! aggregation query (`SUM`/`COUNT`/`AVG`/`MIN`/`MAX` + numeric `WHERE` + 0..=2
//! `GROUP BY` columns). Every SQL DML/DDL commit atomically increments the
//! table's `write_epoch`, guaranteeing strong write-after-read consistency and
//! zero dirty reads (transactions with staged writes always fall back to row MVCC).


use crate::sql::exec::render::expr_display;
use crate::sql::exec::ColMeta;
use crate::sql::parse::ast::{AggFunc, BinOp, Expr, OrderKey, Query, SelectItem, TableRef};
use crate::sql::parse::error::SqlResult;
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::state::Shared;

#[path = "select_htap_agg.rs"]
mod agg;
#[path = "select_htap_build.rs"]
mod build;
#[path = "select_htap_simd.rs"]
mod simd;

/// Minimum row count before constructing a columnar HTAP snapshot.
pub const HTAP_MIN_ROWS: usize = 4_096;
pub(super) const MAX_CACHED_TABLES: usize = 64;

pub use self::build::{current_table_epoch, evict_dropped_table, invalidate_store, invalidate_table, table_epoch_handle};

pub(super) enum HtapCol {
    Int {
        vals: Vec<i64>,
        valid: Vec<u8>,
        min_v: i64,
        max_v: i64,
    },
    Double {
        vals: Vec<f64>,
        valid: Vec<u8>,
    },
    Text {
        ids: Vec<u32>,
        dict: Vec<String>,
    },
    Unsupported,
}

pub(super) struct HtapTable {
    pub(super) write_epoch: u64,
    pub(super) nrows: usize,
    pub(super) cols: Vec<HtapCol>,
}

pub(super) struct HtapPred {
    pub(super) col_idx: usize,
    pub(super) op: BinOp,
    pub(super) rhs_int: Option<i64>,
    pub(super) rhs_f64: Option<f64>,
}

pub(super) struct HtapAggSpec {
    pub(super) func: AggFunc,
    pub(super) col_idx: Option<usize>,
}

enum ProjItem {
    Group(usize),
    Agg(usize),
}

pub(crate) type FastHtapOut = SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)>;

/// Attempt transparent columnar AVX2 HTAP execution on a clean autocommit analytical query.
pub(crate) fn try_fast_htap_select(
    shared: &Shared,
    read_ts: u64,
    is_autocommit: bool,
    q: &Query,
) -> Option<FastHtapOut> {
    if !is_autocommit
        || q.distinct
        || q.having.is_some()
        || q.lock.is_some()
        || q.group_by.len() > 2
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
    if crate::sql::dist::gather::gatherable_by_name(shared).is_some() {
        return None;
    }
    let schema = catalog::lookup_arc(shared, name).ok()??;
    if !schema.ordered_native
        || schema.engine.is_columnar()
        || shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
    {
        return None;
    }

    // Parse GROUP BY columns (0..=2).
    let mut group_cols = Vec::with_capacity(q.group_by.len());
    for gexpr in &q.group_by {
        let cidx = resolve_col_expr(gexpr, &schema, alias.as_deref())?;
        if !matches!(
            schema.columns[cidx].sql_type,
            SqlType::Int | SqlType::Double | SqlType::VarChar
        ) {
            return None;
        }
        group_cols.push(cidx);
    }

    // Parse SELECT items (must contain at least one aggregate so OLTP scans stay untouched).
    let mut aggs = Vec::new();
    let mut proj = Vec::with_capacity(q.items.len());
    let mut metas = Vec::with_capacity(q.items.len());
    for item in &q.items {
        let SelectItem::Expr { expr, alias: out_alias } = item else {
            return None;
        };
        match expr {
            Expr::Agg { func, arg, distinct: false, .. } if *func != AggFunc::GroupConcat => {
                let col_idx = match arg.as_deref() {
                    None => {
                        if *func != AggFunc::Count {
                            return None;
                        }
                        None
                    }
                    Some(Expr::Lit(v)) if *func == AggFunc::Count && !matches!(v, Value::Null) => None,
                    Some(a) => {
                        let ci = resolve_col_expr(a, &schema, alias.as_deref())?;
                        let ty = schema.columns[ci].sql_type;
                        if *func != AggFunc::Count && !matches!(ty, SqlType::Int | SqlType::Double) {
                            return None;
                        }
                        Some(ci)
                    }
                };
                let sql_type = match (*func, col_idx.map(|i| schema.columns[i].sql_type)) {
                    (AggFunc::Count, _) => SqlType::Int,
                    (AggFunc::Avg, Some(SqlType::Int)) => SqlType::Decimal { precision: 18, scale: 4 },
                    (AggFunc::Avg, _) => SqlType::Double,
                    (AggFunc::Sum | AggFunc::Min | AggFunc::Max, Some(t)) => t,
                    _ => SqlType::Double,
                };
                let agg_pos = aggs.len();
                aggs.push(HtapAggSpec { func: *func, col_idx });
                proj.push(ProjItem::Agg(agg_pos));
                metas.push(ColMeta {
                    table: String::new(),
                    name: out_alias.clone().unwrap_or_else(|| expr_display(expr)),
                    sql_type,
                    nullable: *func != AggFunc::Count,
                    primary: false,
                });
            }
            other => {
                let ci = resolve_col_expr(other, &schema, alias.as_deref())?;
                let gpos = group_cols.iter().position(|&g| g == ci)?;
                let cdef = &schema.columns[ci];
                proj.push(ProjItem::Group(gpos));
                metas.push(ColMeta {
                    table: schema.name.clone(),
                    name: out_alias.clone().unwrap_or_else(|| cdef.name.clone()),
                    sql_type: cdef.sql_type,
                    nullable: cdef.nullable,
                    primary: schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&cdef.name)),
                });
            }
        }
    }
    if aggs.is_empty() {
        return None;
    }

    // Parse optional numeric WHERE conjunction.
    let mut preds = Vec::new();
    if let Some(f) = &q.filter {
        parse_preds(f, &schema, alias.as_deref(), &mut preds)?;
    }

    // Parse optional ORDER BY (must reference a projected output column) & LIMIT.
    let order_specs = resolve_order_by(&q.order_by, &metas, &q.items, &schema, alias.as_deref())?;
    let limit = match &q.limit {
        Some(e) => Some(limit_u64(e).ok()? as usize),
        None => None,
    };

    // Fetch or lazily materialize strong-consistent columnar snapshot (`>= 4,096` rows).
    let snap = build::get_or_build_snapshot(&shared.store, &schema, read_ts)?;
    if group_cols.iter().any(|&c| matches!(snap.cols[c], HtapCol::Unsupported))
        || preds.iter().any(|p| matches!(snap.cols[p.col_idx], HtapCol::Unsupported))
        || aggs.iter().any(|a| a.col_idx.is_some_and(|c| matches!(snap.cols[c], HtapCol::Unsupported)))
    {
        return None;
    }

    let grouped = if preds.is_empty()
        && group_cols.len() == 1
        && aggs.len() == 1
        && aggs[0].func == AggFunc::Count
        && aggs[0].col_idx.is_none()
    {
        if let Some(fast) = agg::try_unfiltered_dense_int_count(&snap, group_cols[0]) {
            fast
        } else {
            let mask = simd::eval_predicates_mask(&snap, &preds);
            agg::run_grouped_agg(&snap, &mask, &group_cols, &aggs)
        }
    } else {
        let mask = simd::eval_predicates_mask(&snap, &preds);
        agg::run_grouped_agg(&snap, &mask, &group_cols, &aggs)
    };

    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(grouped.len());
    for (gvals, accs) in grouped {
        let mut out_row = Vec::with_capacity(proj.len());
        for p in &proj {
            match *p {
                ProjItem::Group(gi) => out_row.push(gvals[gi].clone()),
                ProjItem::Agg(ai) => match agg::finalize_agg(&accs[ai], &aggs[ai], &snap) {
                    Ok(v) => out_row.push(v),
                    Err(e) => return Some(Err(e)),
                },
            }
        }
        rows.push(out_row);
    }

    if !order_specs.is_empty() {
        rows.sort_by(|a, b| {
            for &(col_i, asc) in &order_specs {
                let ord = cmp_htap_val(&a[col_i], &b[col_i]);
                if ord != std::cmp::Ordering::Equal {
                    return if asc { ord } else { ord.reverse() };
                }
            }
            std::cmp::Ordering::Equal
        });
    }
    if let Some(lim) = limit {
        rows.truncate(lim);
    }
    Some(Ok((metas, rows)))
}

fn resolve_col_expr(expr: &Expr, schema: &TableSchema, alias: Option<&str>) -> Option<usize> {
    let Expr::Col { table, name } = expr else {
        return None;
    };
    if let Some(t) = table {
        if !t.eq_ignore_ascii_case(alias.unwrap_or(&schema.name))
            && !t.eq_ignore_ascii_case(&schema.name)
        {
            return None;
        }
    }
    schema.column_index(name)
}

fn eval_num_lit(e: &Expr) -> Option<(Option<i64>, Option<f64>)> {
    match e {
        Expr::Lit(Value::Int(i)) => Some((Some(*i), Some(*i as f64))),
        Expr::Lit(Value::Double(f)) => Some((None, Some(*f))),
        Expr::Neg(inner) => match eval_num_lit(inner)? {
            (Some(i), _) => i.checked_neg().map(|n| (Some(n), Some(n as f64))),
            (None, Some(f)) => Some((None, Some(-f))),
            _ => None,
        },
        _ => None,
    }
}

fn flip_op(op: BinOp) -> Option<BinOp> {
    Some(match op {
        BinOp::Eq => BinOp::Eq,
        BinOp::NotEq => BinOp::NotEq,
        BinOp::Lt => BinOp::Gt,
        BinOp::LtEq => BinOp::GtEq,
        BinOp::Gt => BinOp::Lt,
        BinOp::GtEq => BinOp::LtEq,
        _ => return None,
    })
}

fn parse_preds(
    expr: &Expr,
    schema: &TableSchema,
    alias: Option<&str>,
    out: &mut Vec<HtapPred>,
) -> Option<()> {
    match expr {
        Expr::BinaryOp { op: BinOp::And, left, right } => {
            parse_preds(left, schema, alias, out)?;
            parse_preds(right, schema, alias, out)
        }
        Expr::Between { expr: col_e, low, high, negated: false } => {
            let col_idx = resolve_col_expr(col_e, schema, alias)?;
            let (li, lf) = eval_num_lit(low)?;
            let (hi, hf) = eval_num_lit(high)?;
            out.push(HtapPred { col_idx, op: BinOp::GtEq, rhs_int: li, rhs_f64: lf });
            out.push(HtapPred { col_idx, op: BinOp::LtEq, rhs_int: hi, rhs_f64: hf });
            Some(())
        }
        Expr::BinaryOp { op, left, right }
            if matches!(op, BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq) =>
        {
            if let (Some(col_idx), Some((ri, rf))) =
                (resolve_col_expr(left, schema, alias), eval_num_lit(right))
            {
                out.push(HtapPred { col_idx, op: *op, rhs_int: ri, rhs_f64: rf });
                return Some(());
            }
            if let (Some((ri, rf)), Some(col_idx)) =
                (eval_num_lit(left), resolve_col_expr(right, schema, alias))
            {
                out.push(HtapPred { col_idx, op: flip_op(*op)?, rhs_int: ri, rhs_f64: rf });
                return Some(());
            }
            None
        }
        _ => None,
    }
}

fn resolve_order_by(
    order_by: &[OrderKey],
    metas: &[ColMeta],
    items: &[SelectItem],
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<Vec<(usize, bool)>> {
    let mut specs = Vec::with_capacity(order_by.len());
    for ok in order_by {
        let idx = if let Expr::Col { table: None, name } = &ok.expr {
            metas.iter().position(|m| m.name.eq_ignore_ascii_case(name))
        } else {
            None
        }
        .or_else(|| {
            let ci = resolve_col_expr(&ok.expr, schema, alias)?;
            let cname = &schema.columns[ci].name;
            items.iter().position(|it| {
                matches!(it, SelectItem::Expr { expr: Expr::Col { name, .. }, .. } if name.eq_ignore_ascii_case(cname))
            })
        })?;
        specs.push((idx, ok.asc));
    }
    Some(specs)
}

fn cmp_htap_val(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Double(x), Value::Double(y)) => x.total_cmp(y),
        (Value::Int(x), Value::Double(y)) => (*x as f64).total_cmp(y),
        (Value::Double(x), Value::Int(y)) => x.total_cmp(&(*y as f64)),
        (Value::Decimal(m1, s1), Value::Decimal(m2, s2)) if s1 == s2 => m1.cmp(m2),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}
