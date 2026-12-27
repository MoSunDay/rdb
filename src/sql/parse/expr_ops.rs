//! Expression operator, cast, function & literal translation (`32-3` split from `expr.rs`).

use sqlparser::ast::{BinaryOperator, Expr as SqlExpr};

use crate::sql::parse::ast::{AggFunc, BinOp, CastSpec, Expr};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::schema::{Value, MAX_DECIMAL_SCALE};

use super::translate_expr;

pub(crate) fn translate_binop(op: &BinaryOperator) -> SqlResult<BinOp> {
    use BinaryOperator as B;
    Ok(match op {
        B::Plus => BinOp::Add,
        B::Minus => BinOp::Sub,
        B::Multiply => BinOp::Mul,
        B::Divide => BinOp::Div,
        B::Modulo => BinOp::Mod,
        B::Gt => BinOp::Gt,
        B::Lt => BinOp::Lt,
        B::GtEq => BinOp::GtEq,
        B::LtEq => BinOp::LtEq,
        B::Eq => BinOp::Eq,
        B::NotEq => BinOp::NotEq,
        B::And => BinOp::And,
        B::Or => BinOp::Or,
        // `<=>` (NULL-safe equality) and `XOR` (three-valued logical).
        B::Spaceship => BinOp::NullSafeEq,
        B::Xor => BinOp::LogicalXor,
        // Bitwise `& | ^` and shifts. sqlparser tags `<<`/`>>` with the
        // PG-prefixed variants even under the MySQL dialect (probed).
        B::BitwiseAnd => BinOp::BitAnd,
        B::BitwiseOr => BinOp::BitOr,
        B::BitwiseXor => BinOp::BitXor,
        B::PGBitwiseShiftLeft => BinOp::Shl,
        B::PGBitwiseShiftRight => BinOp::Shr,
        other => return Err(SqlError::unsupported(format!("operator {other}"))),
    })
}

/// Narrow a sqlparser CAST/CONVERT target to the MySQL subset the
/// storage layer can express (SIGNED/UNSIGNED/CHAR(n)/DECIMAL(p,s));
/// anything wider (BINARY, DATE, DOUBLE, ...) is a loud unsupported.
pub(crate) fn translate_cast_spec(dt: &sqlparser::ast::DataType) -> SqlResult<CastSpec> {
    use sqlparser::ast::{CharacterLength, DataType as D, ExactNumberInfo};
    let bad = || {
        SqlError::unsupported(format!(
            "cast target {dt} (v1: SIGNED/UNSIGNED/CHAR/DECIMAL)"
        ))
    };
    Ok(match dt {
        D::Signed | D::Int(_) | D::Integer(_) | D::BigInt(_) | D::SmallInt(_) | D::TinyInt(_) => {
            CastSpec::Signed
        }
        D::Unsigned => CastSpec::Unsigned,
        D::Char(None) | D::Text | D::Varchar(_) | D::String(_) => CastSpec::Char(None),
        D::Real => CastSpec::Real,
        D::Blob(_) => CastSpec::Blob,
        D::Char(Some(CharacterLength::IntegerLength { length, unit: None })) => {
            CastSpec::Char(Some(u32::try_from(*length).map_err(|_| bad())?))
        }
        D::Char(Some(_)) => return Err(bad()), // MAX / CHAR(n CHARACTERS) forms
        D::Decimal(info) => {
            let (precision, scale) = match info {
                ExactNumberInfo::PrecisionAndScale(p, s) => (*p, *s),
                ExactNumberInfo::Precision(p) => (*p, 0),
                // MySQL's bare DECIMAL defaults to (10, 0).
                ExactNumberInfo::None => (10, 0),
            };
            let (p, s) = (
                u8::try_from(precision).map_err(|_| bad())?,
                u8::try_from(scale).map_err(|_| bad())?,
            );
            if p == 0 || p > MAX_DECIMAL_SCALE || s > p {
                return Err(SqlError::unsupported(format!(
                    "cast target {dt} (precision 1..={MAX_DECIMAL_SCALE}, scale <= precision)"
                )));
            }
            CastSpec::Decimal {
                precision: p,
                scale: s,
            }
        }
        _ => return Err(bad()),
    })
}

