//! Predicate bound extraction, order-alignment, and covering-column checks (03-1).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::sql::exec::agg::has_agg;
use crate::sql::exec::expr::{cmp_values, coerce};
use crate::sql::index::partial;
use crate::sql::parse::ast::{BinOp, Expr, Query, SelectItem};
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::storage::schema::{IndexColDef, IndexDef, SqlType, TableSchema, Value};

use super::column_of;

/// Merged sargable predicates collected for ONE column across top-level `AND` conjuncts.
#[derive(Debug, Default, Clone)]
pub struct ColBounds {
    pub eq: Option<Value>,
    pub in_vals: Option<Vec<Value>>,
    pub lower: Option<(Value, bool)>,
    pub upper: Option<(Value, bool)>,
    pub like_prefix: Option<String>,
    /// Indices of top-level conjuncts that contributed to this column's bounds.
    pub conjuncts: Vec<usize>,
}

/// Returns `Some(false)` if `ORDER BY` aligns with forward index order,
/// `Some(true)` if exact reverse order, or `None` if unaligned / grouped / distinct.
pub fn match_order_direction(
    schema: &TableSchema,
    alias: Option<&str>,
    q: &Query,
    rem_cols: &[IndexColDef],
) -> Option<bool> {
    if q.order_by.is_empty()
        || !q.group_by.is_empty()
        || q.distinct
        || q.having.is_some()
        || q.items
            .iter()
            .any(|i| matches!(i, SelectItem::Expr { expr, .. } if has_agg(expr)))
        || q.order_by.len() > rem_cols.len()
    {
        return None;
    }
    let mut reverse: Option<bool> = None;
    for (ok, ic) in q.order_by.iter().zip(rem_cols.iter()) {
        let cname = column_of(&ok.expr, schema, alias)?;
        if !cname.eq_ignore_ascii_case(&ic.name) {
            return None;
        }
        let need_rev = ok.asc != ic.asc;
        match reverse {
            None => reverse = Some(need_rev),
            Some(prev) if prev != need_rev => return None,
            _ => {}
        }
    }
    reverse
}

pub fn compute_early_limit(q: &Query) -> Option<usize> {
    if q.distinct || !q.group_by.is_empty() || q.having.is_some() || query_has_agg(q) {
        return None;
    }
    let lim = limit_u64(q.limit.as_ref()?).ok()? as usize;
    let off = limit_u64(&q.offset).ok()? as usize;
    Some(off.saturating_add(lim))
}

fn query_has_agg(q: &Query) -> bool {
    q.items.iter().any(|item| match item {
        SelectItem::Wildcard => false,
        SelectItem::Expr { expr, .. } => crate::sql::exec::agg::has_agg(expr),
    }) || q
        .order_by
        .iter()
        .any(|k| crate::sql::exec::agg::has_agg(&k.expr))
}

pub fn where_fully_covered(
    schema: &TableSchema,
    alias: Option<&str>,
    def: &IndexDef,
    conjuncts: &[&Expr],
    used: &HashSet<usize>,
) -> bool {
    for (idx, c) in conjuncts.iter().enumerate() {
        if used.contains(&idx) {
            continue;
        }
        if let Some(pred) = &def.predicate {
            if partial::predicate_implied_by(schema, alias, pred, &[*c]) {
                continue;
            }
        }
        return false;
    }
    true
}

