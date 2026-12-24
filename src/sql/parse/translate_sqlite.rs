//! SQLite/Turso/libSQL DML & DDL translation helpers (03-2).
//!
//! Pure free functions translating:
//! - `ON CONFLICT [(c1, c2, ...)] DO NOTHING | DO UPDATE SET ... [WHERE ...]`
//!   (including `excluded.<col>` -> `Expr::InsertValues(<col>)` and `tbl.<col>`);
//! - `INSERT OR IGNORE` / `INSERT OR REPLACE` / MySQL `INSERT IGNORE`;
//! - `INSERT / UPDATE / DELETE ... RETURNING <select_items>`;
//! - `ALTER TABLE <tbl> ADD [COLUMN] [IF NOT EXISTS] <col_def>`;
//! - Column `DEFAULT` literals and `(datetime('now'))` / `CURRENT_TIMESTAMP`.

use sqlparser::ast::{
    Assignment, ConflictTarget, Expr as SqlExpr, FunctionArg, FunctionArgExpr, FunctionArguments,
    Insert, OnConflictAction, OnInsert, SelectItem as SqlSelectItem, SqliteOnConflict,
    UnaryOperator, Value as SqlValue,
};

use crate::sql::exec::expr::coerce;
use crate::sql::parse::ast::{
    ConflictAction, Expr, OnConflictClause, OnConflictDo, SelectItem, Statement,
};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::parse::expr::translate_expr;
use crate::sql::parse::translate::object_name;
use crate::sql::storage::schema::{ColumnDefault, SqlType, Value};

/// Translate column `DEFAULT <expr>` (literal, signed number, `(datetime('now'))`,
/// or `CURRENT_TIMESTAMP` / `NOW()`).
pub(crate) fn translate_column_default(
    expr: &SqlExpr,
    sql_type: SqlType,
) -> SqlResult<ColumnDefault> {
    let mut cur = expr;
    while let SqlExpr::Nested(inner) = cur {
        cur = inner;
    }
    if is_datetime_now_expr(cur) {
        return Ok(ColumnDefault::DatetimeNow);
    }
    let lit = eval_const_default(cur)?;
    let coerced = coerce(lit, sql_type)?;
    Ok(ColumnDefault::Literal(coerced))
}

