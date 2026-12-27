//! sqlparser (MySQL dialect) AST -> internal IR.
//!
//! Parse with [`parse_statement`]; anything the v1 engine cannot run is
//! rejected here with an explicit `not supported` / parse error so the
//! executor only ever sees runnable shapes.

use sqlparser::ast::{
    CreateTableOptions, Expr as SqlExpr, ObjectName, ObjectNamePart, SqlOption,
    Statement as SqlStatement, TableConstraint,
};

use crate::sql::parse::ast::*;
use crate::sql::parse::error::{SqlError, SqlResult};
pub(crate) use crate::sql::parse::expr::translate_expr;
pub(crate) use crate::sql::parse::translate_type;

use crate::sql::parse::starrocks::StarRocksModel;
use crate::sql::storage::schema::{Engine, KeyModel};

/// Parse one SQL string (MySQL dialect with SQLite fallback).
pub fn parse_statement(sql: &str) -> SqlResult<Statement> {
    if let Some(fast_ins) = super::insert_fast::try_fast_parse_insert(sql) {
        return Ok(fast_ins);
    }
    if let Some(ctrl) = super::translate_pragma::try_parse_sqlite_control(sql)? {
        return Ok(ctrl);
    }
    if let Some(trig) = super::translate_trigger::try_parse_trigger(sql)? {
        return Ok(trig);
    }
    let (text, model) = crate::sql::parse::starrocks::preparse(sql)?;
    // CREATE VECTOR INDEX rewrites into a marker-function CREATE INDEX
    // the grammar accepts; translate_ddl lifts it back out.
    let text = crate::sql::parse::vector_ddl::rewrite(&text)?;
    // Legal MySQL `TRIM([BOTH|LEADING|TRAILING] FROM x)` gets its
    // implicit ' ' remstr made explicit: sqlparser's TRIM grammar
    // cannot take the keyword straight before FROM.
    let text = crate::sql::parse::trim_default::expand(&text);
    let text = crate::sql::parse::index_hint::rewrite(&text);
    let text = super::translate_pragma::rewrite_sqlite_is(&text);
    let stmts = super::translate_sqlite::parse_mysql_or_sqlite(&text)?;
    let mut iter = stmts.into_iter();
    match (iter.next(), iter.next()) {
        (None, _) => Err(SqlError::parse("empty statement")),
        (Some(first_stmt), None) => {
            let mut out = translate(first_stmt, model.as_ref())?;
            let verbatim = sql.trim().trim_end_matches(';').trim().to_string();
            match &mut out {
                Statement::CreateTable { raw_sql, .. } | Statement::CreateIndex { raw_sql, .. } => {
                    *raw_sql = Some(verbatim)
                }
                _ => {}
            }
            Ok(out)
        }
        _ => Err(SqlError::unsupported("multi-statement queries")),
    }
}

pub use super::placeholder::{bind_placeholders, placeholder_count};

pub(crate) fn object_name(name: &ObjectName) -> SqlResult<String> {
    let parts: Vec<String> = name
        .0
        .iter()
        .map(|p| match p {
            ObjectNamePart::Identifier(id) => Ok(id.value.clone()),
            ObjectNamePart::Function(f) => Err(SqlError::unsupported(format!("name part {f}"))),
        })
        .collect::<SqlResult<Vec<_>>>()?;
    let mut iter = parts.into_iter();
    match (iter.next(), iter.next()) {
        (Some(single), None) => Ok(single),
        _ => Err(SqlError::unsupported(format!(
            "qualified name '{name}' (single-part names only)"
        ))),
    }
}