/// True iff every column referenced by `q` is available inside `def` keys or `schema.pk`.
pub fn is_covering_query(schema: &TableSchema, q: &Query, def: &IndexDef) -> bool {
    if def.columns.iter().any(|c| c.expr_sql.is_some()) {
        return false;
    }
    let mut avail: HashSet<String> = def
        .effective_columns()
        .into_iter()
        .map(|c| c.name.to_ascii_lowercase())
        .collect();
    for pk in &schema.pk {
        avail.insert(pk.to_ascii_lowercase());
    }
    let mut needed: HashSet<String> = HashSet::new();
    for item in &q.items {
        match item {
            SelectItem::Wildcard => {
                for c in &schema.columns {
                    needed.insert(c.name.to_ascii_lowercase());
                }
            }
            SelectItem::Expr { expr, .. } => {
                if !collect_expr_cols(expr, &mut needed) {
                    return false;
                }
            }
        }
    }
    if let Some(f) = &q.filter {
        if !collect_expr_cols(f, &mut needed) {
            return false;
        }
    }
    for e in &q.group_by {
        if !collect_expr_cols(e, &mut needed) {
            return false;
        }
    }
    if let Some(h) = &q.having {
        if !collect_expr_cols(h, &mut needed) {
            return false;
        }
    }
    for ok in &q.order_by {
        if !collect_expr_cols(&ok.expr, &mut needed) {
            return false;
        }
    }
    needed.iter().all(|c| avail.contains(c))
}

fn collect_expr_cols(e: &Expr, out: &mut HashSet<String>) -> bool {
    match e {
        Expr::Col { name, .. } => {
            out.insert(name.to_ascii_lowercase());
            true
        }
        Expr::Lit(_)
        | Expr::Placeholder
        | Expr::IndexedPlaceholder(_)
        | Expr::Agg { arg: None, .. } => true,
        Expr::BinaryOp { left, right, .. } => {
            collect_expr_cols(left, out) && collect_expr_cols(right, out)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } | Expr::Cast { expr: x, .. } => {
            collect_expr_cols(x, out)
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_cols(expr, out) && list.iter().all(|item| collect_expr_cols(item, out))
        }
        Expr::InHashSet { expr, .. } => collect_expr_cols(expr, out),
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr_cols(expr, out)
                && collect_expr_cols(low, out)
                && collect_expr_cols(high, out)
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            collect_expr_cols(expr, out) && collect_expr_cols(pattern, out)
        }
        Expr::Agg { arg: Some(a), .. } => collect_expr_cols(a, out),
        Expr::Func { args, .. } => args.iter().all(|a| collect_expr_cols(a, out)),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_none_or(|o| collect_expr_cols(o, out))
                && branches
                    .iter()
                    .all(|(c, t)| collect_expr_cols(c, out) && collect_expr_cols(t, out))
                && else_expr
                    .as_deref()
                    .is_none_or(|el| collect_expr_cols(el, out))
        }
        Expr::Correlated { keys, .. } => keys.iter().all(|k| collect_expr_cols(k, out)),
        Expr::Subquery(_)
        | Expr::InSubquery { .. }
        | Expr::Exists { .. }
        | Expr::InsertValues(_) => false,
    }
}

