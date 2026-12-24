//! AST-level table-name namespace rewriter for Hrana multi-file isolation (`11-4`).

use std::collections::{HashMap, HashSet};

use crate::sql::parse::ast::{
    CompoundQuery, Expr, InsertSource, Query, QueryBody, SelectItem, Statement, TableRef,
};
use crate::sql::storage::schema::Value;

use super::namespace::{is_system_table, qualify_table};

pub fn rewrite_stmt_for_namespace(
    stmt: &mut Statement,
    ns: &str,
    attached: &HashMap<String, String>,
) {
    let empty = HashSet::new();
    match stmt {
        Statement::CreateTable {
            name, foreign_keys, ..
        } => {
            *name = qualify_table(name, ns, attached, &empty);
            for fk in foreign_keys {
                fk.ref_table = qualify_table(&fk.ref_table, ns, attached, &empty);
            }
        }

        Statement::RenameTable { from, to } => {
            *from = qualify_table(from, ns, attached, &empty);
            *to = qualify_table(to, ns, attached, &empty);
        }
        Statement::CreateIndex { table: t, .. }
        | Statement::CreateVectorIndex { table: t, .. }
        | Statement::DropIndex { table: t, .. }
        | Statement::AddColumn { table: t, .. }
        | Statement::DropColumn { table: t, .. }
        | Statement::RenameColumn { table: t, .. }
        | Statement::DropTable { name: t, .. }
        | Statement::TruncateTable { name: t }
        | Statement::DropTrigger { name: t, .. }
        | Statement::ShowColumns(t)
        | Statement::ShowFullColumns(t)
        | Statement::ShowIndexes(t)
        | Statement::ShowCreateTable(t) => *t = qualify_table(t, ns, attached, &empty),
        Statement::CreateTrigger { name, table, .. } => {
            *name = qualify_table(name, ns, attached, &empty);
            *table = qualify_table(table, ns, attached, &empty);
        }

        Statement::Insert { table, source, .. } => {
            *table = qualify_table(table, ns, attached, &empty);
            if let InsertSource::Select(cq) = source {
                rewrite_compound(cq, ns, attached, &empty);
            }
        }
        Statement::Update { table, filter, .. } | Statement::Delete { table, filter, .. } => {
            *table = qualify_table(table, ns, attached, &empty);
            if let Some(e) = filter {
                rewrite_expr(e, ns, attached, &empty);
            }
        }
        Statement::Select(q) => rewrite_query(q, ns, attached, &empty),
        Statement::SelectCompound(cq) => rewrite_compound(cq, ns, attached, &empty),
        Statement::Explain(inner) | Statement::ExplainQueryPlan(inner) => {
            rewrite_stmt_for_namespace(inner, ns, attached);
        }

        Statement::Pragma {
            name,
            arg: Some(Expr::Lit(Value::Str(ref mut tbl))),
            ..
        } if matches!(
            name.to_ascii_lowercase().as_str(),
            "table_info" | "table_xinfo" | "index_list" | "foreign_key_list"
        ) =>
        {
            *tbl = qualify_table(tbl, ns, attached, &empty);
        }
        _ => {}
    }
}

fn rewrite_compound(
    cq: &mut CompoundQuery,
    ns: &str,
    attached: &HashMap<String, String>,
    outer: &HashSet<String>,
) {
    let mut ctes = outer.clone();
    for cte in &mut cq.ctes {
        rewrite_compound(&mut cte.query, ns, attached, &ctes);
        ctes.insert(cte.name.to_ascii_lowercase());
    }
    rewrite_body(&mut cq.body, ns, attached, &ctes);
}

fn rewrite_body(
    body: &mut QueryBody,
    ns: &str,
    attached: &HashMap<String, String>,
    ctes: &HashSet<String>,
) {
    match body {
        QueryBody::Select(q) => rewrite_query(q, ns, attached, ctes),
        QueryBody::Nested(cq) => rewrite_compound(cq, ns, attached, ctes),
        QueryBody::SetOp { left, right, .. } => {
            rewrite_body(left, ns, attached, ctes);
            rewrite_body(right, ns, attached, ctes);
        }
    }
}

fn rewrite_query(
    q: &mut Query,
    ns: &str,
    attached: &HashMap<String, String>,
    ctes: &HashSet<String>,
) {
    rewrite_table_ref(&mut q.from, ns, attached, ctes);
    if let Some(ref mut f) = q.filter {
        rewrite_expr(f, ns, attached, ctes);
    }
    if let Some(ref mut h) = q.having {
        rewrite_expr(h, ns, attached, ctes);
    }
    for item in &mut q.items {
        if let SelectItem::Expr { expr, .. } = item {
            rewrite_expr(expr, ns, attached, ctes);
        }
    }
}

fn rewrite_table_ref(
    tref: &mut TableRef,
    ns: &str,
    attached: &HashMap<String, String>,
    ctes: &HashSet<String>,
) {
    match tref {
        TableRef::Table { name, alias, .. } => {
            if alias.is_none()
                && !is_system_table(name)
                && !ctes.contains(&name.to_ascii_lowercase())
            {
                let bare = name
                    .rsplit_once('.')
                    .map(|(_, b)| b)
                    .unwrap_or(name.as_str());
                *alias = Some(bare.to_string());
            }
            *name = qualify_table(name, ns, attached, ctes);
        }
        TableRef::Join {
            left, right, on, ..
        } => {
            rewrite_table_ref(left, ns, attached, ctes);
            rewrite_table_ref(right, ns, attached, ctes);
            if let Some(e) = on {
                rewrite_expr(e, ns, attached, ctes);
            }
        }
        TableRef::Derived { query, .. } => rewrite_compound(query, ns, attached, ctes),
        TableRef::NoTable | TableRef::TableFunction { .. } => {}
    }
}

fn rewrite_expr(
    e: &mut Expr,
    ns: &str,
    attached: &HashMap<String, String>,
    ctes: &HashSet<String>,
) {
    match e {
        Expr::Subquery(cq) | Expr::Exists { query: cq, .. } => {
            rewrite_compound(cq, ns, attached, ctes)
        }
        Expr::InSubquery { expr, query, .. } => {
            rewrite_expr(expr, ns, attached, ctes);
            rewrite_compound(query, ns, attached, ctes);
        }
        Expr::BinaryOp { left, right, .. } => {
            rewrite_expr(left, ns, attached, ctes);
            rewrite_expr(right, ns, attached, ctes);
        }
        Expr::Not(inner)
        | Expr::Neg(inner)
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => {
            rewrite_expr(inner, ns, attached, ctes);
        }
        Expr::Func { args, .. } => {
            for a in args {
                rewrite_expr(a, ns, attached, ctes);
            }
        }
        _ => {}
    }
}
