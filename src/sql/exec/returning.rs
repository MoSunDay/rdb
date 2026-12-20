//! `RETURNING` projection helper shared across INSERT / ON CONFLICT / UPDATE / DELETE (03-2).

use crate::sql::exec::expr::eval;
use crate::sql::exec::scan::{self, FromScope};
use crate::sql::exec::{ColMeta, ExecOutcome};
use crate::sql::parse::ast::{Expr, SelectItem};
use crate::sql::parse::error::SqlResult;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};

/// Validate `RETURNING` column references against `schema` BEFORE applying writes.
pub(crate) fn validate_returning(schema: &TableSchema, items: &[SelectItem]) -> SqlResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let scope = single_scope(schema);
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            scan::check_expr(expr, &scope)?;
        }
    }
    Ok(())
}

/// Project committed/modified rows through `returning` into `ExecOutcome::Rows`.
pub(crate) fn project_returning(
    schema: &TableSchema,
    items: &[SelectItem],
    rows: &[Vec<Value>],
) -> SqlResult<ExecOutcome> {
    let scope = single_scope(schema);
    let expanded = expand_returning(schema, items);
    let columns: Vec<ColMeta> = expanded.iter().map(|(_, m)| m.clone()).collect();
    let mut out_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let mut projected = Vec::with_capacity(expanded.len());
        for (expr, _) in &expanded {
            projected.push(eval(expr, &scope, row)?);
        }
        out_rows.push(projected);
    }
    Ok(ExecOutcome::Rows {
        columns,
        rows: out_rows,
    })
}

fn single_scope(schema: &TableSchema) -> FromScope {
    let mut scope = FromScope::default();
    scope.sides.push(scan::table_side(schema, &None));
    scope
}

fn expand_returning(schema: &TableSchema, items: &[SelectItem]) -> Vec<(Expr, ColMeta)> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard => {
                for (i, c) in schema.columns.iter().enumerate() {
                    let is_pk = schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name));
                    out.push((
                        Expr::Col {
                            table: None,
                            name: c.name.clone(),
                        },
                        ColMeta {
                            name: c.name.clone(),
                            table: schema.name.clone(),
                            sql_type: c.sql_type,
                            nullable: c.nullable,
                            primary: is_pk && i < schema.columns.len(),
                        },
                    ));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let (name, sql_type, nullable, is_pk) = infer_meta(schema, expr, alias.as_deref());
                out.push((
                    expr.clone(),
                    ColMeta {
                        name,
                        table: schema.name.clone(),
                        sql_type,
                        nullable,
                        primary: is_pk,
                    },
                ));
            }
        }
    }
    out
}

fn infer_meta(
    schema: &TableSchema,
    expr: &Expr,
    alias: Option<&str>,
) -> (String, SqlType, bool, bool) {
    if let Expr::Col { name, .. } = expr {
        if let Some(idx) = schema.column_index(name) {
            let c = &schema.columns[idx];
            let is_pk = schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name));
            return (
                alias.map(str::to_string).unwrap_or_else(|| c.name.clone()),
                c.sql_type,
                c.nullable,
                is_pk,
            );
        }
    }
    let label = alias
        .map(str::to_string)
        .unwrap_or_else(|| format!("{expr:?}"));
    let ty = match expr {
        Expr::Lit(Value::Int(_)) => SqlType::Int,
        Expr::Lit(Value::Double(_)) => SqlType::Double,
        Expr::Lit(Value::Bool(_)) => SqlType::Bool,
        Expr::Lit(Value::Bytes(_)) => SqlType::Blob,
        _ => SqlType::VarChar,
    };
    (label, ty, true, false)
}

/// Rewrite subqueries (`WHERE id IN (SELECT ... ORDER BY ... LIMIT ?)`) inside UPDATE/DELETE filters.
pub(crate) async fn rewrite_dml_filter(
    shared: &crate::state::Shared,
    sess: &crate::sql::exec::SqlSession,
    scope: &FromScope,
    filter: Option<Expr>,
) -> SqlResult<Option<Expr>> {
    let Some(f) = filter else {
        return Ok(None);
    };
    let read_ts = sess.txn.as_ref().map(|t| t.read_ts).unwrap_or_else(|| {
        shared.sql_ts.sync_cursor_frontier();
        shared.sql_ts.now()
    });
    let ctes = crate::sql::exec::relation::CteScope::default();
    let subq = crate::sql::exec::subquery::SubqCtx {
        shared,
        read_ts,
        txn: sess.txn.as_ref(),
        ctes: &ctes,
        outer: None,
    };
    let rw = crate::sql::exec::subquery::rewrite_expr(&f, &subq).await?;
    scan::check_expr(&rw, scope)?;
    Ok(Some(rw))
}

/// ER 1062 for a pk move landing on an occupied pk.
pub(crate) fn pk_dup_entry(
    schema: &TableSchema,
    row: &[Value],
) -> crate::sql::parse::error::SqlError {
    let pk = schema.pk_indices();
    if pk.len() == 1 {
        return crate::sql::index::dup_entry(&row[pk[0]], "PRIMARY");
    }
    let shown = pk
        .iter()
        .map(|&i| crate::sql::index::keys::value_display(&row[i]))
        .collect::<Vec<_>>()
        .join("-");
    crate::sql::parse::error::SqlError::new(
        crate::sql::parse::error::ErrorCode::DupEntry,
        format!("Duplicate entry '{shown}' for key 'PRIMARY'"),
    )
}

/// Human label of an INSERT flavor for reject messages.
pub(crate) fn conflict_label(
    conflict: &crate::sql::parse::ast::ConflictAction,
    source: &crate::sql::parse::ast::InsertSource,
) -> &'static str {
    use crate::sql::parse::ast::{ConflictAction, InsertSource};
    match (conflict, source) {
        (ConflictAction::Replace, _) => "REPLACE INTO",
        (ConflictAction::Ignore, _) => "INSERT IGNORE",
        (ConflictAction::OnConflict(_), _) => "ON CONFLICT",
        (ConflictAction::OnDuplicate(_), _) => "ON DUPLICATE KEY UPDATE",
        (ConflictAction::Error, InsertSource::Select(_)) => "INSERT ... SELECT",
        (ConflictAction::Error, InsertSource::Values(_)) => "INSERT",
    }
}
