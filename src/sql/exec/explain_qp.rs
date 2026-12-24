//! SQLite-compatible `EXPLAIN QUERY PLAN` 4-column renderer (`id, parent, notused, detail`).

use crate::sql::exec::{txn_ddl, ColMeta, ExecOutcome};
use crate::sql::parse::ast::{BinOp, CompoundQuery, Expr, Query, QueryBody, Statement, TableRef};
use crate::sql::parse::error::SqlResult;
use crate::sql::plan::{self, collect_conjuncts, Path};
use crate::sql::storage::schema::{IndexDef, SqlType, TableSchema, Value};
use crate::sql::tx::Txn;
use crate::state::Shared;

pub(crate) fn run(shared: &Shared, txn: Option<&Txn>, stmt: &Statement) -> SqlResult<ExecOutcome> {
    let columns = vec![
        ColMeta::computed("", "id", SqlType::Int),
        ColMeta::computed("", "parent", SqlType::Int),
        ColMeta::computed("", "notused", SqlType::Int),
        ColMeta::computed("", "detail", SqlType::VarChar),
    ];
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut next_id = 1i64;
    explain_stmt(shared, txn, stmt, 0, &mut next_id, &mut rows)?;
    if rows.is_empty() {
        push_row(&mut rows, &mut next_id, 0, "SCAN CONSTANT ROW".into());
    }
    Ok(ExecOutcome::Rows { columns, rows })
}

fn push_row(rows: &mut Vec<Vec<Value>>, next_id: &mut i64, parent: i64, detail: String) -> i64 {
    let id = *next_id;
    *next_id += 1;
    rows.push(vec![
        Value::Int(id),
        Value::Int(parent),
        Value::Int(0),
        Value::Str(detail),
    ]);
    id
}

fn explain_stmt(
    shared: &Shared,
    txn: Option<&Txn>,
    stmt: &Statement,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) -> SqlResult<()> {
    match stmt {
        Statement::Select(q) => explain_query(shared, txn, q, parent, next_id, rows),
        Statement::SelectCompound(cq) => explain_compound(shared, txn, cq, parent, next_id, rows),
        Statement::Insert {
            source: crate::sql::parse::ast::InsertSource::Select(cq),
            ..
        } => explain_compound(shared, txn, cq, parent, next_id, rows),
        _ => Ok(()),
    }
}

fn explain_compound(
    shared: &Shared,
    txn: Option<&Txn>,
    cq: &CompoundQuery,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) -> SqlResult<()> {
    for cte in &cq.ctes {
        let cte_id = push_row(rows, next_id, parent, format!("MATERIALIZE {}", cte.name));
        explain_compound(shared, txn, &cte.query, cte_id, next_id, rows)?;
    }
    explain_body(shared, txn, &cq.body, parent, next_id, rows)
}

fn explain_body(
    shared: &Shared,
    txn: Option<&Txn>,
    body: &QueryBody,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) -> SqlResult<()> {
    match body {
        QueryBody::Select(q) => explain_query(shared, txn, q, parent, next_id, rows),
        QueryBody::Nested(cq) => explain_compound(shared, txn, cq, parent, next_id, rows),
        QueryBody::SetOp { left, right, .. } => {
            let cid = push_row(rows, next_id, parent, "COMPOUND QUERY".into());
            explain_body(shared, txn, left, cid, next_id, rows)?;
            explain_body(shared, txn, right, cid, next_id, rows)
        }
    }
}

fn explain_query(
    shared: &Shared,
    txn: Option<&Txn>,
    q: &Query,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) -> SqlResult<()> {
    match &q.from {
        TableRef::Table {
            name,
            alias,
            index_hint,
        } => {
            let label = display_table(name, alias.as_deref());
            let detail = match txn_ddl::lookup_effective(shared, txn, name)? {
                Some(schema) => {
                    plan_single_table(shared, &schema, alias.as_deref(), q, index_hint, &label)?
                }
                None => format!("SCAN {label}"),
            };
            push_row(rows, next_id, parent, detail);
        }
        TableRef::TableFunction { name, alias, .. } => {
            let label = alias.as_deref().unwrap_or(name);
            push_row(
                rows,
                next_id,
                parent,
                format!("SCAN {label} VIRTUAL TABLE INDEX 0:"),
            );
        }
        TableRef::Derived { query, alias } => {
            let sid = push_row(rows, next_id, parent, format!("CO-ROUTINE {alias}"));
            explain_compound(shared, txn, query, sid, next_id, rows)?;
        }
        TableRef::Join {
            left, right, on, ..
        } => {
            explain_from_side(shared, txn, left, None, parent, next_id, rows)?;
            explain_from_side(shared, txn, right, on.as_ref(), parent, next_id, rows)?;
        }
        TableRef::NoTable => {}
    }
    if let Some(filter) = &q.filter {
        explain_expr_subqueries(shared, txn, filter, parent, next_id, rows)?;
    }
    Ok(())
}

