//! PostgreSQL `OID=0` (unspecified) parameter type inference from parsed AST
//! and live catalog schemas (`26-3`), strictly mirroring `placeholder_bind` order.

use crate::sql::parse::ast::{
    BinOp, CastSpec, CompoundQuery, CorrelatedKind, Expr, InsertSource, LimitValue, Query,
    QueryBody, SelectItem, Statement, TableRef,
};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::state::Shared;

use super::params::RewrittenPgSql;
use super::types::{
    sql_type_to_pg, OID_BOOL, OID_BYTEA, OID_DATE, OID_FLOAT8, OID_INT8, OID_NUMERIC, OID_TEXT,
    OID_TIMESTAMP,
};

struct InferCtx<'a> {
    shared: &'a Shared,
    param_indices: &'a [usize],
    oids: Vec<i32>,
    next_slot: usize,
}

type ScopeEntry = (Option<String>, TableSchema);

/// Infer PG type OIDs for every `$N` whose client-supplied OID is `0` (unspecified).
/// Explicit non-zero client OIDs (such as `OID_TEXT`) are never overwritten.
pub fn infer_pg_param_oids(
    shared: &Shared,
    stmt: &Statement,
    rewritten: &RewrittenPgSql,
    client_oids: &[i32],
) -> Vec<i32> {
    let mut oids = client_oids.to_vec();
    if oids.len() < rewritten.max_param {
        oids.resize(rewritten.max_param, 0);
    }
    if rewritten.max_param == 0 || oids.iter().all(|&o| o != 0) {
        return oids;
    }
    let mut ctx = InferCtx { shared, param_indices: &rewritten.param_indices, oids, next_slot: 0 };
    walk_stmt(&mut ctx, stmt);
    ctx.oids
}

fn record_placeholder(ctx: &mut InferCtx<'_>, slot: usize, hint: Option<i32>) {
    let Some(oid) = hint.filter(|&o| o != 0) else { return };
    if let Some(&pg_idx) = ctx.param_indices.get(slot) {
        if let Some(target) = pg_idx.checked_sub(1).and_then(|i| ctx.oids.get_mut(i)) {
            if *target == 0 {
                *target = oid;
            }
        }
    }
}

fn col_oid(tables: &[ScopeEntry], qual: Option<&str>, name: &str) -> Option<i32> {
    for (alias, schema) in tables {
        if let Some(q) = qual {
            let hit = alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(q))
                || schema.name.eq_ignore_ascii_case(q);
            if !hit {
                continue;
            }
        }
        if let Some(c) = schema.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
            return Some(sql_type_to_pg(c.sql_type).0);
        }
    }
    None
}

fn schema_col_oid(schema: Option<&TableSchema>, name: &str) -> Option<i32> {
    schema
        .and_then(|s| s.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)))
        .map(|c| sql_type_to_pg(c.sql_type).0)
}

fn cast_spec_oid(spec: &CastSpec) -> i32 {
    match spec {
        CastSpec::Signed | CastSpec::Unsigned => OID_INT8,
        CastSpec::Real => OID_FLOAT8,
        CastSpec::Decimal { .. } => OID_NUMERIC,
        CastSpec::Char(_) => OID_TEXT,
        CastSpec::Blob => OID_BYTEA,
    }
}

fn value_oid(v: &Value) -> Option<i32> {
    match v {
        Value::Null => None,
        Value::Bool(_) => Some(OID_BOOL),
        Value::Int(_) => Some(OID_INT8),
        Value::Double(_) => Some(OID_FLOAT8),
        Value::Decimal(_, _) => Some(OID_NUMERIC),
        Value::Date(_) => Some(OID_DATE),
        Value::DateTime(_) => Some(OID_TIMESTAMP),
        Value::Str(_) => Some(OID_TEXT),
        Value::Bytes(_) | Value::Vector(_) => Some(OID_BYTEA),
    }
}

fn infer_operand_oid(tables: &[ScopeEntry], expr: &Expr) -> Option<i32> {
    match expr {
        Expr::Col { table, name } => col_oid(tables, table.as_deref(), name),
        Expr::Lit(v) => value_oid(v),
        Expr::Cast { to, .. } => Some(cast_spec_oid(to)),
        Expr::Neg(inner) => infer_operand_oid(tables, inner).or(Some(OID_INT8)),
        Expr::Not(_) => Some(OID_BOOL),
        _ => None,
    }
}

fn collect_from_tables(shared: &Shared, from: &TableRef, out: &mut Vec<ScopeEntry>) {
    match from {
        TableRef::Table { name, alias, .. } => {
            if let Ok(Some(schema)) = catalog::lookup(shared, name) {
                out.push((alias.clone(), schema));
            }
        }
        TableRef::Join { left, right, .. } => {
            collect_from_tables(shared, left, out);
            collect_from_tables(shared, right, out);
        }
        TableRef::NoTable | TableRef::TableFunction { .. } | TableRef::Derived { .. } => {}
    }
}

