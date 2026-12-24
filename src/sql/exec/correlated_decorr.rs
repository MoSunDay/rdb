//! Hash-grouped decorrelation fast path for single-table equi-correlated
//! `EXISTS` and scalar subqueries (turns O(N) subquery scans into O(1) scan + O(N) lookup).

use std::collections::HashMap;

use crate::sql::exec::expr::{eval, truthy};
use crate::sql::exec::scan::{self, Source};
use crate::sql::exec::select;
use crate::sql::exec::subquery::{scalar_of, OuterRows, SubqCtx};
use crate::sql::parse::ast::{
    BinOp, CompoundQuery, CorrelatedKind, CorrelatedOut, Expr, QueryBody, TableRef,
};
use crate::sql::parse::error::SqlResult;
use crate::sql::storage::schema::Value;

/// Attempt single-pass hash decorrelation for a 1-key correlated `EXISTS` or scalar subquery.
/// Returns `Ok(None)` to fall back to generic per-key evaluation on unsupported shapes.
pub(crate) async fn try_hash_decorrelate(
    e: &Expr,
    cq: &CompoundQuery,
    outer: &OuterRows<'_>,
    outer_col: &Expr,
    ctx: &SubqCtx<'_>,
) -> SqlResult<Option<Expr>> {
    if outer.rows.len() < 8 || !cq.ctes.is_empty() || !cq.order_by.is_empty() || cq.limit.is_some()
    {
        return Ok(None);
    }
    let kind = match e {
        Expr::Subquery(_) => CorrelatedKind::Scalar,
        Expr::Exists { negated, .. } => CorrelatedKind::Exists { negated: *negated },
        _ => return Ok(None),
    };
    let QueryBody::Select(q) = &cq.body else {
        return Ok(None);
    };
    let TableRef::Table { name, alias, .. } = &q.from else {
        return Ok(None);
    };
    if !q.group_by.is_empty() || q.having.is_some() || q.distinct || ctx.ctes.lookup(name).is_some()
    {
        return Ok(None);
    }
    if q.items.iter().any(|it| match it {
        crate::sql::parse::ast::SelectItem::Expr { expr, .. } => {
            expr_mentions(expr, outer_col) || has_agg(expr)
        }
        _ => false,
    }) {
        return Ok(None);
    }
    if q.order_by.iter().any(|k| expr_mentions(&k.expr, outer_col)) {
        return Ok(None);
    }
    let Some(filter) = &q.filter else {
        return Ok(None);
    };
    let mut conjuncts = Vec::new();
    split_and(filter, &mut conjuncts);
    let mut inner_col_expr: Option<Expr> = None;
    let mut residual: Vec<Expr> = Vec::new();
    for c in conjuncts {
        if let Some(ic) = match_equi(c, outer_col) {
            if inner_col_expr.is_some() || expr_mentions(&ic, outer_col) {
                return Ok(None);
            }
            inner_col_expr = Some(ic);
        } else {
            if expr_mentions(c, outer_col) {
                return Ok(None);
            }
            residual.push(c.clone());
        }
    }
    let Some(inner_key_expr) = inner_col_expr else {
        return Ok(None);
    };
    let residual_filter = join_and(residual);
    // Single scan of the inner table with residual uncorrelated filter.
    let src = scan::materialize(
        ctx.shared,
        &q.from,
        ctx.read_ts,
        ctx.txn,
        residual_filter.as_ref(),
        ctx.ctes,
    )
    .await?;
    let mut groups: HashMap<Vec<u8>, Vec<Vec<Value>>> = HashMap::new();
    for row in src.rows {
        if let Some(ref rf) = residual_filter {
            if !truthy(&eval(rf, &src.scope, &row)?)? {
                continue;
            }
        }
        let kv = eval(&inner_key_expr, &src.scope, &row)?;
        if matches!(kv, Value::Null) {
            continue;
        }
        let Ok(enc) = crate::sql::storage::codec::encode_key(&kv) else {
            return Ok(None);
        };
        groups.entry(enc).or_default().push(row);
    }
    let mut inner_q = (**q).clone();
    inner_q.filter = None;
    let _ = alias;
    let mut seen: HashMap<Vec<u8>, usize> = HashMap::with_capacity(outer.rows.len());
    let mut cases: Vec<(Vec<Value>, CorrelatedOut)> = Vec::new();
    for row in outer.rows {
        let ov = eval(outer_col, outer.scope, row)?;
        let enc = if matches!(ov, Value::Null) {
            Vec::new()
        } else {
            match crate::sql::storage::codec::encode_key(&ov) {
                Ok(b) => b,
                Err(_) => return Ok(None),
            }
        };
        if seen.contains_key(&enc) {
            continue;
        }
        seen.insert(enc.clone(), cases.len());
        let out = if matches!(ov, Value::Null) {
            match kind {
                CorrelatedKind::Exists { .. } => CorrelatedOut::Rows(Vec::new()),
                CorrelatedKind::Scalar => CorrelatedOut::Scalar(Value::Null),
                _ => unreachable!(),
            }
        } else if let Some(bucket) = groups.get(&enc) {
            match kind {
                CorrelatedKind::Exists { .. } => CorrelatedOut::Rows(vec![Value::Int(1)]),
                CorrelatedKind::Scalar => {
                    let sub_src = Source {
                        scope: src.scope.clone(),
                        rows: bucket.clone(),
                    };
                    let (cols, rows) = select::execute_query(&inner_q, &sub_src)?;
                    let rel = crate::sql::exec::relation::Relation {
                        columns: cols,
                        rows: std::sync::Arc::new(rows),
                    };
                    CorrelatedOut::Scalar(scalar_of(&rel)?)
                }
                _ => unreachable!(),
            }
        } else {
            match kind {
                CorrelatedKind::Exists { .. } => CorrelatedOut::Rows(Vec::new()),
                CorrelatedKind::Scalar => CorrelatedOut::Scalar(Value::Null),
                _ => unreachable!(),
            }
        };
        cases.push((vec![ov], out));
    }
    Ok(Some(Expr::Correlated {
        kind,
        keys: vec![outer_col.clone()],
        cases,
    }))
}