fn explain_from_side(
    shared: &Shared,
    txn: Option<&Txn>,
    side: &TableRef,
    join_on: Option<&Expr>,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) -> SqlResult<()> {
    match side {
        TableRef::Table { name, alias, .. } => {
            let label = display_table(name, alias.as_deref());
            let detail = match (join_on, txn_ddl::lookup_effective(shared, txn, name)?) {
                (Some(on_expr), Some(schema)) => {
                    plan_join_lookup(&schema, alias.as_deref(), on_expr, &label)
                }
                _ => format!("SCAN {label}"),
            };
            push_row(rows, next_id, parent, detail);
            Ok(())
        }
        TableRef::TableFunction { name, alias, .. } => {
            let label = alias.as_deref().unwrap_or(name);
            push_row(
                rows,
                next_id,
                parent,
                format!("SCAN {label} VIRTUAL TABLE INDEX 0:"),
            );
            Ok(())
        }
        TableRef::Derived { query, alias } => {
            let sid = push_row(rows, next_id, parent, format!("CO-ROUTINE {alias}"));
            explain_compound(shared, txn, query, sid, next_id, rows)
        }
        TableRef::Join {
            left, right, on, ..
        } => {
            explain_from_side(shared, txn, left, None, parent, next_id, rows)?;
            explain_from_side(shared, txn, right, on.as_ref(), parent, next_id, rows)
        }
        TableRef::NoTable => Ok(()),
    }
}

fn plan_single_table(
    shared: &Shared,
    schema: &TableSchema,
    alias: Option<&str>,
    q: &Query,
    hint: &crate::sql::parse::ast::IndexHint,
    label: &str,
) -> SqlResult<String> {
    let path = plan::plan_query(&shared.store, schema, alias, q, hint, true)?;
    Ok(match path {
        Path::IndexLookup { index, .. } | Path::CoveringIndexScan { index, .. } => {
            let def = schema
                .indexes
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(&index.name));
            let pred = def
                .map(format_index_pred)
                .unwrap_or_else(|| format!("{}=?", index.column));
            format!("SEARCH {label} USING INDEX {} ({pred})", index.name)
        }
        Path::PkLookup { .. } | Path::PkRange { .. } => {
            let pk_pred = schema
                .pk
                .iter()
                .map(|c| format!("{c}=?"))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!("SEARCH {label} USING PRIMARY KEY ({pk_pred})")
        }
        Path::SeqScan => format!("SCAN {label}"),
    })
}

fn plan_join_lookup(
    schema: &TableSchema,
    alias: Option<&str>,
    on_expr: &Expr,
    label: &str,
) -> String {
    let mut conjuncts = Vec::new();
    collect_conjuncts(on_expr, &mut conjuncts);
    let eq_cols: Vec<String> = conjuncts
        .iter()
        .filter_map(|c| match c {
            Expr::BinaryOp {
                op: BinOp::Eq,
                left,
                right,
            } => col_name_for(left, &schema.name, alias)
                .or_else(|| col_name_for(right, &schema.name, alias)),
            _ => None,
        })
        .collect();
    if !schema.pk.is_empty()
        && schema
            .pk
            .iter()
            .all(|pk| eq_cols.iter().any(|c| c.eq_ignore_ascii_case(pk)))
    {
        let pred = schema
            .pk
            .iter()
            .map(|c| format!("{c}=?"))
            .collect::<Vec<_>>()
            .join(" AND ");
        return format!("SEARCH {label} USING PRIMARY KEY ({pred})");
    }
    for def in &schema.indexes {
        if def.vector.is_some() {
            continue;
        }
        let cols = def.effective_columns();
        if let Some(first) = cols.first() {
            if first.expr_sql.is_none()
                && eq_cols.iter().any(|c| c.eq_ignore_ascii_case(&first.name))
            {
                return format!("SEARCH {label} USING INDEX {} ({}=?)", def.name, first.name);
            }
        }
    }
    format!("SCAN {label}")
}

fn col_name_for(expr: &Expr, table: &str, alias: Option<&str>) -> Option<String> {
    let Expr::Col { table: q, name } = expr else {
        return None;
    };
    match q.as_deref() {
        None => Some(name.clone()),
        Some(t) if t.eq_ignore_ascii_case(table) => Some(name.clone()),
        Some(t) if alias.is_some_and(|a| a.eq_ignore_ascii_case(t)) => Some(name.clone()),
        _ => None,
    }
}

fn format_index_pred(def: &IndexDef) -> String {
    def.effective_columns()
        .into_iter()
        .map(|c| {
            let k = c.expr_sql.unwrap_or(c.name);
            format!("{k}=?")
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn display_table(name: &str, alias: Option<&str>) -> String {
    alias.unwrap_or(name).to_string()
}

fn explain_expr_subqueries(
    shared: &Shared,
    txn: Option<&Txn>,
    expr: &Expr,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) -> SqlResult<()> {
    match expr {
        Expr::Subquery(cq)
        | Expr::Exists { query: cq, .. }
        | Expr::InSubquery { query: cq, .. } => {
            let sid = push_row(rows, next_id, parent, "LIST SUBQUERY".into());
            explain_compound(shared, txn, cq, sid, next_id, rows)
        }
        Expr::BinaryOp { left, right, .. } => {
            explain_expr_subqueries(shared, txn, left, parent, next_id, rows)?;
            explain_expr_subqueries(shared, txn, right, parent, next_id, rows)
        }
        Expr::Not(e) | Expr::Neg(e) | Expr::IsNull { expr: e, .. } | Expr::Cast { expr: e, .. } => {
            explain_expr_subqueries(shared, txn, e, parent, next_id, rows)
        }
        _ => Ok(()),
    }
}