fn walk_stmt(ctx: &mut InferCtx<'_>, stmt: &Statement) {
    match stmt {
        Statement::Select(q) => walk_query(ctx, q),
        Statement::ExplainQueryPlan(inner) | Statement::Explain(inner) => walk_stmt(ctx, inner),
        Statement::SelectCompound(cq) => walk_compound(ctx, cq),
        Statement::Pragma { arg: Some(e), .. } | Statement::VacuumInto { target: Some(e) } => {
            walk_expr(ctx, &[], e, None);
        }
        Statement::Insert { table, columns, source, conflict, returning } => {
            let schema = catalog::lookup(ctx.shared, table).ok().flatten();
            let scope: Vec<ScopeEntry> = schema.as_ref().map(|s| vec![(None, s.clone())]).unwrap_or_default();
            match source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for (idx, expr) in row.iter().enumerate() {
                            let hint = if !columns.is_empty() {
                                columns.get(idx).and_then(|c| schema_col_oid(schema.as_ref(), c))
                            } else {
                                schema.as_ref().and_then(|s| s.columns.get(idx)).map(|c| sql_type_to_pg(c.sql_type).0)
                            };
                            walk_expr(ctx, &scope, expr, hint);
                        }
                    }
                }
                InsertSource::LiteralValues(_) => {}
                InsertSource::Select(cq) => walk_compound(ctx, cq),
            }
            if let Some(assigns) = conflict.assignments() {
                for (col, expr) in assigns {
                    walk_expr(ctx, &scope, expr, schema_col_oid(schema.as_ref(), col));
                }
            }
            if let Some(pred) = conflict.filter() {
                walk_expr(ctx, &scope, pred, Some(OID_BOOL));
            }
            walk_items(ctx, &scope, returning);
        }
        Statement::Update { table, assignments, filter, order_by, limit, returning, .. } => {
            let schema = catalog::lookup(ctx.shared, table).ok().flatten();
            let scope: Vec<ScopeEntry> = schema.as_ref().map(|s| vec![(None, s.clone())]).unwrap_or_default();
            for (col, expr) in assignments {
                walk_expr(ctx, &scope, expr, schema_col_oid(schema.as_ref(), col));
            }
            if let Some(e) = filter { walk_expr(ctx, &scope, e, Some(OID_BOOL)); }
            for k in order_by { walk_expr(ctx, &scope, &k.expr, None); }
            if let Some(l) = limit { walk_limit(ctx, &scope, l); }
            walk_items(ctx, &scope, returning);
        }
        Statement::Delete { table, filter, order_by, limit, returning } => {
            let scope: Vec<ScopeEntry> = catalog::lookup(ctx.shared, table).ok().flatten().map(|s| vec![(None, s)]).unwrap_or_default();
            if let Some(e) = filter { walk_expr(ctx, &scope, e, Some(OID_BOOL)); }
            for k in order_by { walk_expr(ctx, &scope, &k.expr, None); }
            if let Some(l) = limit { walk_limit(ctx, &scope, l); }
            walk_items(ctx, &scope, returning);
        }
        _ => {}
    }
}

fn walk_items(ctx: &mut InferCtx<'_>, scope: &[ScopeEntry], items: &[SelectItem]) {
    for it in items {
        if let SelectItem::Expr { expr, .. } = it { walk_expr(ctx, scope, expr, None); }
    }
}

fn walk_limit(ctx: &mut InferCtx<'_>, scope: &[ScopeEntry], l: &LimitValue) {
    if let LimitValue::Param(e) = l { walk_expr(ctx, scope, e, Some(OID_INT8)); }
}

fn walk_from(ctx: &mut InferCtx<'_>, scope: &[ScopeEntry], t: &TableRef) {
    match t {
        TableRef::Table { .. } | TableRef::NoTable => {}
        TableRef::TableFunction { args, .. } => args.iter().for_each(|a| walk_expr(ctx, scope, a, None)),
        TableRef::Derived { query, .. } => walk_compound(ctx, query),
        TableRef::Join { left, right, on, .. } => {
            walk_from(ctx, scope, left);
            walk_from(ctx, scope, right);
            if let Some(e) = on { walk_expr(ctx, scope, e, Some(OID_BOOL)); }
        }
    }
}

