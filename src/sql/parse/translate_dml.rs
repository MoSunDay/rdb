//! DML translation: the INSERT family (M2), plus UPDATE / DELETE.
//! Owns plain INSERT, `REPLACE INTO`, `ON DUPLICATE KEY UPDATE`,
//! `INSERT ... SET` and `INSERT ... SELECT` source shapes, and the
//! single-table UPDATE/DELETE targets with their ORDER BY keys and
//! `LIMIT <literal | ?>` operands; `translate.rs` dispatches here so
//! the shared walker/translate surface stays narrow.
//!
//! MySQL semantics kept at parse time:
//! - `VALUES(col)` is legal ONLY inside ODKU assignments (it refers to
//!   the incoming row); anywhere else it is a parse error. Inside an
//!   assignment it becomes the IR marker [`Expr::InsertValues`].
//! - `INSERT ... SET a = e, b = e` is exactly a named single-row
//!   VALUES list, normalized here.
//! - `REPLACE INTO` + `ON DUPLICATE KEY UPDATE` together is a parse
//!   error (MySQL rejects the combination too).

use sqlparser::ast::{FromTable, SetExpr, TableFactor, TableWithJoins};

use crate::sql::parse::ast::{Expr, InsertSource, Statement};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::parse::expr::translate_expr;
use crate::sql::parse::order_limit::translate_limit_value;
use crate::sql::parse::query::translate_compound;
use crate::sql::parse::translate::{object_name, translate_order};

/// Translate one sqlparser `Insert` into the IR `Statement::Insert`.
pub(crate) fn translate_insert(i: sqlparser::ast::Insert) -> SqlResult<Statement> {
    if i.insert_alias.is_some() {
        return Err(SqlError::unsupported("INSERT row aliases"));
    }
    let table = match &i.table {
        sqlparser::ast::TableObject::TableName(n) => object_name(n)?,
        other => return Err(SqlError::unsupported(format!("INSERT target {other}"))),
    };
    let conflict =
        super::translate_sqlite::translate_insert_conflict(&i, &|e| rewrite_values(e, true))?;
    let returning = super::translate_sqlite::translate_returning(i.returning.as_deref())?;
    let (columns, source) = source_of(&i)?;
    Ok(Statement::Insert {
        table,
        columns,
        source,
        conflict,
        returning,
    })
}

/// One `target = value` assignment (ODKU and INSERT ... SET share it).
fn assignment(a: &sqlparser::ast::Assignment) -> SqlResult<(String, Expr)> {
    let sqlparser::ast::AssignmentTarget::ColumnName(n) = &a.target else {
        return Err(SqlError::unsupported("tuple assignment targets"));
    };
    Ok((object_name(n)?, translate_expr(&a.value)?))
}

/// Column list + row source: the SET form normalizes to a named
/// single-row VALUES list; otherwise the source query must be literal
/// VALUES tuples or a SELECT (INSERT ... SELECT).
fn source_of(i: &sqlparser::ast::Insert) -> SqlResult<(Vec<String>, InsertSource)> {
    let columns = i
        .columns
        .iter()
        .map(object_name)
        .collect::<SqlResult<Vec<String>>>()?;
    if !i.assignments.is_empty() {
        // INSERT ... SET: exactly a one-row named column list.
        if i.source.is_some() {
            return Err(SqlError::parse(
                "INSERT ... SET takes no VALUES/SELECT source",
            ));
        }
        let mut cols = Vec::with_capacity(i.assignments.len());
        let mut row = Vec::with_capacity(i.assignments.len());
        for a in &i.assignments {
            let (col, e) = assignment(a)?;
            reject_values_fn(&e)?;
            cols.push(col);
            row.push(e);
        }
        return Ok((cols, InsertSource::Values(vec![row])));
    }
    let source = i
        .source
        .as_deref()
        .ok_or_else(|| SqlError::parse("INSERT needs VALUES, SELECT or SET"))?;
    if source.with.is_some() {
        return Err(SqlError::unsupported("INSERT with CTE"));
    }
    match source.body.as_ref() {
        SetExpr::Values(values) => {
            let rows = values
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|e| {
                            let e = translate_expr(e)?;
                            reject_values_fn(&e)?;
                            Ok(e)
                        })
                        .collect::<SqlResult<Vec<_>>>()
                })
                .collect::<SqlResult<Vec<Vec<_>>>>()?;
            for row in &rows {
                if row.is_empty() || (!columns.is_empty() && row.len() != columns.len()) {
                    return Err(SqlError::new(
                        ErrorCode::WrongValueCount,
                        "INSERT row arity does not match column list",
                    ));
                }
            }
            Ok((columns, InsertSource::Values(rows)))
        }
        SetExpr::Select(_) => Ok((
            columns,
            InsertSource::Select(Box::new(translate_compound(source)?)),
        )),
        other => Err(SqlError::unsupported(format!(
            "INSERT source other than VALUES/SELECT: {other}"
        ))),
    }
}