fn split_and<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::BinaryOp {
        left,
        op: BinOp::And,
        right,
    } = e
    {
        split_and(left, out);
        split_and(right, out);
    } else {
        out.push(e);
    }
}

fn join_and(mut list: Vec<Expr>) -> Option<Expr> {
    if list.is_empty() {
        return None;
    }
    let mut acc = list.remove(0);
    for e in list {
        acc = Expr::BinaryOp {
            left: Box::new(acc),
            op: BinOp::And,
            right: Box::new(e),
        };
    }
    Some(acc)
}

fn match_equi(e: &Expr, outer_col: &Expr) -> Option<Expr> {
    if let Expr::BinaryOp {
        left,
        op: BinOp::Eq,
        right,
    } = e
    {
        if left.as_ref() == outer_col && matches!(right.as_ref(), Expr::Col { .. }) {
            return Some((**right).clone());
        }
        if right.as_ref() == outer_col && matches!(left.as_ref(), Expr::Col { .. }) {
            return Some((**left).clone());
        }
    }
    None
}

fn expr_mentions(e: &Expr, target: &Expr) -> bool {
    if e == target {
        return true;
    }
    match e {
        Expr::BinaryOp { left, right, .. } => {
            expr_mentions(left, target) || expr_mentions(right, target)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } | Expr::Cast { expr: x, .. } => {
            expr_mentions(x, target)
        }
        Expr::InList { expr, list, .. } => {
            expr_mentions(expr, target) || list.iter().any(|x| expr_mentions(x, target))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_mentions(expr, target) || expr_mentions(low, target) || expr_mentions(high, target)
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            expr_mentions(expr, target) || expr_mentions(pattern, target)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(|o| expr_mentions(o, target))
                || branches
                    .iter()
                    .any(|(c, t)| expr_mentions(c, target) || expr_mentions(t, target))
                || else_expr
                    .as_deref()
                    .is_some_and(|o| expr_mentions(o, target))
        }
        Expr::Func { args, .. } => args.iter().any(|a| expr_mentions(a, target)),
        Expr::Agg { arg: Some(a), .. } => expr_mentions(a, target),
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        _ => false,
    }
}

fn has_agg(e: &Expr) -> bool {
    match e {
        Expr::Agg { .. } => true,
        Expr::BinaryOp { left, right, .. } => has_agg(left) || has_agg(right),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } | Expr::Cast { expr: x, .. } => {
            has_agg(x)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(has_agg)
                || branches.iter().any(|(c, t)| has_agg(c) || has_agg(t))
                || else_expr.as_deref().is_some_and(has_agg)
        }
        Expr::Func { args, .. } => args.iter().any(has_agg),
        _ => false,
    }
}
