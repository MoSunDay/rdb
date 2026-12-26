//! Prepared-statement placeholder binding (`?` and SQLite `?1`, `?2`, ...).

use crate::sql::parse::ast::*;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::parse::placeholder::placeholder_count;
use crate::sql::storage::schema::Value;

/// Bind positional (`?`) and 1-based SQLite indexed (`?1`, `?2`, ...) placeholders.
pub fn bind_placeholders(stmt: &mut Statement, values: &[Value]) -> SqlResult<()> {
    let total = placeholder_count(stmt);
    if total != values.len() {
        return Err(SqlError::new(
            ErrorCode::WrongValueCount,
            format!("statement needs {total} parameters, got {}", values.len()),
        ));
    }
    let mut next = 0usize;
    bind_stmt(stmt, &mut next, values);
    debug_assert_eq!(next, values.len());
    Ok(())
}

fn bind_stmt(stmt: &mut Statement, next: &mut usize, values: &[Value]) {
    match stmt {
        Statement::Select(q) => bind_query(q, next, values),
        Statement::ExplainQueryPlan(inner) => bind_stmt(inner, next, values),
        Statement::SelectCompound(cq) => bind_compound(cq, next, values),
        Statement::Pragma { arg: Some(e), .. } | Statement::VacuumInto { target: Some(e) } => {
            bind_expr(e, next, values);
        }
        Statement::Insert {
            source,
            conflict,
            returning,
            ..
        } => {
            match source {
                InsertSource::Values(rows) => {
                    rows.iter_mut()
                        .flatten()
                        .for_each(|e| bind_expr(e, next, values));
                }
                InsertSource::LiteralValues(_) => {}
                InsertSource::Select(cq) => bind_compound(cq, next, values),
            }
            if let Some(a) = conflict.assignments_mut() {
                a.iter_mut().for_each(|(_, e)| bind_expr(e, next, values));
            }
            if let Some(pred) = conflict.filter_mut() {
                bind_expr(pred, next, values);
            }
            bind_items(returning, next, values);
        }
        Statement::Update {
            assignments,
            filter,
            order_by,
            limit,
            returning,
            ..
        } => {
            assignments
                .iter_mut()
                .for_each(|(_, e)| bind_expr(e, next, values));
            if let Some(e) = filter {
                bind_expr(e, next, values);
            }
            order_by
                .iter_mut()
                .for_each(|k| bind_expr(&mut k.expr, next, values));
            if let Some(l) = limit {
                bind_limit(l, next, values);
            }
            bind_items(returning, next, values);
        }
        Statement::Delete {
            filter,
            order_by,
            limit,
            returning,
            ..
        } => {
            if let Some(e) = filter {
                bind_expr(e, next, values);
            }
            order_by
                .iter_mut()
                .for_each(|k| bind_expr(&mut k.expr, next, values));
            if let Some(l) = limit {
                bind_limit(l, next, values);
            }
            bind_items(returning, next, values);
        }
        _ => {}
    }
}

fn bind_items(items: &mut [SelectItem], next: &mut usize, values: &[Value]) {
    for it in items {
        if let SelectItem::Expr { expr, .. } = it {
            bind_expr(expr, next, values);
        }
    }
}

fn bind_limit(l: &mut LimitValue, next: &mut usize, values: &[Value]) {
    if let LimitValue::Param(e) = l {
        bind_expr(e, next, values);
    }
}

fn bind_from(t: &mut TableRef, next: &mut usize, values: &[Value]) {
    match t {
        TableRef::Table { .. } | TableRef::NoTable => {}
        TableRef::TableFunction { args, .. } => {
            args.iter_mut().for_each(|a| bind_expr(a, next, values));
        }
        TableRef::Derived { query, .. } => bind_compound(query, next, values),
        TableRef::Join {
            left, right, on, ..
        } => {
            bind_from(left, next, values);
            bind_from(right, next, values);
            if let Some(e) = on {
                bind_expr(e, next, values);
            }
        }
    }
}

fn bind_query(q: &mut Query, next: &mut usize, values: &[Value]) {
    bind_items(&mut q.items, next, values);
    bind_from(&mut q.from, next, values);
    if let Some(e) = &mut q.filter {
        bind_expr(e, next, values);
    }
    q.group_by
        .iter_mut()
        .for_each(|g| bind_expr(g, next, values));
    if let Some(h) = &mut q.having {
        bind_expr(h, next, values);
    }
    q.order_by
        .iter_mut()
        .for_each(|k| bind_expr(&mut k.expr, next, values));
    if let Some(l) = &mut q.limit {
        bind_limit(l, next, values);
    }
    bind_limit(&mut q.offset, next, values);
}

fn bind_body(b: &mut QueryBody, next: &mut usize, values: &[Value]) {
    match b {
        QueryBody::Select(q) => bind_query(q, next, values),
        QueryBody::Nested(cq) => bind_compound(cq, next, values),
        QueryBody::SetOp { left, right, .. } => {
            bind_body(left, next, values);
            bind_body(right, next, values);
        }
    }
}

fn bind_compound(cq: &mut CompoundQuery, next: &mut usize, values: &[Value]) {
    cq.ctes
        .iter_mut()
        .for_each(|c| bind_compound(&mut c.query, next, values));
    bind_body(&mut cq.body, next, values);
    cq.order_by
        .iter_mut()
        .for_each(|k| bind_expr(&mut k.expr, next, values));
    if let Some(l) = &mut cq.limit {
        bind_limit(l, next, values);
    }
    bind_limit(&mut cq.offset, next, values);
}

fn bind_expr(e: &mut Expr, next: &mut usize, values: &[Value]) {
    match e {
        Expr::Placeholder => {
            *e = Expr::Lit(values[*next].clone());
            *next += 1;
        }
        Expr::IndexedPlaceholder(n) => {
            let idx = *n;
            *e = Expr::Lit(values[idx - 1].clone());
            *next = (*next).max(idx);
        }
        Expr::Lit(_) | Expr::Col { .. } | Expr::InsertValues(_) => {}
        Expr::Subquery(cq) | Expr::Exists { query: cq, .. } => bind_compound(cq, next, values),
        Expr::InSubquery { expr, query, .. } => {
            bind_expr(expr, next, values);
            bind_compound(query, next, values);
        }
        Expr::Correlated { kind, keys, .. } => {
            if let CorrelatedKind::In { lhs, .. } = kind {
                bind_expr(lhs, next, values);
            }
            keys.iter_mut().for_each(|k| bind_expr(k, next, values));
        }
        Expr::InHashSet { expr, .. }
        | Expr::Not(expr)
        | Expr::Neg(expr)
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => bind_expr(expr, next, values),
        Expr::BinaryOp { left, right, .. } => {
            bind_expr(left, next, values);
            bind_expr(right, next, values);
        }
        Expr::InList { expr, list, .. } => {
            bind_expr(expr, next, values);
            list.iter_mut().for_each(|it| bind_expr(it, next, values));
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            bind_expr(expr, next, values);
            bind_expr(low, next, values);
            bind_expr(high, next, values);
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            bind_expr(expr, next, values);
            bind_expr(pattern, next, values);
        }
        Expr::Agg { arg, .. } => {
            if let Some(a) = arg {
                bind_expr(a, next, values);
            }
        }
        Expr::Func { args, .. } => args.iter_mut().for_each(|a| bind_expr(a, next, values)),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                bind_expr(o, next, values);
            }
            branches.iter_mut().for_each(|(c, t)| {
                bind_expr(c, next, values);
                bind_expr(t, next, values);
            });
            if let Some(el) = else_expr {
                bind_expr(el, next, values);
            }
        }
    }
}