/// Rewrite `VALUES(col)` function calls in one already-translated expr.
/// `allow` is true only for ODKU assignments; there the call becomes
/// the incoming-row marker, everywhere else it is a parse error.
fn rewrite_values(e: &Expr, allow: bool) -> SqlResult<Expr> {
    let bad = || SqlError::parse("VALUES() is only allowed in ON DUPLICATE KEY UPDATE assignments");
    Ok(match e {
        Expr::Func { name, args } if name.eq_ignore_ascii_case("values") => {
            if !allow {
                return Err(bad());
            }
            match args.as_slice() {
                [Expr::Col { table: None, name }] => Expr::InsertValues(name.clone()),
                _ => return Err(SqlError::parse("VALUES() takes exactly one column name")),
            }
        }
        Expr::Lit(v) => Expr::Lit(v.clone()),
        Expr::Col { table, name } => Expr::Col {
            table: table.clone(),
            name: name.clone(),
        },
        Expr::Placeholder | Expr::IndexedPlaceholder(_) | Expr::InsertValues(_) => e.clone(),
        Expr::InHashSet { expr, set, negated } => Expr::InHashSet {
            expr: Box::new(rewrite_values(expr, allow)?),
            set: std::sync::Arc::clone(set),
            negated: *negated,
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(rewrite_values(left, allow)?),
            op: *op,
            right: Box::new(rewrite_values(right, allow)?),
        },
        Expr::Not(x) => Expr::Not(Box::new(rewrite_values(x, allow)?)),
        Expr::Neg(x) => Expr::Neg(Box::new(rewrite_values(x, allow)?)),
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rewrite_values(expr, allow)?),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rewrite_values(expr, allow)?),
            list: list
                .iter()
                .map(|x| rewrite_values(x, allow))
                .collect::<SqlResult<Vec<_>>>()?,
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rewrite_values(expr, allow)?),
            low: Box::new(rewrite_values(low, allow)?),
            high: Box::new(rewrite_values(high, allow)?),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: Box::new(rewrite_values(expr, allow)?),
            pattern: Box::new(rewrite_values(pattern, allow)?),
            negated: *negated,
        },
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => Expr::Case {
            operand: match operand.as_ref() {
                Some(x) => Some(Box::new(rewrite_values(x, allow)?)),
                None => None,
            },
            branches: branches
                .iter()
                .map(|(c, t)| Ok((rewrite_values(c, allow)?, rewrite_values(t, allow)?)))
                .collect::<SqlResult<Vec<_>>>()?,
            else_expr: match else_expr.as_ref() {
                Some(x) => Some(Box::new(rewrite_values(x, allow)?)),
                None => None,
            },
        },
        Expr::Cast { expr, to } => Expr::Cast {
            expr: Box::new(rewrite_values(expr, allow)?),
            to: *to,
        },
        Expr::Regexp {
            expr,
            pattern,
            negated,
        } => Expr::Regexp {
            expr: Box::new(rewrite_values(expr, allow)?),
            pattern: Box::new(rewrite_values(pattern, allow)?),
            negated: *negated,
        },
        Expr::InSubquery {
            expr,
            query,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(rewrite_values(expr, allow)?),
            query: query.clone(),
            negated: *negated,
        },
        Expr::Subquery(q) => Expr::Subquery(q.clone()),
        Expr::Exists { query, negated } => Expr::Exists {
            query: query.clone(),
            negated: *negated,
        },
        // Bind-time node; never present at translation time.
        Expr::Correlated { .. } => e.clone(),
        Expr::Agg {
            func,
            arg,
            distinct,
            sep,
        } => Expr::Agg {
            func: *func,
            arg: match arg.as_ref() {
                Some(x) => Some(Box::new(rewrite_values(x, allow)?)),
                None => None,
            },
            distinct: *distinct,
            sep: sep.clone(),
        },
        Expr::Func { name, args } => Expr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|x| rewrite_values(x, allow))
                .collect::<SqlResult<Vec<_>>>()?,
        },
    })
}

/// `VALUES()` outside ODKU assignments (the INSERT row sources): the
/// rewriter with `allow = false` rejects it and otherwise returns the
/// expr unchanged.
fn reject_values_fn(e: &Expr) -> SqlResult<()> {
    rewrite_values(e, false).map(|_| ())
}

