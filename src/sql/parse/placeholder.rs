//! Prepared-statement placeholder counting and binding (`?` and SQLite `?1`, `?2`, ...).

use crate::sql::parse::ast::*;

/// Count required parameter slots (`max(sequential '?', highest '?N')`).
pub fn placeholder_count(stmt: &Statement) -> usize {
    let mut seq = 0usize;
    let mut max_idx = 0usize;
    walk_stmt(stmt, &mut |e| match e {
        Expr::Placeholder => seq += 1,
        Expr::IndexedPlaceholder(n) => max_idx = max_idx.max(*n),
        _ => {}
    });
    seq.max(max_idx)
}

pub use super::placeholder_bind::bind_placeholders;

fn walk_stmt(stmt: &Statement, f: &mut impl FnMut(&Expr)) {
    match stmt {
        Statement::Select(q) => walk_query(q, f),
        Statement::ExplainQueryPlan(inner) => walk_stmt(inner, f),
        Statement::SelectCompound(cq) => walk_compound(cq, f),
        Statement::Pragma { arg: Some(e), .. } | Statement::VacuumInto { target: Some(e) } => {
            walk_expr(e, f);
        }
        Statement::Insert {
            source,
            conflict,
            returning,
            ..
        } => {
            match source {
                InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| walk_expr(e, f)),
                InsertSource::LiteralValues(_) => {}
                InsertSource::Select(cq) => walk_compound(cq, f),
            }
            if let Some(a) = conflict.assignments() {
                a.iter().for_each(|(_, e)| walk_expr(e, f));
            }
            if let Some(pred) = conflict.filter() {
                walk_expr(pred, f);
            }
            walk_items(returning, f);
        }
        Statement::Update {
            assignments,
            filter,
            order_by,
            limit,
            returning,
            ..
        } => {
            assignments.iter().for_each(|(_, e)| walk_expr(e, f));
            if let Some(e) = filter {
                walk_expr(e, f);
            }
            order_by.iter().for_each(|k| walk_expr(&k.expr, f));
            if let Some(l) = limit {
                walk_limit(l, f);
            }
            walk_items(returning, f);
        }
        Statement::Delete {
            filter,
            order_by,
            limit,
            returning,
            ..
        } => {
            if let Some(e) = filter {
                walk_expr(e, f);
            }
            order_by.iter().for_each(|k| walk_expr(&k.expr, f));
            if let Some(l) = limit {
                walk_limit(l, f);
            }
            walk_items(returning, f);
        }
        _ => {}
    }
}

fn walk_items(items: &[SelectItem], f: &mut impl FnMut(&Expr)) {
    for it in items {
        if let SelectItem::Expr { expr, .. } = it {
            walk_expr(expr, f);
        }
    }
}

fn walk_limit(l: &LimitValue, f: &mut impl FnMut(&Expr)) {
    if let LimitValue::Param(e) = l {
        walk_expr(e, f);
    }
}

fn walk_from(t: &TableRef, f: &mut impl FnMut(&Expr)) {
    match t {
        TableRef::Table { .. } | TableRef::NoTable => {}
        TableRef::TableFunction { args, .. } => args.iter().for_each(|a| walk_expr(a, f)),
        TableRef::Derived { query, .. } => walk_compound(query, f),
        TableRef::Join {
            left, right, on, ..
        } => {
            walk_from(left, f);
            walk_from(right, f);
            if let Some(e) = on {
                walk_expr(e, f);
            }
        }
    }
}

fn walk_query(q: &Query, f: &mut impl FnMut(&Expr)) {
    walk_items(&q.items, f);
    walk_from(&q.from, f);
    if let Some(e) = &q.filter {
        walk_expr(e, f);
    }
    q.group_by.iter().for_each(|g| walk_expr(g, f));
    if let Some(h) = &q.having {
        walk_expr(h, f);
    }
    q.order_by.iter().for_each(|k| walk_expr(&k.expr, f));
    if let Some(l) = &q.limit {
        walk_limit(l, f);
    }
    walk_limit(&q.offset, f);
}

fn walk_body(b: &QueryBody, f: &mut impl FnMut(&Expr)) {
    match b {
        QueryBody::Select(q) => walk_query(q, f),
        QueryBody::Nested(cq) => walk_compound(cq, f),
        QueryBody::SetOp { left, right, .. } => {
            walk_body(left, f);
            walk_body(right, f);
        }
    }
}

fn walk_compound(cq: &CompoundQuery, f: &mut impl FnMut(&Expr)) {
    cq.ctes.iter().for_each(|c| walk_compound(&c.query, f));
    walk_body(&cq.body, f);
    cq.order_by.iter().for_each(|k| walk_expr(&k.expr, f));
    if let Some(l) = &cq.limit {
        walk_limit(l, f);
    }
    walk_limit(&cq.offset, f);
}

fn walk_expr(x: &Expr, f: &mut impl FnMut(&Expr)) {
    f(x);
    match x {
        Expr::Placeholder
        | Expr::IndexedPlaceholder(_)
        | Expr::Lit(_)
        | Expr::Col { .. }
        | Expr::InsertValues(_)
        | Expr::Correlated { .. } => {}
        Expr::Subquery(cq) | Expr::Exists { query: cq, .. } => walk_compound(cq, f),
        Expr::InSubquery {
            expr, query: cq, ..
        } => {
            walk_expr(expr, f);
            walk_compound(cq, f);
        }
        Expr::InHashSet { expr, .. }
        | Expr::Not(expr)
        | Expr::Neg(expr)
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => walk_expr(expr, f),
        Expr::BinaryOp { left, right, .. } => {
            walk_expr(left, f);
            walk_expr(right, f);
        }
        Expr::InList { expr, list, .. } => {
            walk_expr(expr, f);
            list.iter().for_each(|it| walk_expr(it, f));
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            walk_expr(expr, f);
            walk_expr(low, f);
            walk_expr(high, f);
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            walk_expr(expr, f);
            walk_expr(pattern, f);
        }
        Expr::Agg { arg, .. } => {
            if let Some(a) = arg {
                walk_expr(a, f);
            }
        }
        Expr::Func { args, .. } => args.iter().for_each(|a| walk_expr(a, f)),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                walk_expr(o, f);
            }
            branches.iter().for_each(|(c, t)| {
                walk_expr(c, f);
                walk_expr(t, f);
            });
            if let Some(e) = else_expr {
                walk_expr(e, f);
            }
        }
    }
}