pub fn extract_bounds(
    schema: &TableSchema,
    alias: Option<&str>,
    conjuncts: &[&Expr],
) -> HashMap<usize, ColBounds> {
    let mut map: HashMap<usize, ColBounds> = HashMap::new();
    let lit = |x: &Expr| match x {
        Expr::Lit(v) => Some(v.clone()),
        _ => None,
    };
    let col_info = |x: &Expr| -> Option<(usize, SqlType)> {
        let name = column_of(x, schema, alias)?;
        let pos = schema.column_index(name)?;
        Some((pos, schema.columns[pos].sql_type))
    };

    for (idx, expr) in conjuncts.iter().enumerate() {
        match expr {
            Expr::BinaryOp { left, op, right } => {
                let Some((pos, ty, norm_op, raw_val)) = (match (col_info(left), lit(right)) {
                    (Some((p, t)), Some(v)) => Some((p, t, *op, v)),
                    _ => match (lit(left), col_info(right)) {
                        (Some(v), Some((p, t))) => flip_cmp(*op).map(|fo| (p, t, fo, v)),
                        _ => None,
                    },
                }) else {
                    continue;
                };
                let Ok(val) = coerce(raw_val, ty) else {
                    continue;
                };
                if matches!(val, Value::Null) {
                    continue;
                }
                let entry = map.entry(pos).or_default();
                match norm_op {
                    BinOp::Eq => {
                        entry.eq = Some(val);
                        entry.conjuncts.push(idx);
                    }
                    BinOp::Gt | BinOp::GtEq => {
                        merge_lower(&mut entry.lower, val, norm_op == BinOp::GtEq);
                        entry.conjuncts.push(idx);
                    }
                    BinOp::Lt | BinOp::LtEq => {
                        merge_upper(&mut entry.upper, val, norm_op == BinOp::LtEq);
                        entry.conjuncts.push(idx);
                    }
                    _ => {}
                }
            }
            Expr::Between {
                expr: inner,
                low,
                high,
                negated: false,
            } => {
                let (Some((pos, ty)), Some(lo_raw), Some(hi_raw)) =
                    (col_info(inner), lit(low), lit(high))
                else {
                    continue;
                };
                let (Ok(lo), Ok(hi)) = (coerce(lo_raw, ty), coerce(hi_raw, ty)) else {
                    continue;
                };
                if matches!(lo, Value::Null) || matches!(hi, Value::Null) {
                    continue;
                }
                let entry = map.entry(pos).or_default();
                merge_lower(&mut entry.lower, lo, true);
                merge_upper(&mut entry.upper, hi, true);
                entry.conjuncts.push(idx);
            }
            Expr::InList {
                expr: inner,
                list,
                negated: false,
            } => {
                let Some((pos, ty)) = col_info(inner) else {
                    continue;
                };
                let mut vals = Vec::with_capacity(list.len());
                let mut ok = true;
                for item in list {
                    let Some(v) = lit(item).and_then(|raw| coerce(raw, ty).ok()) else {
                        ok = false;
                        break;
                    };
                    vals.push(v);
                }
                if ok {
                    let entry = map.entry(pos).or_default();
                    entry.in_vals = Some(vals);
                    entry.conjuncts.push(idx);
                }
            }
            Expr::Like {
                expr: inner,
                pattern,
                negated: false,
            } => {
                let (Some((pos, SqlType::VarChar)), Some(Value::Str(pat))) =
                    (col_info(inner), lit(pattern))
                else {
                    continue;
                };
                if let Some(pfx) = extract_like_prefix(&pat) {
                    let exact = pat.len() == pfx.len() + 1 && pat.ends_with('%');
                    let entry = map.entry(pos).or_default();
                    entry.like_prefix = Some(pfx);
                    if exact {
                        entry.conjuncts.push(idx);
                    }
                }
            }
            _ => {}
        }
    }
    map
}

fn extract_like_prefix(pat: &str) -> Option<String> {
    let mut pfx = String::new();
    let mut chars = pat.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    pfx.push(next);
                }
            }
            '%' | '_' => break,
            other => pfx.push(other),
        }
    }
    if pfx.is_empty() {
        None
    } else {
        Some(pfx)
    }
}

fn flip_cmp(op: BinOp) -> Option<BinOp> {
    Some(match op {
        BinOp::Eq => BinOp::Eq,
        BinOp::Lt => BinOp::Gt,
        BinOp::LtEq => BinOp::GtEq,
        BinOp::Gt => BinOp::Lt,
        BinOp::GtEq => BinOp::LtEq,
        _ => return None,
    })
}

fn merge_lower(cur: &mut Option<(Value, bool)>, val: Value, inc: bool) {
    match cur {
        None => *cur = Some((val, inc)),
        Some((prev, prev_inc)) => match cmp_values(&val, prev) {
            Ok(Ordering::Greater) => *cur = Some((val, inc)),
            Ok(Ordering::Equal) => *prev_inc = *prev_inc && inc,
            _ => {}
        },
    }
}

fn merge_upper(cur: &mut Option<(Value, bool)>, val: Value, inc: bool) {
    match cur {
        None => *cur = Some((val, inc)),
        Some((prev, prev_inc)) => match cmp_values(&val, prev) {
            Ok(Ordering::Less) => *cur = Some((val, inc)),
            Ok(Ordering::Equal) => *prev_inc = *prev_inc && inc,
            _ => {}
        },
    }
}