fn translate(stmt: SqlStatement, sr: Option<&StarRocksModel>) -> SqlResult<Statement> {
    match stmt {
        SqlStatement::Query(q) => {
            // Plain lock-bearing SELECT keeps the fast path; CTE /
            // UNION / parenthesized shapes go through the compound
            // query expression.
            if q.with.is_none() && matches!(q.body.as_ref(), sqlparser::ast::SetExpr::Select(_)) {
                Ok(Statement::Select(
                    crate::sql::parse::query::translate_query(&q)?,
                ))
            } else {
                Ok(Statement::SelectCompound(Box::new(
                    crate::sql::parse::query::translate_compound(&q)?,
                )))
            }
        }
        SqlStatement::Insert(i) => translate_insert(i),
        SqlStatement::Update(u) => super::translate_dml::translate_update(u),
        SqlStatement::Delete(d) => super::translate_dml::translate_delete(d),
        SqlStatement::CreateTable(c) => translate_create_table(c, sr),
        SqlStatement::CreateDatabase {
            db_name,
            if_not_exists,
            ..
        } => Ok(Statement::CreateDatabase {
            name: object_name(&db_name)?,
            if_not_exists,
        }),
        SqlStatement::Drop {
            object_type,
            if_exists,
            names,
            table,
            ..
        } => super::translate_ddl::translate_drop(object_type, if_exists, &names, table.as_ref()),
        SqlStatement::CreateIndex(c) => super::translate_ddl::translate_create_index(c),
        SqlStatement::Explain {
            statement,
            query_plan,
            ..
        } => {
            let inner = Box::new(translate(*statement, sr)?);
            if query_plan {
                Ok(Statement::ExplainQueryPlan(inner))
            } else {
                Ok(Statement::Explain(inner))
            }
        }
        // DESCRIBE/DESC <table> is MySQL's SHOW COLUMNS spelling.
        SqlStatement::ExplainTable { table_name, .. } => {
            Ok(Statement::ShowColumns(object_name(&table_name)?))
        }
        SqlStatement::StartTransaction { .. } => Ok(Statement::Begin),
        SqlStatement::Commit { .. } => Ok(Statement::Commit),
        SqlStatement::Rollback { chain, savepoint } => {
            if chain {
                return Err(SqlError::unsupported("ROLLBACK AND CHAIN"));
            }
            match savepoint {
                None => Ok(Statement::Rollback),
                Some(name) => Ok(Statement::RollbackTo {
                    name: name.value.clone(),
                }),
            }
        }
        SqlStatement::Savepoint { name } => Ok(Statement::Savepoint(name.value.clone())),
        SqlStatement::ReleaseSavepoint { name } => Ok(Statement::ReleaseSavepoint {
            name: name.value.clone(),
        }),
        SqlStatement::Use(u) => match u {
            sqlparser::ast::Use::Database(db) | sqlparser::ast::Use::Object(db) => {
                Ok(Statement::Use(object_name(&db)?))
            }
            _ => Err(SqlError::unsupported("USE <object> other than database")),
        },
        SqlStatement::ShowTables { .. } => Ok(Statement::ShowTables),
        SqlStatement::ShowColumns {
            full, show_options, ..
        } => {
            let name = show_options
                .show_in
                .as_ref()
                .and_then(|in_| in_.parent_name.clone())
                .ok_or_else(|| SqlError::parse("SHOW COLUMNS FROM <table> required"))?;
            let tbl = object_name(&name)?;
            Ok(if full {
                Statement::ShowFullColumns(tbl)
            } else {
                Statement::ShowColumns(tbl)
            })
        }
        // No dedicated SHOW INDEX parse: a ShowVariable [index, from, <table>].
        SqlStatement::ShowVariable { variable } if variable.len() == 3 => {
            let is_show_index = variable[0].value.eq_ignore_ascii_case("index")
                && variable[1].value.eq_ignore_ascii_case("from");
            if is_show_index {
                Ok(Statement::ShowIndexes(variable[2].value.clone()))
            } else {
                Err(SqlError::unsupported("SHOW variables"))
            }
        }
        SqlStatement::ShowDatabases { .. } => Ok(Statement::ShowDatabases),
        SqlStatement::ShowCreate { obj_type, obj_name } => {
            super::translate_ddl::translate_show_create(obj_type, &obj_name)
        }
        SqlStatement::ShowVariables { filter, .. } => {
            super::translate_ddl::translate_show_filter(filter, true)
        }
        SqlStatement::ShowStatus { filter, .. } => {
            super::translate_ddl::translate_show_filter(filter, false)
        }
        SqlStatement::Truncate(t) => super::translate_ddl::translate_truncate(t),
        SqlStatement::RenameTable(r) => super::translate_ddl::translate_rename(&r),
        SqlStatement::AlterTable(a) => super::translate_ddl::translate_alter_table(a),
        SqlStatement::Set(set) => translate_set(set),
        other => Err(SqlError::unsupported(format!("{other}"))),
    }
}

