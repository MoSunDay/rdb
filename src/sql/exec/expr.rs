//! Expression evaluation over decoded rows.
//!
//! Values are [`schema::Value`]s; rows are schema-ordered slices. Column
//! references resolve by (optional table, name) against the query's scope.

use crate::sql::parse::ast::{BinOp, CorrelatedKind, CorrelatedOut, Expr};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{format_decimal, SqlType, Value};
use crate::sql::storage::vector;
use crate::sql::temporal::{self, MICROS_PER_DAY};

use super::expr_decimal::{
    arith_decimal, cmp_decimal_decimal, cmp_decimal_f64, cmp_decimal_int, decimal_out_of_range,
    decimal_to_f64, fit_column, pow10,
};
use super::func::{eval_bitop, eval_case, eval_cast, eval_func, eval_lazy, regexp_match};

/// Resolve `table.name` -> column index; tables must be unambiguous.
pub trait ColumnScope {
    /// Returns Some(index into the row slice).
    fn resolve(&self, table: Option<&str>, name: &str) -> Option<usize>;
}

/// Plain single-table scope: matches any table qualifier (validated later).
pub struct SingleTableScope<'a> {
    pub columns: &'a [String],
}

impl ColumnScope for SingleTableScope<'_> {
    fn resolve(&self, table: Option<&str>, name: &str) -> Option<usize> {
        let _ = table;
        self.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
    }
}

/// Evaluate `e` against `row` (schema-ordered values).
pub fn eval<S: ColumnScope>(e: &Expr, scope: &S, row: &[Value]) -> SqlResult<Value> {
    let _depth_guard = super::expr_decimal::enter_eval_depth()?;
    match e {
        Expr::Lit(v) => Ok(v.clone()),
        Expr::Placeholder | Expr::IndexedPlaceholder(_) => Err(SqlError::new(
            ErrorCode::NotSupported,
            "unbound placeholder".to_string(),
        )),
        Expr::InHashSet { expr, set, negated } => {
            let v = eval(expr, scope, row)?;
            crate::sql::exec::tvf_json::eval_in_hash_set(&v, set, *negated)
        }
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. } => Err(SqlError::new(
            ErrorCode::NotSupported,
            "internal: unrewritten subquery reached evaluation",
        )),
        Expr::Correlated { kind, keys, cases } => {
            let key: Vec<Value> = keys
                .iter()
                .map(|k| eval(k, scope, row))
                .collect::<SqlResult<Vec<_>>>()?;
            let found = cases.iter().find(|(k, _)| k == &key).map(|(_, out)| out);
            match kind {
                CorrelatedKind::Scalar => match found {
                    Some(CorrelatedOut::Scalar(v)) => Ok(v.clone()),
                    _ => Ok(Value::Null),
                },
                CorrelatedKind::Exists { negated } => {
                    let any = matches!(found, Some(CorrelatedOut::Rows(r)) if !r.is_empty());
                    Ok(Value::Bool(if *negated { !any } else { any }))
                }
                CorrelatedKind::In { lhs, negated } => {
                    let v = eval(lhs, scope, row)?;
                    let items = match found {
                        Some(CorrelatedOut::Rows(r)) => r.as_slice(),
                        _ => &[],
                    };
                    in_predicate(&v, items, *negated)
                }
            }
        }
        Expr::Col { table, name } => {
            let idx = scope.resolve(table.as_deref(), name).ok_or_else(|| {
                SqlError::new(ErrorCode::BadField, format!("unknown column '{name}'"))
            })?;
            row.get(idx).cloned().ok_or_else(|| {
                SqlError::new(ErrorCode::BadField, format!("column '{name}' out of range"))
            })
        }
        Expr::BinaryOp { left, op, right } => {
            let l = eval(left, scope, row)?;
            let r = eval(right, scope, row)?;
            eval_binop(op, &l, &r)
        }
        Expr::Not(inner) => {
            let v = eval(inner, scope, row)?;
            Ok(match truthy_as_tristate(&v)? {
                Some(b) => Value::Bool(!b),
                None => Value::Null,
            })
        }
        Expr::Neg(inner) => {
            let v = eval(inner, scope, row)?;
            match v {
                Value::Int(i) => Ok(Value::Int(
                    i.checked_neg()
                        .ok_or_else(|| bigint_out_of_range(&format!("(- {i})")))?,
                )),
                Value::Double(d) => Ok(Value::Double(-d)),
                Value::Decimal(m, s) => Ok(Value::Decimal(
                    m.checked_neg().ok_or_else(|| {
                        bigint_out_of_range(&format!("(- {})", format_decimal(m, s)))
                    })?,
                    s,
                )),
                Value::Null => Ok(Value::Null),
                other => Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("cannot negate {other:?}"),
                )),
            }
        }
        Expr::IsNull { expr, negated } => {
            let v = eval(expr, scope, row)?;
            let is_null = matches!(v, Value::Null);
            Ok(Value::Bool(if *negated { !is_null } else { is_null }))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval(expr, scope, row)?;
            let mut items = Vec::with_capacity(list.len());
            for item in list {
                items.push(eval(item, scope, row)?);
            }
            in_predicate(&v, &items, *negated)
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval(expr, scope, row)?;
            let lo = eval(low, scope, row)?;
            let hi = eval(high, scope, row)?;
            if matches!(v, Value::Null) || matches!(lo, Value::Null) || matches!(hi, Value::Null) {
                return Ok(Value::Null);
            }
            let ge_lo = cmp_values(&v, &lo)?.is_ge();
            let le_hi = cmp_values(&v, &hi)?.is_le();
            let inside = ge_lo && le_hi;
            Ok(Value::Bool(if *negated { !inside } else { inside }))
        }
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            // T08: Fuse `LOWER(lhs) LIKE LOWER(rhs)` into zero-alloc ASCII CI matching.
            let (lhs_expr, rhs_expr, ci) = match (unwrap_lower_arg(expr), unwrap_lower_arg(pattern))
            {
                (Some(le), Some(re)) => (le, re, true),
                _ => (expr.as_ref(), pattern.as_ref(), false),
            };
            let v = eval(lhs_expr, scope, row)?;
            let p = eval(rhs_expr, scope, row)?;
            if matches!(v, Value::Null) || matches!(p, Value::Null) {
                return Ok(Value::Null);
            }
            let (Value::Str(s), Value::Str(pat)) = (&v, &p) else {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    "LIKE requires string operands".to_string(),
                ));
            };
            let matched = if ci {
                like_match_ci(s, pat)
            } else {
                like_match(s, pat)
            };
            Ok(Value::Bool(if *negated { !matched } else { matched }))
        }
        Expr::Agg { .. } => Err(SqlError::new(
            ErrorCode::NotSupported,
            "aggregate used outside aggregation".to_string(),
        )),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => eval_case(
            operand.as_deref(),
            branches,
            else_expr.as_deref(),
            scope,
            row,
        ),
        Expr::Cast { expr, to } => eval_cast(eval(expr, scope, row)?, to),
        Expr::Regexp {
            expr,
            pattern,
            negated,
        } => {
            let v = eval(expr, scope, row)?;
            let p = eval(pattern, scope, row)?;
            Ok(match regexp_match(&v, &p)? {
                Value::Int(i) => Value::Int(if *negated { 1 - i } else { i }),
                null @ Value::Null => null,
                other => unreachable!("regexp_match yields Int or Null, got {other:?}"),
            })
        }
        Expr::Func { name, args } => {
            if let Some(r) = eval_lazy(name, args, scope, row) {
                return r;
            }
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, scope, row)?);
            }
            eval_func(name, &vals)
        }
        Expr::InsertValues(col) => Err(crate::sql::exec::upsert::stray_values_marker(col)),
    }
}