fn walk_query(ctx: &mut InferCtx<'_>, q: &Query) {
    let mut scope: Vec<ScopeEntry> = Vec::new();
    collect_from_tables(ctx.shared, &q.from, &mut scope);
    walk_items(ctx, &scope, &q.items);
    walk_from(ctx, &scope, &q.from);
    if let Some(e) = &q.filter { walk_expr(ctx, &scope, e, Some(OID_BOOL)); }
    for g in &q.group_by { walk_expr(ctx, &scope, g, None); }
    if let Some(h) = &q.having { walk_expr(ctx, &scope, h, Some(OID_BOOL)); }
    for k in &q.order_by { walk_expr(ctx, &scope, &k.expr, None); }
    if let Some(l) = &q.limit { walk_limit(ctx, &scope, l); }
    walk_limit(ctx, &scope, &q.offset);
}

fn walk_body(ctx: &mut InferCtx<'_>, b: &QueryBody) {
    match b {
        QueryBody::Select(q) => walk_query(ctx, q),
        QueryBody::Nested(cq) => walk_compound(ctx, cq),
        QueryBody::SetOp { left, right, .. } => {
            walk_body(ctx, left);
            walk_body(ctx, right);
        }
    }
}

fn walk_compound(ctx: &mut InferCtx<'_>, cq: &CompoundQuery) {
    for c in &cq.ctes { walk_compound(ctx, &c.query); }
    walk_body(ctx, &cq.body);
    for k in &cq.order_by { walk_expr(ctx, &[], &k.expr, None); }
    if let Some(l) = &cq.limit { walk_limit(ctx, &[], l); }
    walk_limit(ctx, &[], &cq.offset);
}

fn walk_expr(ctx: &mut InferCtx<'_>, scope: &[ScopeEntry], e: &Expr, hint: Option<i32>) {
    match e {
        Expr::Placeholder => {
            let slot = ctx.next_slot;
            ctx.next_slot += 1;
            record_placeholder(ctx, slot, hint);
        }
        Expr::IndexedPlaceholder(n) => {
            if let Some(slot) = n.checked_sub(1) { record_placeholder(ctx, slot, hint); }
            ctx.next_slot = ctx.next_slot.max(*n);
        }
        Expr::Lit(_) | Expr::Col { .. } | Expr::InsertValues(_) => {}
        Expr::Subquery(cq) | Expr::Exists { query: cq, .. } => walk_compound(ctx, cq),
        Expr::InSubquery { expr, query, .. } => {
            walk_expr(ctx, scope, expr, None);
            walk_compound(ctx, query);
        }
        Expr::Correlated { kind, keys, .. } => {
            if let CorrelatedKind::In { lhs, .. } = kind { walk_expr(ctx, scope, lhs, None); }
            for k in keys { walk_expr(ctx, scope, k, None); }
        }
        Expr::InHashSet { expr, .. } | Expr::IsNull { expr, .. } => walk_expr(ctx, scope, expr, None),
        Expr::Not(expr) => walk_expr(ctx, scope, expr, Some(OID_BOOL)),
        Expr::Neg(expr) => walk_expr(ctx, scope, expr, hint.or(Some(OID_INT8))),
        Expr::Cast { expr, to } => walk_expr(ctx, scope, expr, Some(cast_spec_oid(to))),
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinOp::And | BinOp::Or | BinOp::LogicalXor) {
                walk_expr(ctx, scope, left, Some(OID_BOOL));
                walk_expr(ctx, scope, right, Some(OID_BOOL));
            } else {
                let l_hint = infer_operand_oid(scope, right).or(hint);
                let r_hint = infer_operand_oid(scope, left).or(hint);
                walk_expr(ctx, scope, left, l_hint);
                walk_expr(ctx, scope, right, r_hint);
            }
        }
        Expr::InList { expr, list, .. } => {
            let elem_hint = infer_operand_oid(scope, expr);
            walk_expr(ctx, scope, expr, None);
            for it in list { walk_expr(ctx, scope, it, elem_hint); }
        }
        Expr::Between { expr, low, high, .. } => {
            let bound_hint = infer_operand_oid(scope, expr);
            walk_expr(ctx, scope, expr, None);
            walk_expr(ctx, scope, low, bound_hint);
            walk_expr(ctx, scope, high, bound_hint);
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            walk_expr(ctx, scope, expr, Some(OID_TEXT));
            walk_expr(ctx, scope, pattern, Some(OID_TEXT));
        }
        Expr::Case { operand, branches, else_expr } => {
            let op_hint = operand.as_deref().and_then(|o| infer_operand_oid(scope, o));
            if let Some(op) = operand { walk_expr(ctx, scope, op, None); }
            for (w, t) in branches {
                walk_expr(ctx, scope, w, op_hint.or(Some(OID_BOOL)));
                walk_expr(ctx, scope, t, hint);
            }
            if let Some(el) = else_expr { walk_expr(ctx, scope, el, hint); }
        }
        Expr::Agg { arg: Some(a), .. } => walk_expr(ctx, scope, a, None),
        Expr::Agg { arg: None, .. } => {}
        Expr::Func { args, .. } => args.iter().for_each(|a| walk_expr(ctx, scope, a, None)),
    }
}