/// Session-state SET statements are rejected loudly (silently
/// ignoring them would mislead clients about autocommit/isolation
/// semantics); cosmetic assignments (`sql_mode`, `wait_timeout`, ...)
/// are accepted and ignored.
fn translate_set(set: sqlparser::ast::Set) -> SqlResult<Statement> {
    use sqlparser::ast::Set as SqlSet;
    match set {
        SqlSet::SetTransaction { modes, .. } => translate_set_transaction(&modes),
        // `SET NAMES x [COLLATE y]` / `SET NAMES DEFAULT`: pure charset
        // declaration. Real clients (mycli/pymysql/JDBC) send it on every
        // connect; the engine is utf-8 end-to-end, so honor it as a no-op
        // instead of breaking the handshake.
        SqlSet::SetNames { .. } | SqlSet::SetNamesDefault {} => Ok(Statement::SetIgnored),
        SqlSet::SetTimeZone { .. }
        | SqlSet::SetRole { .. }
        | SqlSet::SetSessionAuthorization(_)
        | SqlSet::SetSessionParam(_)
        | SqlSet::ParenthesizedAssignments { .. } => Err(SqlError::unsupported(format!(
            "{set} (session/transaction settings)"
        ))),
        SqlSet::SingleAssignment {
            ref variable,
            ref values,
            ..
        } => super::session::reject_session_var(variable, values, &set),
        SqlSet::MultipleAssignments {
            ref assignments, ..
        } => {
            for a in assignments {
                super::session::reject_session_var(&a.name, std::slice::from_ref(&a.value), &set)?;
            }
            Ok(Statement::SetIgnored)
        }
    }
}

fn translate_set_transaction(modes: &[sqlparser::ast::TransactionMode]) -> SqlResult<Statement> {
    use sqlparser::ast::{TransactionAccessMode, TransactionIsolationLevel, TransactionMode};
    let mut level: Option<String> = None;
    for m in modes {
        match m {
            TransactionMode::IsolationLevel(l) => {
                let name = match l {
                    TransactionIsolationLevel::ReadUncommitted => "READ UNCOMMITTED",
                    TransactionIsolationLevel::ReadCommitted => "READ COMMITTED",
                    TransactionIsolationLevel::RepeatableRead => "REPEATABLE READ",
                    TransactionIsolationLevel::Serializable => "SERIALIZABLE",
                    TransactionIsolationLevel::Snapshot => "SNAPSHOT",
                };
                level = Some(name.to_string());
            }
            TransactionMode::AccessMode(TransactionAccessMode::ReadOnly) => {
                return Err(SqlError::unsupported("READ ONLY transactions"))
            }
            // READ WRITE is the engine's only mode; accepting the
            // explicit keyword is a no-op.
            TransactionMode::AccessMode(TransactionAccessMode::ReadWrite) => {}
        }
    }
    match level {
        // A no-isolation `SET TRANSACTION READ WRITE` is harmless.
        None => Ok(Statement::SetIgnored),
        Some(level) => Ok(Statement::SetIsolation { level }),
    }
}