pub(crate) fn translate_function(f: &sqlparser::ast::Function) -> SqlResult<Expr> {
    use sqlparser::ast::{DuplicateTreatment, FunctionArgExpr, FunctionArguments};
    let name = f.name.to_string().to_lowercase();
    // The date-arithmetic family: the second argument is an INTERVAL
    // special form, so it desugars before the generic argument loop.
    if matches!(
        name.as_str(),
        "date_add" | "date_sub" | "adddate" | "subdate"
    ) {
        return crate::sql::parse::func_forms::translate_date_add(&f.args, &name);
    }
    let (args, distinct, wildcard) = match &f.args {
        FunctionArguments::None => (Vec::new(), false, false),
        FunctionArguments::List(list) => {
            let mut args = Vec::new();
            let mut wildcard = false;
            for a in &list.args {
                match a {
                    sqlparser::ast::FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        args.push(translate_expr(e)?)
                    }
                    sqlparser::ast::FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => {
                        wildcard = true
                    }
                    _ => return Err(SqlError::unsupported("function argument forms")),
                }
            }
            (
                args,
                matches!(list.duplicate_treatment, Some(DuplicateTreatment::Distinct)),
                wildcard,
            )
        }
        FunctionArguments::Subquery(_) => {
            return Err(SqlError::unsupported("subquery function arguments"))
        }
    };
    if f.filter.is_some() {
        return Err(SqlError::unsupported("FILTER clauses"));
    }
    let agg = match name.as_str() {
        "count" if wildcard => {
            if !args.is_empty() || distinct {
                return Err(SqlError::parse("COUNT(*) takes no arguments"));
            }
            return Ok(Expr::Agg {
                func: AggFunc::Count,
                arg: None,
                distinct: false,
                sep: None,
            });
        }
        "count" => Some(AggFunc::Count),
        "sum" => Some(AggFunc::Sum),
        "avg" => Some(AggFunc::Avg),
        "min" if args.len() <= 1 => Some(AggFunc::Min),
        "max" if args.len() <= 1 => Some(AggFunc::Max),
        _ => None,
    };
    if matches!(name.as_str(), "max" | "min") && args.len() >= 2 && !distinct && f.over.is_none() {
        let scalar = if name == "max" { "greatest" } else { "least" };
        return Ok(Expr::Func {
            name: scalar.to_string(),
            args,
        });
    }
    if let Some(func) = agg {
        if f.over.is_some() {
            return Err(SqlError::unsupported("window functions"));
        }
        let arg = match args.len() {
            0 if matches!(func, AggFunc::Count) => None,
            1 => args.into_iter().next(),
            // Wrong argument count is MySQL 1582, the same error the
            // scalar signature table raises (prepare-time, per native
            // function); genuinely-unsupported shapes stay 1235.
            _ => return Err(crate::sql::exec::func::wrong_param_count(&name)),
        };
        return Ok(Expr::Agg {
            func,
            arg: arg.map(Box::new),
            distinct,
            sep: None,
        });
    }
    // GROUP_CONCAT: aggregate with the SEPARATOR clause riding on the
    // node; inner ORDER BY is the loud P2 reject.
    if name == "group_concat" {
        if f.over.is_some() {
            return Err(SqlError::unsupported("window functions"));
        }
        return crate::sql::parse::func_forms::translate_group_concat(&f.args, args, distinct);
    }
    // Scalar functions: the signature table rejects bad arity here
    // (prepare time); unknown names still flow to the evaluator's
    // "unknown function" error.
    if let Some(res) = crate::sql::parse::func_sig::check_signature(&name, args.len()) {
        res?;
    }
    Ok(Expr::Func { name, args })
}