/// Three-valued `x [NOT] IN (items)`: NULL `x` is unknown; a NULL
/// member only makes the result unknown when nothing compared equal.
/// Empty items: plain IN is false, NOT IN is true (the SQL empty-set
/// rule). Shared by literal IN lists and bound correlated IN
/// subqueries.
fn in_predicate(v: &Value, items: &[Value], negated: bool) -> SqlResult<Value> {
    if matches!(v, Value::Null) {
        return Ok(Value::Null);
    }
    let mut saw_null = false;
    for item in items {
        if matches!(item, Value::Null) {
            saw_null = true;
        } else if eq_values(v, item)? {
            return Ok(Value::Bool(!negated));
        }
    }
    if saw_null {
        return Ok(Value::Null);
    }
    Ok(Value::Bool(negated))
}

/// SQL three-valued truthiness: NULL -> error context handled by callers.
pub fn truthy(v: &Value) -> SqlResult<bool> {
    match v {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(*b),
        Value::Int(i) => Ok(*i != 0),
        Value::Double(d) => Ok(*d != 0.0),
        Value::Decimal(m, _) => Ok(*m != 0),
        other => Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("{other:?} is not a boolean"),
        )),
    }
}

/// Value-level binary operator (shared with the function families:
/// `MOD(a,b)` is exactly `a % b`).
pub(crate) fn eval_binop(op: &BinOp, l: &Value, r: &Value) -> SqlResult<Value> {
    use BinOp::*;
    match op {
        And => {
            if truthy_as_tristate(l)? == Some(false) || truthy_as_tristate(r)? == Some(false) {
                return Ok(Value::Bool(false));
            }
            if truthy_as_tristate(l)? == Some(true) && truthy_as_tristate(r)? == Some(true) {
                return Ok(Value::Bool(true));
            }
            Ok(Value::Null)
        }
        Or => {
            if truthy_as_tristate(l)? == Some(true) || truthy_as_tristate(r)? == Some(true) {
                return Ok(Value::Bool(true));
            }
            if truthy_as_tristate(l)? == Some(false) && truthy_as_tristate(r)? == Some(false) {
                return Ok(Value::Bool(false));
            }
            Ok(Value::Null)
        }
        Eq | NotEq | Lt | LtEq | Gt | GtEq => {
            if matches!(l, Value::Null) || matches!(r, Value::Null) {
                return Ok(Value::Null);
            }
            if matches!(op, Eq | NotEq)
                && (matches!(l, Value::Vector(_)) || matches!(r, Value::Vector(_)))
            {
                let b = eq_values(l, r)?;
                return Ok(Value::Bool(if matches!(op, Eq) { b } else { !b }));
            }
            let c = cmp_values(l, r)?;
            let b = match op {
                Eq => c.is_eq(),
                NotEq => c.is_ne(),
                Lt => c.is_lt(),
                LtEq => c.is_le(),
                Gt => c.is_gt(),
                GtEq => c.is_ge(),
                _ => unreachable!(),
            };
            Ok(Value::Bool(b))
        }
        NullSafeEq => {
            let b = match (l, r) {
                (Value::Null, Value::Null) => true,
                (Value::Null, _) | (_, Value::Null) => false,
                (a, b) => eq_values(a, b)?,
            };
            Ok(Value::Bool(b))
        }
        LogicalXor => Ok(match (truthy_as_tristate(l)?, truthy_as_tristate(r)?) {
            (Some(a), Some(b)) => Value::Bool(a != b),
            _ => Value::Null,
        }),
        BitAnd | BitOr | BitXor | Shl | Shr => eval_bitop(op, l, r),
        Add | Sub | Mul | Div | Mod => {
            if matches!(l, Value::Null) || matches!(r, Value::Null) {
                return Ok(Value::Null);
            }
            arith(op, l, r)
        }
    }
}