fn translate_create_table(
    c: sqlparser::ast::CreateTable,
    sr: Option<&StarRocksModel>,
) -> SqlResult<Statement> {
    if c.query.is_some() {
        return Err(SqlError::unsupported("CREATE TABLE ... AS SELECT"));
    }
    let name = object_name(&c.name)?;
    let mut columns = Vec::new();
    let mut inline_pk: Option<String> = None;
    let mut indexes = Vec::new();
    let mut checks = Vec::new();
    let mut foreign_keys = Vec::new();
    for col in &c.columns {
        let (spec, pk, unique) = translate_type::translate_column(col)?;
        checks.extend(spec.checks.clone());
        foreign_keys.extend(spec.foreign_keys.clone());
        if pk {
            if inline_pk.is_some() {
                return Err(SqlError::unsupported("multiple inline PRIMARY KEY columns"));
            }
            inline_pk = Some(spec.name.clone());
        } else if unique {
            indexes.push(InlineIndex {
                name: spec.name.clone(),
                column: spec.name.clone(),
                columns: vec![crate::sql::storage::schema::IndexColDef {
                    name: spec.name.clone(),
                    asc: true,
                    expr_sql: None,
                }],
                unique: true,
            });
        }
        columns.push(spec);
    }
    // Pk columns in declaration order: inline `col ... PRIMARY KEY`
    // contributes one; a `PRIMARY KEY (a, b, ...)` table constraint
    // contributes its whole list (multi-column pks, composite support).
    // Mixing the two forms, or two constraints, still rejects. `KEY` /
    // `UNIQUE KEY` constraints are inline secondary indexes (M4).
    let mut pk: Vec<String> = inline_pk.into_iter().collect();
    for constraint in &c.constraints {
        match constraint {
            TableConstraint::PrimaryKey(cons) => {
                if !pk.is_empty() {
                    return Err(SqlError::unsupported("multiple PRIMARY KEY definitions"));
                }
                for col in &cons.columns {
                    pk.push(match &col.column.expr {
                        SqlExpr::Identifier(id) => id.value.clone(),
                        other => return Err(SqlError::unsupported(format!("PRIMARY KEY {other}"))),
                    });
                }
            }
            TableConstraint::Index(cons) => {
                let cols = super::translate_ddl::index_columns_of(&cons.columns)?;
                let column = cols[0].name.clone();
                indexes.push(InlineIndex {
                    name: cons
                        .name
                        .as_ref()
                        .map(|n| n.value.clone())
                        .unwrap_or_else(|| format!("idx_{column}")),
                    column,
                    columns: cols,
                    unique: false,
                });
            }
            TableConstraint::Unique(cons) => {
                let cols = super::translate_ddl::index_columns_of(&cons.columns)?;
                let column = cols[0].name.clone();
                let name = cons
                    .index_name
                    .as_ref()
                    .map(|n| n.value.clone())
                    .or_else(|| cons.name.as_ref().map(|n| n.value.clone()))
                    .unwrap_or_else(|| format!("idx_{column}"));
                indexes.push(InlineIndex {
                    name,
                    column,
                    columns: cols,
                    unique: true,
                });
            }
            TableConstraint::Check(chk) => {
                checks.push(crate::sql::storage::schema::CheckDef {
                    name: chk.name.as_ref().map(|n| n.value.clone()),
                    expr_sql: chk.expr.to_string(),
                });
            }
            TableConstraint::ForeignKey(fk) => {
                foreign_keys.push(super::translate_trigger::translate_fk_constraint(fk, None)?);
            }
            _ => return Err(SqlError::unsupported("other table constraints")),
        }
    }
    if pk.is_empty() {
        // DUPLICATE model: StarRocks has no pk; the first dup-key column
        // becomes the schema pk (metadata only -- the columnar engine
        // never dedups on it, see ddl::build_schema).
        if let Some(m) = sr.filter(|m| m.kind == KeyModel::Duplicate) {
            let Some(first_key) = m.keys.first() else {
                return Err(SqlError::unsupported("DUPLICATE KEY requires at least one key column"));
            };
            pk.push(first_key.clone());
        } else if columns.iter().any(|c| c.auto_increment) {
            return Err(SqlError::unsupported(
                "tables with AUTO_INCREMENT need a PRIMARY KEY",
            ));
        } else {
            // SQLite/Turso implicit rowid for keyless tables: hidden auto-increment PK.
            let rowid_name = "_rdb_rowid".to_string();
            columns.push(crate::sql::parse::ast::ColumnSpec {
                name: rowid_name.clone(),
                sql_type: crate::sql::storage::schema::SqlType::Int,
                nullable: false,
                auto_increment: true,
                default: None,
                checks: Vec::new(),
                foreign_keys: Vec::new(),
            });
            pk.push(rowid_name);
        }
    }
    // Every pk column must exist exactly once, and a composite pk may
    // not name the same column twice.
    let mut seen: Vec<&str> = Vec::new();
    for p in &pk {
        let hits = columns
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case(p))
            .count();
        if hits != 1 {
            return Err(SqlError::parse(format!(
                "PRIMARY KEY column '{p}' not defined"
            )));
        }
        if seen.iter().any(|s| s.eq_ignore_ascii_case(p)) {
            return Err(SqlError::parse(format!(
                "duplicate column '{p}' in primary key"
            )));
        }
        seen.push(p);
    }
    Ok(Statement::CreateTable {
        name,
        if_not_exists: c.if_not_exists,
        columns,
        pk,
        engine: table_engine(&c.table_options),
        starrocks: sr.cloned(),
        indexes,
        checks,
        foreign_keys,
        raw_sql: None,
    })
}

