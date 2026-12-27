//! Expression translation: sqlparser Expr -> IR Expr.

use sqlparser::ast::{BinaryOperator, CastKind, Expr as SqlExpr, UnaryOperator};

#[path = "expr_ops.rs"]
mod expr_ops;
pub(crate) use self::expr_ops::{translate_binop, translate_cast_spec, translate_function, translate_is_distinct, translate_value};

use crate::sql::parse::ast::{BinOp, CastSpec, Expr};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::schema::Value;

/// Maximum expression AST nesting depth accepted during translation.
const MAX_TRANSLATE_EXPR_DEPTH: usize = 256;

thread_local! {
    static TRANSLATE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct TranslateDepthGuard;
impl Drop for TranslateDepthGuard {
    fn drop(&mut self) {
        TRANSLATE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

pub(crate) fn translate_expr(e: &SqlExpr) -> SqlResult<Expr> {
    use SqlExpr as S;
    let depth = TRANSLATE_DEPTH.with(|d| {
        let next = d.get() + 1;
        d.set(next);
        next
    });
    let _depth_guard = TranslateDepthGuard;
    if depth > MAX_TRANSLATE_EXPR_DEPTH {
        return Err(SqlError::parse(format!(
            "expression nesting depth exceeds limit ({MAX_TRANSLATE_EXPR_DEPTH})"
        )));
    }
    Ok(match e {
        S::Identifier(id) => Expr::Col {
            table: None,
            name: id.value.clone(),
        },
        S::CompoundIdentifier(parts) => {
            if parts.len() != 2 {
                return Err(SqlError::unsupported(format!("reference {e}")));
            }
            Expr::Col {
                table: Some(parts[0].value.clone()),
                name: parts[1].value.clone(),
            }
        }
        S::Value(v) => match &v.value {
            // Bare `?` and SQLite positional `?1`, `?2`, ... are prepared-statement parameters.
            sqlparser::ast::Value::Placeholder(p) if p == "?" => Expr::Placeholder,
            sqlparser::ast::Value::Placeholder(p)
                if p.starts_with('?')
                    && p.len() > 1
                    && p[1..].bytes().all(|b| b.is_ascii_digit()) =>
            {
                let idx: usize = p[1..]
                    .parse()
                    .map_err(|_| SqlError::parse(format!("bad placeholder {p}")))?;
                if idx == 0 {
                    return Err(SqlError::parse("placeholder index must be >= 1"));
                }
                Expr::IndexedPlaceholder(idx)
            }
            _ => Expr::Lit(translate_value(v)?),
        },
        // DATE '...' / DATETIME '...' / TIMESTAMP '...' literals ride as
        // plain strings; the engine coerces on use (coerce/cmp parse).
        S::TypedString(ts) => match &ts.data_type {
            sqlparser::ast::DataType::Date
            | sqlparser::ast::DataType::Datetime(_)
            | sqlparser::ast::DataType::Timestamp(_, _) => {
                Expr::Lit(Value::Str(ts.value.clone().into_string().ok_or_else(
                    || SqlError::parse("typed literal must be a string"),
                )?))
            }
            other => {
                return Err(SqlError::unsupported(format!(
                    "typed string literal {other} (v1: DATE/DATETIME/TIMESTAMP)"
                )))
            }
        },
        S::Nested(inner) => translate_expr(inner)?,
        S::Subquery(inner) => Expr::Subquery(Box::new(
            crate::sql::parse::query::translate_compound(inner)?,
        )),
        S::Exists { subquery, negated } => Expr::Exists {
            query: Box::new(crate::sql::parse::query::translate_compound(subquery)?),
            negated: *negated,
        },
        S::BinaryOp {
            left,
            op: sqlparser::ast::BinaryOperator::StringConcat,
            right,
        } => Expr::Func {
            name: "concat".to_string(),
            args: vec![translate_expr(left)?, translate_expr(right)?],
        },
        S::BinaryOp { left, op, right } => {
            // `d +/- INTERVAL n unit` (either side) desugars to the
            // date_add/date_sub function call before the operator
            // table ever sees a temporal operand.
            if matches!(op, BinaryOperator::Plus | BinaryOperator::Minus)
                && (matches!(**left, S::Interval(_)) || matches!(**right, S::Interval(_)))
            {
                return crate::sql::parse::func_forms::translate_interval_binop(
                    matches!(op, BinaryOperator::Plus),
                    left,
                    right,
                );
            }
            if matches!(op, BinaryOperator::Arrow | BinaryOperator::LongArrow) {
                let name = if matches!(op, BinaryOperator::LongArrow) {
                    "json_arrow_text"
                } else {
                    "json_arrow"
                };
                return Ok(Expr::Func {
                    name: name.to_string(),
                    args: vec![translate_expr(left)?, translate_expr(right)?],
                });
            }
            Expr::BinaryOp {
                left: Box::new(translate_expr(left)?),
                op: translate_binop(op)?,
                right: Box::new(translate_expr(right)?),
            }
        }
        S::UnaryOp { op, expr } => match op {
            UnaryOperator::Not => Expr::Not(Box::new(translate_expr(expr)?)),
            UnaryOperator::Minus => Expr::Neg(Box::new(translate_expr(expr)?)),
            other => return Err(SqlError::unsupported(format!("unary {other}"))),
        },
        S::IsNull(inner) => Expr::IsNull {
            expr: Box::new(translate_expr(inner)?),
            negated: false,
        },
        S::IsNotNull(inner) => Expr::IsNull {
            expr: Box::new(translate_expr(inner)?),
            negated: true,
        },
        S::IsNotDistinctFrom(l, r) => translate_is_distinct(l, r, false)?,
        S::IsDistinctFrom(l, r) => translate_is_distinct(l, r, true)?,
        S::IsTrue(inner) => Expr::BinaryOp {
            left: Box::new(translate_expr(inner)?),
            op: BinOp::NullSafeEq,
            right: Box::new(Expr::Lit(Value::Bool(true))),
        },
        S::IsNotTrue(inner) => Expr::Not(Box::new(Expr::BinaryOp {
            left: Box::new(translate_expr(inner)?),
            op: BinOp::NullSafeEq,
            right: Box::new(Expr::Lit(Value::Bool(true))),
        })),
        S::IsFalse(inner) => Expr::BinaryOp {
            left: Box::new(translate_expr(inner)?),
            op: BinOp::NullSafeEq,
            right: Box::new(Expr::Lit(Value::Bool(false))),
        },
        S::IsNotFalse(inner) => Expr::Not(Box::new(Expr::BinaryOp {
            left: Box::new(translate_expr(inner)?),
            op: BinOp::NullSafeEq,
            right: Box::new(Expr::Lit(Value::Bool(false))),
        })),
        S::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(translate_expr(expr)?),
            list: list
                .iter()
                .map(translate_expr)
                .collect::<SqlResult<Vec<_>>>()?,
            negated: *negated,
        },
        S::InSubquery {
            expr,
            subquery,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(translate_expr(expr)?),
            query: Box::new(crate::sql::parse::query::translate_compound(subquery)?),
            negated: *negated,
        },
        S::Between {
            expr,
            negated,
            low,
            high,
        } => Expr::Between {
            expr: Box::new(translate_expr(expr)?),
            low: Box::new(translate_expr(low)?),
            high: Box::new(translate_expr(high)?),
            negated: *negated,
        },
        S::Like {
            negated,
            expr,
            pattern,
            ..
        } => Expr::Like {
            expr: Box::new(translate_expr(expr)?),
            pattern: Box::new(translate_expr(pattern)?),
            negated: *negated,
        },
        S::Function(f) => translate_function(f)?,
        // CASE, both forms (operand present = simple CASE).
        S::Case {
            operand,
            conditions,
            else_result,
            ..
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| translate_expr(o).map(Box::new))
                .transpose()?,
            branches: conditions
                .iter()
                .map(|w| Ok((translate_expr(&w.condition)?, translate_expr(&w.result)?)))
                .collect::<SqlResult<Vec<_>>>()?,
            else_expr: else_result
                .as_ref()
                .map(|e| translate_expr(e).map(Box::new))
                .transpose()?,
        },
        // CAST(x AS type): plain CAST only (TRY_/SAFE_CAST/`::` reject).
        S::Cast {
            kind: CastKind::Cast,
            expr,
            data_type,
            ..
        } => Expr::Cast {
            expr: Box::new(translate_expr(expr)?),
            to: translate_cast_spec(data_type)?,
        },
        S::Cast { kind, .. } => return Err(SqlError::unsupported(format!("cast kind {kind:?}"))),
        // CONVERT(x, type) shares the CAST target narrowing;
        // CONVERT(x USING cs) accepts the identity charsets only
        // (storage strings are utf8 already).
        S::Convert {
            is_try: false,
            expr,
            data_type: Some(data_type),
            charset: None,
            target_before_value: false,
            styles,
            ..
        } if styles.is_empty() => Expr::Cast {
            expr: Box::new(translate_expr(expr)?),
            to: translate_cast_spec(data_type)?,
        },
        S::Convert {
            is_try: false,
            expr,
            data_type: None,
            charset: Some(cs),
            target_before_value: false,
            styles,
            ..
        } if styles.is_empty() => {
            let cs = cs.to_string().to_lowercase();
            match cs.as_str() {
                "utf8" | "utf8mb4" => Expr::Cast {
                    expr: Box::new(translate_expr(expr)?),
                    to: CastSpec::Char(None),
                },
                other => {
                    return Err(SqlError::unsupported(format!(
                        "CONVERT ... USING {other} (v1: utf8/utf8mb4 only)"
                    )))
                }
            }
        }
        S::Convert { .. } => {
            return Err(SqlError::unsupported(
                "CONVERT forms (v1: CONVERT(x, type) / CONVERT(x USING utf8)",
            ))
        }
        // REGEXP / RLIKE and their NOT forms (same semantics).
        S::RLike {
            negated,
            expr,
            pattern,
            ..
        } => Expr::Regexp {
            expr: Box::new(translate_expr(expr)?),
            pattern: Box::new(translate_expr(pattern)?),
            negated: *negated,
        },
        // SUBSTRING in every spelling; TRIM plain + BOTH/LEADING/
        // TRAILING remstr forms; POSITION(x IN s) == LOCATE(x, s).
        S::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            crate::sql::parse::func_forms::translate_substring(expr, substring_from, substring_for)?
        }
        S::Trim {
            trim_where,
            trim_what,
            expr,
            trim_characters: None,
        } => crate::sql::parse::func_forms::translate_trim(trim_where, trim_what, expr)?,
        S::Position { expr, r#in } => {
            crate::sql::parse::func_forms::translate_position(expr, r#in)?
        }
        S::Trim { .. } | S::Overlay { .. } => {
            return Err(SqlError::unsupported(
                "string special forms; use the function form",
            ))
        }
        S::Ceil { expr, field } => {
            crate::sql::parse::func_forms::translate_ceil_floor(true, expr, field)?
        }
        S::Floor { expr, field } => {
            crate::sql::parse::func_forms::translate_ceil_floor(false, expr, field)?
        }
        other => return Err(SqlError::unsupported(format!("{other}"))),
    })
}