/// Exact decimal literal of a plain `int.frac` number token: the digits
/// fold into an i128 mantissa one place at a time -- f64 is never
/// entered, so `0.1` stays exactly 1/10. Exponent spellings and anything
/// past 38 significant digits (the i128 digit budget) fall back to
/// Double (None), MySQL's own treatment of over-wide literals.
fn exact_number_literal(n: &str) -> Option<Value> {
    if !n.contains('.') || n.contains(['e', 'E']) {
        return None;
    }
    let (int_part, frac_part) = n.split_once('.')?;
    if !int_part
        .bytes()
        .chain(frac_part.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let scale = frac_part.len();
    if scale > usize::from(MAX_DECIMAL_SCALE) {
        return None;
    }
    // Leading zeros carry no precision; the fold below cannot overflow
    // once the significant digit count fits the mantissa budget.
    let significant = format!("{int_part}{frac_part}")
        .trim_start_matches('0')
        .len();
    if significant > usize::from(MAX_DECIMAL_SCALE) {
        return None;
    }
    let mut mantissa: i128 = 0;
    for b in int_part.bytes().chain(frac_part.bytes()) {
        mantissa = mantissa
            .checked_mul(10)?
            .checked_add(i128::from(b - b'0'))?;
    }
    Some(Value::Decimal(mantissa, scale as u8))
}

pub(crate) fn translate_value(v: &sqlparser::ast::ValueWithSpan) -> SqlResult<Value> {
    use sqlparser::ast::Value as SqlValue;
    Ok(match &v.value {
        SqlValue::Number(n, _) => {
            if let Ok(i) = n.parse::<i64>() {
                Value::Int(i)
            } else if let Some(v) = exact_number_literal(n) {
                v
            } else {
                n.parse::<f64>()
                    .map(Value::Double)
                    .map_err(|_| SqlError::parse(format!("bad number {n}")))?
            }
        }
        SqlValue::SingleQuotedString(s) | SqlValue::DoubleQuotedString(s) => Value::Str(s.clone()),
        SqlValue::NationalStringLiteral(s) => Value::Str(s.clone()),
        SqlValue::EscapedStringLiteral(s) => Value::Str(s.clone()),
        SqlValue::Boolean(b) => Value::Bool(*b),
        SqlValue::Null => Value::Null,
        SqlValue::Placeholder(s) => return Err(SqlError::parse(format!("named placeholder {s}"))),
        other => return Err(SqlError::unsupported(format!("literal {other}"))),
    })
}

/// Translate SQL `l IS [NOT] DISTINCT FROM r`, repairing `sqlparser`'s
/// low-precedence RHS capture when `r` is an unparenthesized `AND`/`OR` chain
/// (e.g. `a IS DISTINCT FROM b OR c IS DISTINCT FROM d`).
pub(crate) fn translate_is_distinct(l: &SqlExpr, r: &SqlExpr, distinct: bool) -> SqlResult<Expr> {
    if let SqlExpr::BinaryOp {
        left: rl,
        op: op @ (BinaryOperator::Or | BinaryOperator::And),
        right: rr,
    } = r
    {
        let lhs = translate_is_distinct(l, rl, distinct)?;
        let rhs = translate_expr(rr)?;
        return Ok(Expr::BinaryOp {
            left: Box::new(lhs),
            op: if matches!(op, BinaryOperator::And) {
                BinOp::And
            } else {
                BinOp::Or
            },
            right: Box::new(rhs),
        });
    }
    let eq = Expr::BinaryOp {
        left: Box::new(translate_expr(l)?),
        op: BinOp::NullSafeEq,
        right: Box::new(translate_expr(r)?),
    };
    Ok(if distinct {
        Expr::Not(Box::new(eq))
    } else {
        eq
    })
}