fn is_datetime_now_expr(e: &SqlExpr) -> bool {
    match e {
        SqlExpr::Identifier(id) => id.value.eq_ignore_ascii_case("current_timestamp"),
        SqlExpr::Function(f) => {
            let name = f.name.to_string().to_ascii_lowercase();
            if name == "current_timestamp" || name == "now" {
                return true;
            }
            if name == "datetime" {
                if let FunctionArguments::List(list) = &f.args {
                    if let [FunctionArg::Unnamed(FunctionArgExpr::Expr(SqlExpr::Value(v)))] =
                        list.args.as_slice()
                    {
                        if let SqlValue::SingleQuotedString(s) | SqlValue::DoubleQuotedString(s) =
                            &v.value
                        {
                            return s.eq_ignore_ascii_case("now");
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn eval_const_default(e: &SqlExpr) -> SqlResult<Value> {
    match e {
        SqlExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match eval_const_default(expr)? {
            Value::Int(i) => Ok(Value::Int(i.wrapping_neg())),
            Value::Double(d) => Ok(Value::Double(-d)),
            other => Err(SqlError::unsupported(format!("negative DEFAULT {other:?}"))),
        },
        SqlExpr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => eval_const_default(expr),
        _ => match translate_expr(e)? {
            Expr::Lit(v) => Ok(v),
            other => Err(SqlError::unsupported(format!(
                "DEFAULT expression {other:?} (literals and datetime('now') supported)"
            ))),
        },
    }
}

/// Translate `INSERT` conflict clauses including SQLite `OR IGNORE`, `OR REPLACE`,
/// MySQL `IGNORE`, `REPLACE INTO`, `ON DUPLICATE KEY UPDATE`, and `ON CONFLICT`.
pub(crate) fn translate_insert_conflict(
    i: &Insert,
    rewrite_odku: &dyn Fn(&Expr) -> SqlResult<Expr>,
) -> SqlResult<ConflictAction> {
    if let Some(or) = &i.or {
        if i.on.is_some() {
            return Err(SqlError::parse(
                "INSERT OR ... cannot combine with ON clause",
            ));
        }
        return match or {
            SqliteOnConflict::Ignore => Ok(ConflictAction::Ignore),
            SqliteOnConflict::Replace => Ok(ConflictAction::Replace),
            other => Err(SqlError::unsupported(format!("INSERT OR {other}"))),
        };
    }

    match &i.on {
        Some(OnInsert::DuplicateKeyUpdate(assigns)) => {
            if i.replace_into {
                return Err(SqlError::parse(
                    "REPLACE ... ON DUPLICATE KEY UPDATE is not valid",
                ));
            }
            let out = assigns
                .iter()
                .map(|a| {
                    let (col, e) = translate_assignment(a)?;
                    Ok((col, rewrite_odku(&e)?))
                })
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(ConflictAction::OnDuplicate(out))
        }
        Some(OnInsert::OnConflict(oc)) => {
            if i.replace_into {
                return Err(SqlError::parse("REPLACE ... ON CONFLICT is not valid"));
            }
            let target_columns = match &oc.conflict_target {
                None => Vec::new(),
                Some(ConflictTarget::Columns(cols)) => {
                    cols.iter().map(|id| id.value.clone()).collect::<Vec<_>>()
                }
                Some(other) => {
                    return Err(SqlError::unsupported(format!("ON CONFLICT target {other}")))
                }
            };
            let action = match &oc.action {
                OnConflictAction::DoNothing => OnConflictDo::DoNothing,
                OnConflictAction::DoUpdate(du) => {
                    let assignments = du
                        .assignments
                        .iter()
                        .map(|a| {
                            let (col, e) = translate_assignment(a)?;
                            Ok((col, rewrite_excluded(&e)))
                        })
                        .collect::<SqlResult<Vec<_>>>()?;
                    let filter = du
                        .selection
                        .as_ref()
                        .map(|s| translate_expr(s).map(|e| rewrite_excluded(&e)))
                        .transpose()?;
                    OnConflictDo::DoUpdate {
                        assignments,
                        filter,
                    }
                }
            };
            Ok(ConflictAction::OnConflict(OnConflictClause {
                target_columns,
                action,
            }))
        }
        None if i.replace_into => Ok(ConflictAction::Replace),
        None if i.ignore => Ok(ConflictAction::Ignore),
        None => Ok(ConflictAction::Error),
        Some(other) => Err(SqlError::unsupported(format!("ON INSERT clause {other:?}"))),
    }
}

fn translate_assignment(a: &Assignment) -> SqlResult<(String, Expr)> {
    let sqlparser::ast::AssignmentTarget::ColumnName(n) = &a.target else {
        return Err(SqlError::unsupported("tuple assignment targets"));
    };
    Ok((object_name(n)?, translate_expr(&a.value)?))
}

/// Rewrite `excluded.<col>` (case-insensitive table qualifier) into `Expr::InsertValues(<col>)`
/// so `COALESCE(excluded.line, call_edges.line)` evaluates cleanly against `(existing, incoming)`.
pub(crate) fn rewrite_excluded(e: &Expr) -> Expr {
    match e {
        Expr::Col {
            table: Some(t),
            name,
        } if t.eq_ignore_ascii_case("excluded") => Expr::InsertValues(name.clone()),
        Expr::Lit(_)
        | Expr::Placeholder
        | Expr::IndexedPlaceholder(_)
        | Expr::Col { .. }
        | Expr::InsertValues(_)
        | Expr::Correlated { .. } => e.clone(),
        Expr::InHashSet { expr, set, negated } => Expr::InHashSet {
            expr: Box::new(rewrite_excluded(expr)),
            set: std::sync::Arc::clone(set),
            negated: *negated,
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(rewrite_excluded(left)),
            op: *op,
            right: Box::new(rewrite_excluded(right)),
        },
        Expr::Not(x) => Expr::Not(Box::new(rewrite_excluded(x))),
        Expr::Neg(x) => Expr::Neg(Box::new(rewrite_excluded(x))),
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rewrite_excluded(expr)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rewrite_excluded(expr)),
            list: list.iter().map(rewrite_excluded).collect(),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rewrite_excluded(expr)),
            low: Box::new(rewrite_excluded(low)),
            high: Box::new(rewrite_excluded(high)),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: Box::new(rewrite_excluded(expr)),
            pattern: Box::new(rewrite_excluded(pattern)),
            negated: *negated,
        },
        Expr::Regexp {
            expr,
            pattern,
            negated,
        } => Expr::Regexp {
            expr: Box::new(rewrite_excluded(expr)),
            pattern: Box::new(rewrite_excluded(pattern)),
            negated: *negated,
        },
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => Expr::Case {
            operand: operand.as_ref().map(|x| Box::new(rewrite_excluded(x))),
            branches: branches
                .iter()
                .map(|(c, t)| (rewrite_excluded(c), rewrite_excluded(t)))
                .collect(),
            else_expr: else_expr.as_ref().map(|x| Box::new(rewrite_excluded(x))),
        },
        Expr::Cast { expr, to } => Expr::Cast {
            expr: Box::new(rewrite_excluded(expr)),
            to: *to,
        },
        Expr::Func { name, args } => Expr::Func {
            name: name.clone(),
            args: args.iter().map(rewrite_excluded).collect(),
        },
        Expr::Agg {
            func,
            arg,
            distinct,
            sep,
        } => Expr::Agg {
            func: *func,
            arg: arg.as_ref().map(|x| Box::new(rewrite_excluded(x))),
            distinct: *distinct,
            sep: sep.clone(),
        },
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => e.clone(),
    }
}

/// Translate `RETURNING <items>` on INSERT / UPDATE / DELETE.
pub(crate) fn translate_returning(items: Option<&[SqlSelectItem]>) -> SqlResult<Vec<SelectItem>> {
    let Some(items) = items else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SqlSelectItem::Wildcard(_) => out.push(SelectItem::Wildcard),
            SqlSelectItem::UnnamedExpr(e) => out.push(SelectItem::Expr {
                expr: translate_expr(e)?,
                alias: None,
            }),
            SqlSelectItem::ExprWithAlias { expr, alias } => out.push(SelectItem::Expr {
                expr: translate_expr(expr)?,
                alias: Some(alias.value.clone()),
            }),
            other => {
                return Err(SqlError::unsupported(format!(
                    "RETURNING projection {other}"
                )))
            }
        }
    }
    Ok(out)
}

/// Translate `ALTER TABLE <tbl> ADD [COLUMN] [IF NOT EXISTS] <col_def>`.
pub(crate) fn translate_add_column(
    table: String,
    col: &sqlparser::ast::ColumnDef,
    if_not_exists: bool,
) -> SqlResult<Statement> {
    let (spec, pk, unique) = crate::sql::parse::translate_type::translate_column(col)?;
    if pk || unique || spec.auto_increment {
        return Err(SqlError::unsupported(
            "ALTER TABLE ADD COLUMN with PRIMARY KEY / UNIQUE / AUTO_INCREMENT",
        ));
    }
    Ok(Statement::AddColumn {
        table,
        column: spec,
        if_not_exists,
    })
}

/// Parse SQL with `MySqlDialect` first, falling back to `SQLiteDialect` for SQLite-specific
/// forms (`INSERT OR IGNORE/REPLACE`, `DEFAULT (datetime('now'))`, `ON CONFLICT ...`).
pub(crate) fn parse_mysql_or_sqlite(text: &str) -> SqlResult<Vec<sqlparser::ast::Statement>> {
    use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
    use sqlparser::parser::Parser;
    // sqlparser 0.62 evaluates `parse_keyword(AUTOINCREMENT) && dialect_of!(SQLite)`
    // in the wrong order under MySqlDialect, silently consuming `AUTOINCREMENT`.
    // Route statements carrying SQLite's `AUTOINCREMENT` to SQLiteDialect first.
    if contains_word_ci(text, "AUTOINCREMENT") {
        if let Ok(stmts) = Parser::parse_sql(&SQLiteDialect {}, text) {
            return Ok(stmts);
        }
    }
    // SQLite `ESCAPE '\'` uses a single literal backslash inside quotes; MySqlDialect
    // requires `'\\'` for a 1-char backslash literal.
    let mysql_text = text.replace("ESCAPE '\\'", "ESCAPE '\\\\'");
    let mysql_text = mysql_text.replace("escape '\\'", "escape '\\\\'");
    match Parser::parse_sql(&MySqlDialect {}, &mysql_text) {
        Ok(stmts) => Ok(stmts),
        Err(mysql_err) => match Parser::parse_sql(&SQLiteDialect {}, text) {
            Ok(stmts) => Ok(stmts),
            Err(_) => {
                let up = text.to_ascii_uppercase();
                if up.trim_start().starts_with("ALTER ") && up.contains("IF NOT EXISTS") {
                    if let Ok(stmts) = Parser::parse_sql(&PostgreSqlDialect {}, text) {
                        return Ok(stmts);
                    }
                }
                Err(SqlError::parse(mysql_err.to_string()))
            }
        },
    }
}

fn contains_word_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if h.len() < n.len() {
        return false;
    }
    for i in 0..=(h.len() - n.len()) {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            let left_ok = i == 0 || !(h[i - 1].is_ascii_alphanumeric() || h[i - 1] == b'_');
            let right_ok = i + n.len() == h.len()
                || !(h[i + n.len()].is_ascii_alphanumeric() || h[i + n.len()] == b'_');
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}