// ------------------------------------------------- UPDATE / DELETE
/// Translate one sqlparser `Update` into the IR `Statement::Update`
/// (shared with the INSERT family here: single-table target rules,
/// ORDER BY keys, and the `LIMIT <literal | ?>` operand).
pub(crate) fn translate_update(u: sqlparser::ast::Update) -> SqlResult<Statement> {
    if u.from.is_some() {
        return Err(SqlError::unsupported("UPDATE with FROM"));
    }
    let or_ignore = match u.or {
        None
        | Some(sqlparser::ast::SqliteOnConflict::Abort)
        | Some(sqlparser::ast::SqliteOnConflict::Rollback)
        | Some(sqlparser::ast::SqliteOnConflict::Fail) => false,
        Some(sqlparser::ast::SqliteOnConflict::Ignore) => true,
        Some(other) => return Err(SqlError::unsupported(format!("UPDATE OR {other}"))),
    };
    let (name, alias) = single_table(&u.table)?;
    let mut returning = super::translate_sqlite::translate_returning(u.returning.as_deref())?;
    let mut assignments = u
        .assignments
        .iter()
        .map(|a| {
            let sqlparser::ast::AssignmentTarget::ColumnName(n) = &a.target else {
                return Err(SqlError::unsupported("tuple assignment targets"));
            };
            let col = object_name(n)?;
            Ok((col, translate_expr(&a.value)?))
        })
        .collect::<SqlResult<Vec<(String, Expr)>>>()?;
    let mut filter = u.selection.as_ref().map(translate_expr).transpose()?;
    let mut order_by = translate_order(&u.order_by)?;
    if let Some(ref al) = alias {
        for (_, e) in &mut assignments {
            rewrite_dml_alias_expr(e, al, &name);
        }
        if let Some(ref mut f) = filter {
            rewrite_dml_alias_expr(f, al, &name);
        }
        for k in &mut order_by {
            rewrite_dml_alias_expr(&mut k.expr, al, &name);
        }
        for it in &mut returning {
            if let crate::sql::parse::ast::SelectItem::Expr { expr, .. } = it {
                rewrite_dml_alias_expr(expr, al, &name);
            }
        }
    }
    Ok(Statement::Update {
        table: name,
        assignments,
        filter,
        order_by,
        limit: translate_limit_value(&u.limit)?,
        returning,
        or_ignore,
    })
}

pub(crate) fn translate_delete(d: sqlparser::ast::Delete) -> SqlResult<Statement> {
    if d.using.as_ref().is_some_and(|u| !u.is_empty()) {
        return Err(SqlError::unsupported("DELETE ... USING"));
    }
    if !d.tables.is_empty() {
        return Err(SqlError::unsupported("multi-table DELETE"));
    }
    let mut returning = super::translate_sqlite::translate_returning(d.returning.as_deref())?;
    let (name, alias) = match &d.from {
        FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => {
            if tables.len() != 1 {
                return Err(SqlError::unsupported("multi-table DELETE"));
            }
            single_table(&tables[0])?
        }
    };
    let mut filter = d.selection.as_ref().map(translate_expr).transpose()?;
    let mut order_by = translate_order(&d.order_by)?;
    if let Some(ref al) = alias {
        if let Some(ref mut f) = filter {
            rewrite_dml_alias_expr(f, al, &name);
        }
        for k in &mut order_by {
            rewrite_dml_alias_expr(&mut k.expr, al, &name);
        }
        for it in &mut returning {
            if let crate::sql::parse::ast::SelectItem::Expr { expr, .. } = it {
                rewrite_dml_alias_expr(expr, al, &name);
            }
        }
    }
    Ok(Statement::Delete {
        table: name,
        filter,
        order_by,
        limit: translate_limit_value(&d.limit)?,
        returning,
    })
}

/// UPDATE/DELETE target: exactly one plain table, optional alias.
fn single_table(t: &TableWithJoins) -> SqlResult<(String, Option<String>)> {
    if !t.joins.is_empty() {
        return Err(SqlError::unsupported("DML across a JOIN"));
    }
    single_factor(&t.relation)
}

fn single_factor(f: &TableFactor) -> SqlResult<(String, Option<String>)> {
    match f {
        TableFactor::Table { name, alias, .. } => Ok((
            object_name(name)?,
            alias.as_ref().map(|a| a.name.value.clone()),
        )),
        other => Err(SqlError::unsupported(format!("table reference {other}"))),
    }
}