/// MySQL `ENGINE=...` table option -> storage engine. sqlparser hands
/// the plain option list over as [`SqlOption::NamedParenthesizedList`]
/// entries; anything but `ENGINE=columnar` (absent, other keys, other
/// values) falls back to [`Engine::Row`] -- accepted and ignored,
/// MySQL-style.
fn table_engine(opts: &CreateTableOptions) -> Engine {
    let options = match opts {
        CreateTableOptions::Plain(o)
        | CreateTableOptions::With(o)
        | CreateTableOptions::Options(o) => o,
        _ => return Engine::Row,
    };
    for opt in options {
        let SqlOption::NamedParenthesizedList(npl) = opt else {
            continue;
        };
        if npl.key.value.eq_ignore_ascii_case("engine") {
            return match &npl.name {
                Some(id) if id.value.eq_ignore_ascii_case("columnar") => Engine::Columnar,
                _ => Engine::Row,
            };
        }
    }
    Engine::Row
}

fn translate_insert(i: sqlparser::ast::Insert) -> SqlResult<Statement> {
    super::translate_dml::translate_insert(i)
}

/// ORDER BY keys shared by UPDATE/DELETE.
pub(crate) fn translate_order(keys: &[sqlparser::ast::OrderByExpr]) -> SqlResult<Vec<OrderKey>> {
    keys.iter()
        .map(|k| {
            Ok(OrderKey {
                expr: translate_expr(&k.expr)?,
                asc: k.options.asc.unwrap_or(true),
            })
        })
        .collect()
}

#[cfg(test)]
mod wp5_placeholder_tests {
    use super::*;
    use crate::sql::storage::schema::Value;

    #[test]
    fn placeholder_count_and_bind_cover_in_subquery_and_join_on_before_where() {
        let mut s1 = parse_statement("SELECT 1 WHERE ? IN (SELECT id FROM t WHERE v = ?)").unwrap();
        assert_eq!(placeholder_count(&s1), 2);
        bind_placeholders(&mut s1, &[Value::Int(10), Value::Int(20)]).unwrap();

        let mut s2 =
            parse_statement("SELECT a.id FROM a JOIN b ON a.id = b.id AND b.v = ? WHERE a.v = ?")
                .unwrap();
        assert_eq!(placeholder_count(&s2), 2);
        bind_placeholders(&mut s2, &[Value::Int(1), Value::Int(2)]).unwrap();
        let Statement::Select(q) = s2 else {
            panic!("expected select")
        };
        let TableRef::Join { on: Some(on), .. } = q.from else {
            panic!("expected join on");
        };
        assert!(
            format!("{on:?}").contains("Int(1)"),
            "ON must bind first: {on:?}"
        );
        assert!(
            format!("{:?}", q.filter).contains("Int(2)"),
            "WHERE must bind second: {:?}",
            q.filter
        );
    }
}