fn truthy_as_tristate(v: &Value) -> SqlResult<Option<bool>> {
    match v {
        Value::Null => Ok(None),
        other => Ok(Some(truthy(other)?)),
    }
}

/// MySQL 1690 wording: integer overflow is a loud error, never a
/// silent wrap. `expr` is the rendered operation ("(a + b)", "(- x)",
/// "ABS(x)").
pub(crate) fn bigint_out_of_range(expr: &str) -> SqlError {
    SqlError::new(
        ErrorCode::WrongValue,
        format!("BIGINT value is out of range in '{expr}'"),
    )
}

fn arith(op: &BinOp, l: &Value, r: &Value) -> SqlResult<Value> {
    use BinOp::*;
    if matches!(l, Value::Date(_) | Value::DateTime(_))
        || matches!(r, Value::Date(_) | Value::DateTime(_))
    {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            "DATE/DATETIME values do not support arithmetic".to_string(),
        ));
    }
    let decimal_mode = (matches!(l, Value::Decimal(..)) || matches!(r, Value::Decimal(..)))
        && !matches!(l, Value::Double(_))
        && !matches!(r, Value::Double(_));
    if decimal_mode {
        return arith_decimal(op, l, r);
    }
    let double_mode = matches!(l, Value::Double(_)) || matches!(r, Value::Double(_));
    if double_mode {
        let a = as_double(l)?;
        let b = as_double(r)?;
        let v = match op {
            Add => a + b,
            Sub => a - b,
            Mul => a * b,
            Div => {
                if b == 0.0 {
                    return Ok(Value::Null);
                }
                a / b
            }
            Mod => {
                if b == 0.0 {
                    return Ok(Value::Null);
                }
                a % b
            }
            _ => unreachable!(),
        };
        return Ok(Value::Double(v));
    }
    let (Value::Int(a), Value::Int(b)) = (l, r) else {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("arithmetic on {l:?} and {r:?}"),
        ));
    };
    let sym = match op {
        Add => "+",
        Sub => "-",
        Mul => "*",
        Div => "/",
        _ => "%",
    };
    let v = match op {
        Add => a.checked_add(*b),
        Sub => a.checked_sub(*b),
        Mul => a.checked_mul(*b),
        Div => {
            if *b == 0 {
                return Ok(Value::Null);
            }
            a.checked_div(*b)
        }
        Mod => {
            if *b == 0 {
                return Ok(Value::Null);
            }
            // rejects it (its overflow is the paired division), so the
            // wrapping rem is the exact answer here.
            return Ok(Value::Int(a.wrapping_rem(*b)));
        }
        _ => unreachable!(),
    };
    Ok(Value::Int(v.ok_or_else(|| {
        bigint_out_of_range(&format!("({a} {sym} {b})"))
    })?))
}

#[path = "expr_cmp.rs"]
mod cmp;
pub use self::cmp::{cmp_values, coerce};
pub(crate) use self::cmp::{as_double, eq_values};
use self::cmp::unwrap_lower_arg;
pub(crate) use super::expr_like::{like_match, like_match_ci};

#[cfg(test)]
#[path = "expr_tests.rs"]
mod tests;