fn rewrite_dml_alias_expr(e: &mut Expr, alias: &str, table: &str) {
    match e {
        Expr::Col { table: t, .. } => {
            if t.as_deref().is_some_and(|q| q.eq_ignore_ascii_case(alias)) {
                *t = Some(table.to_string());
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            rewrite_dml_alias_expr(left, alias, table);
            rewrite_dml_alias_expr(right, alias, table);
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull { expr: x, .. } | Expr::Cast { expr: x, .. } => {
            rewrite_dml_alias_expr(x, alias, table);
        }
        Expr::InList { expr, list, .. } => {
            rewrite_dml_alias_expr(expr, alias, table);
            for item in list {
                rewrite_dml_alias_expr(item, alias, table);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            rewrite_dml_alias_expr(expr, alias, table);
            rewrite_dml_alias_expr(low, alias, table);
            rewrite_dml_alias_expr(high, alias, table);
        }
        Expr::Like { expr, pattern, .. } | Expr::Regexp { expr, pattern, .. } => {
            rewrite_dml_alias_expr(expr, alias, table);
            rewrite_dml_alias_expr(pattern, alias, table);
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                rewrite_dml_alias_expr(o, alias, table);
            }
            for (c, t) in branches {
                rewrite_dml_alias_expr(c, alias, table);
                rewrite_dml_alias_expr(t, alias, table);
            }
            if let Some(el) = else_expr {
                rewrite_dml_alias_expr(el, alias, table);
            }
        }
        Expr::Func { args, .. } => {
            for a in args {
                rewrite_dml_alias_expr(a, alias, table);
            }
        }
        Expr::Agg { arg: Some(a), .. } => rewrite_dml_alias_expr(a, alias, table),
        Expr::Subquery(q) | Expr::Exists { query: q, .. } => {
            rewrite_dml_alias_compound(q, alias, table);
        }
        Expr::InSubquery { expr, query, .. } => {
            rewrite_dml_alias_expr(expr, alias, table);
            rewrite_dml_alias_compound(query, alias, table);
        }
        _ => {}
    }
}

fn table_ref_shadows(r: &crate::sql::parse::ast::TableRef, alias: &str) -> bool {
    match r {
        crate::sql::parse::ast::TableRef::Table { name, alias: a, .. }
        | crate::sql::parse::ast::TableRef::TableFunction { name, alias: a, .. } => a
            .as_deref()
            .unwrap_or(name.as_str())
            .eq_ignore_ascii_case(alias),
        crate::sql::parse::ast::TableRef::Derived { alias: a, .. } => a.eq_ignore_ascii_case(alias),
        crate::sql::parse::ast::TableRef::Join { left, right, .. } => {
            table_ref_shadows(left, alias) || table_ref_shadows(right, alias)
        }
        crate::sql::parse::ast::TableRef::NoTable => false,
    }
}

fn rewrite_dml_alias_table_ref(r: &mut crate::sql::parse::ast::TableRef, alias: &str, table: &str) {
    match r {
        crate::sql::parse::ast::TableRef::Join {
            left, right, on, ..
        } => {
            rewrite_dml_alias_table_ref(left, alias, table);
            rewrite_dml_alias_table_ref(right, alias, table);
            if let Some(e) = on {
                rewrite_dml_alias_expr(e, alias, table);
            }
        }
        crate::sql::parse::ast::TableRef::Derived { query, .. } => {
            rewrite_dml_alias_compound(query, alias, table);
        }
        _ => {}
    }
}

fn rewrite_dml_alias_compound(
    c: &mut crate::sql::parse::ast::CompoundQuery,
    alias: &str,
    table: &str,
) {
    rewrite_dml_alias_body(&mut c.body, alias, table);
}

fn rewrite_dml_alias_body(body: &mut crate::sql::parse::ast::QueryBody, alias: &str, table: &str) {
    match body {
        crate::sql::parse::ast::QueryBody::Select(q) => {
            if !table_ref_shadows(&q.from, alias) {
                rewrite_dml_alias_table_ref(&mut q.from, alias, table);
                if let Some(ref mut f) = q.filter {
                    rewrite_dml_alias_expr(f, alias, table);
                }
                for it in &mut q.items {
                    if let crate::sql::parse::ast::SelectItem::Expr { expr, .. } = it {
                        rewrite_dml_alias_expr(expr, alias, table);
                    }
                }
            }
        }
        crate::sql::parse::ast::QueryBody::SetOp { left, right, .. } => {
            rewrite_dml_alias_body(left, alias, table);
            rewrite_dml_alias_body(right, alias, table);
        }
        crate::sql::parse::ast::QueryBody::Nested(c) => {
            rewrite_dml_alias_compound(c, alias, table);
        }
    }
}
#[cfg(test)]
#[path = "translate_dml_tests.rs"]
mod tests;
