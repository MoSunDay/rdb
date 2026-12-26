//! SQL value comparison, equality, and type coercion split from `sql::exec::expr` (`16-4`).

use super::*;

pub(crate) fn as_double(v: &Value) -> SqlResult<f64> {
    match v {
        Value::Int(i) => Ok(*i as f64),
        Value::Double(d) => Ok(*d),
        Value::Decimal(m, s) => Ok(decimal_to_f64(*m, *s)),
        other => Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("{other:?} is not numeric"),
        )),
    }
}

pub fn cmp_values(l: &Value, r: &Value) -> SqlResult<std::cmp::Ordering> {
    use std::cmp::Ordering;
    use Value::*;
    Ok(match (l, r) {
        (Int(a), Int(b)) => a.cmp(b),
        (Double(a), Double(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
        (Int(a), Double(b)) => (*a as f64).partial_cmp(b).unwrap_or(Ordering::Equal),
        (Double(a), Int(b)) => a.partial_cmp(&(*b as f64)).unwrap_or(Ordering::Equal),
        // Exact zero-overflow Decimal comparisons across Decimal, Int, and IEEE-754 Double.
        (Decimal(a, sa), Decimal(b, sb)) => cmp_decimal_decimal(*a, *sa, *b, *sb),
        (Decimal(a, sa), Int(b)) => cmp_decimal_int(*a, *sa, *b),
        (Int(a), Decimal(b, sb)) => cmp_decimal_int(*b, *sb, *a).reverse(),
        (Decimal(a, sa), Double(b)) => {
            cmp_decimal_f64(*a, *sa, *b).ok_or_else(|| cmp_unsupported(l, r))?
        }
        (Double(a), Decimal(b, sb)) => cmp_decimal_f64(*b, *sb, *a)
            .map(Ordering::reverse)
            .ok_or_else(|| cmp_unsupported(l, r))?,
        (Decimal(a, sa), Str(b)) => match Value::parse_decimal(b) {
            Ok(v @ Value::Decimal(..)) => cmp_values(&Decimal(*a, *sa), &v)?,
            Ok(_) => unreachable!("parse_decimal only yields Decimal"),
            Err(_) => {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("Incorrect DECIMAL value: '{b}'"),
                ))
            }
        },
        (Str(a), Decimal(b, sb)) => match Value::parse_decimal(a) {
            Ok(v @ Value::Decimal(..)) => cmp_values(&v, &Decimal(*b, *sb))?,
            Ok(_) => unreachable!("parse_decimal only yields Decimal"),
            Err(_) => {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("Incorrect DECIMAL value: '{a}'"),
                ))
            }
        },
        (Bool(a), Bool(b)) => a.cmp(b),
        (Str(a), Str(b)) => a.cmp(b),
        (Bytes(a), Bytes(b)) => a.cmp(b),
        (Str(a), Bytes(b)) => a.as_bytes().cmp(b.as_slice()),
        (Bytes(a), Str(b)) => a.as_slice().cmp(b.as_bytes()),
        // Vectors carry NO order: an equal pair reports Equal (IN,
        // `<=>`, set-op dedup); every other pairing refuses -- ranges
        // and ORDER BY never invent an ordering (see `storage::vector`).
        (Vector(_), Vector(_)) | (Str(_), Vector(_)) | (Vector(_), Str(_)) => {
            if eq_values(l, r)? {
                Ordering::Equal
            } else {
                return Err(cmp_unsupported(l, r));
            }
        }
        // Same-domain temporals compare as their underlying integers.
        (Date(a), Date(b)) => a.cmp(b),
        (DateTime(a), DateTime(b)) => a.cmp(b),
        // Cross-scale: lift days to microseconds once, preserving operand order.
        (Date(d), DateTime(t)) => d
            .checked_mul(MICROS_PER_DAY)
            .map(|dm| dm.cmp(t))
            .ok_or_else(|| {
                SqlError::new(
                    ErrorCode::NotSupported,
                    format!("cannot compare {l:?} with {r:?}"),
                )
            })?,
        (DateTime(t), Date(d)) => d
            .checked_mul(MICROS_PER_DAY)
            .map(|dm| t.cmp(&dm))
            .ok_or_else(|| {
                SqlError::new(
                    ErrorCode::NotSupported,
                    format!("cannot compare {l:?} with {r:?}"),
                )
            })?,
        // A string compares against a temporal in the temporal's domain:
        // parse it canonically; anything else is an incorrect value.
        (Str(s), Date(d)) => match temporal::parse_date(s) {
            Some(p) => p.cmp(d),
            None => {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("Incorrect DATE value: '{s}'"),
                ))
            }
        },
        (Date(d), Str(s)) => match temporal::parse_date(s) {
            Some(p) => d.cmp(&p),
            None => {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("Incorrect DATE value: '{s}'"),
                ))
            }
        },
        (Str(s), DateTime(t)) => match temporal::parse_datetime(s) {
            Some(p) => p.cmp(t),
            None => {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("Incorrect DATETIME value: '{s}'"),
                ))
            }
        },
        (DateTime(t), Str(s)) => match temporal::parse_datetime(s) {
            Some(p) => t.cmp(&p),
            None => {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("Incorrect DATETIME value: '{s}'"),
                ))
            }
        },
        // An integer compares as the temporal's compact YYYYMMDD[HMS] form.
        (Int(_), Date(_)) | (Date(_), Int(_)) => {
            let (i, d) = match (l, r) {
                (Int(i), Date(d)) | (Date(d), Int(i)) => (*i, *d),
                _ => unreachable!("guard pins the pair shape"),
            };
            temporal::compact_date(d)
                .map(|c| {
                    if matches!(l, Int(_)) {
                        i.cmp(&c)
                    } else {
                        c.cmp(&i)
                    }
                })
                .ok_or_else(|| {
                    SqlError::new(
                        ErrorCode::NotSupported,
                        format!("cannot compare {l:?} with {r:?}"),
                    )
                })?
        }
        (Int(_), DateTime(_)) | (DateTime(_), Int(_)) => {
            let (i, t) = match (l, r) {
                (Int(i), DateTime(t)) | (DateTime(t), Int(i)) => (*i, *t),
                _ => unreachable!("guard pins the pair shape"),
            };
            temporal::compact_datetime(t)
                .map(|c| {
                    if matches!(l, Int(_)) {
                        i.cmp(&c)
                    } else {
                        c.cmp(&i)
                    }
                })
                .ok_or_else(|| {
                    SqlError::new(
                        ErrorCode::NotSupported,
                        format!("cannot compare {l:?} with {r:?}"),
                    )
                })?
        }
        (a, b) => {
            return Err(SqlError::new(
                ErrorCode::NotSupported,
                format!("cannot compare {a:?} with {b:?}"),
            ))
        }
    })
}

/// Shared "no total order here" error of `cmp_values` (used by the
/// decimal alignment fallbacks).
fn cmp_unsupported(l: &Value, r: &Value) -> SqlError {
    SqlError::new(
        ErrorCode::NotSupported,
        format!("cannot compare {l:?} with {r:?}"),
    )
}

/// SQL LIKE matching lives in [`crate::sql::exec::expr_like`] (an
/// iterative DP; this module's `Expr::Like` arm and the SHOW metadata
/// surface share it).
pub(super) fn unwrap_lower_arg(e: &Expr) -> Option<&Expr> {
    match e {
        Expr::Func { name, args } if args.len() == 1 && name.eq_ignore_ascii_case("lower") => {
            Some(&args[0])
        }
        _ => None,
    }
}

pub(crate) fn eq_values(l: &Value, r: &Value) -> SqlResult<bool> {
    // Vectors are equality-only; `cmp_values` would refuse an unequal
    // pair (see `vector_eq`).
    if matches!(l, Value::Vector(_)) || matches!(r, Value::Vector(_)) {
        return vector_eq(l, r);
    }
    Ok(cmp_values(l, r)?.is_eq())
}

/// Vector equality: bytewise on the f32 payloads; a string operand
/// parses in the vector domain first (the temporal-vs-Str pattern of
/// `cmp_values`). Other vector pairings refuse.
fn vector_eq(l: &Value, r: &Value) -> SqlResult<bool> {
    let parse = |s: &str| {
        vector::parse_vector_literal(s).map_err(|e| SqlError::new(ErrorCode::WrongValue, e))
    };
    Ok(match (l, r) {
        (Value::Vector(a), Value::Vector(b)) => vector::bits_equal(a, b),
        (Value::Str(s), Value::Vector(b)) | (Value::Vector(b), Value::Str(s)) => {
            vector::bits_equal(&parse(s)?, b)
        }
        _ => return Err(cmp_unsupported(l, r)),
    })
}

/// Coerce a value for a typed column on write (INSERT/UPDATE payload).
pub fn coerce(v: Value, ty: SqlType) -> SqlResult<Value> {
    if matches!(v, Value::Null) {
        return Ok(v);
    }
    Ok(match (v, ty) {
        (Value::Bool(b), SqlType::Int) => Value::Int(i64::from(b)),
        (Value::Int(i), SqlType::Double) => Value::Double(i as f64),
        (Value::Int(i), SqlType::Bool) => Value::Bool(i != 0),
        (Value::Str(s), SqlType::Blob) => Value::Bytes(s.into_bytes()),
        // Decimal column coercion: every source first becomes an exact
        // (mantissa, scale) pair -- Ints scale up, decimals rescale,
        // strings parse, doubles go through their shortest round-trip
        // text (never the lossy f64 product) -- and the column width
        // then bounds the stored mantissa (see fit_column).
        (Value::Int(i), SqlType::Decimal { precision, scale }) => {
            fit_column(i128::from(i), 0, precision, scale, &i.to_string())?
        }
        (Value::Double(d), SqlType::Decimal { precision, scale }) => {
            if !d.is_finite() {
                return Err(decimal_out_of_range(&format!("{d}"), scale));
            }
            // Rust's f64 Display is the shortest round-tripping
            // decimal spelling; parsing it back is exact.
            let text = format!("{d}");
            match Value::parse_decimal(&text)
                .map_err(|e| SqlError::new(ErrorCode::WrongValue, e))?
            {
                Value::Decimal(m, s) => fit_column(m, s, precision, scale, &text)?,
                _ => unreachable!("parse_decimal yields Decimal"),
            }
        }
        (Value::Str(s), SqlType::Decimal { precision, scale }) => {
            match Value::parse_decimal(&s).map_err(|e| SqlError::new(ErrorCode::WrongValue, e))? {
                Value::Decimal(m, from) => fit_column(m, from, precision, scale, &s)?,
                _ => unreachable!("parse_decimal yields Decimal"),
            }
        }
        (Value::Decimal(m, s), SqlType::Decimal { precision, scale }) => {
            fit_column(m, s, precision, scale, &format_decimal(m, s))?
        }
        (Value::Decimal(m, s), SqlType::Int) => {
            let whole = m / pow10(s);
            i64::try_from(whole)
                .map(Value::Int)
                .map_err(|_| decimal_out_of_range(&format_decimal(m, s), 0))?
        }
        (Value::Decimal(m, s), SqlType::Double) => Value::Double(decimal_to_f64(m, s)),
        (Value::Decimal(m, s), SqlType::VarChar) => Value::Str(format_decimal(m, s)),
        (Value::Decimal(m, _), SqlType::Bool) => Value::Bool(m != 0),
        // Temporal coercion: strings via the canonical spellings, ints
        // via the compact YYYYMMDD[HHMMSS] forms; anything unparsable is
        // an incorrect value, not a silent NULL (MySQL 1292 style).
        (Value::Str(s), SqlType::Date) => {
            Value::Date(temporal::parse_date(&s).ok_or_else(|| incorrect_value("DATE", &s))?)
        }
        (Value::Str(s), SqlType::DateTime) => Value::DateTime(
            temporal::parse_datetime(&s).ok_or_else(|| incorrect_value("DATETIME", &s))?,
        ),
        (Value::Int(i), SqlType::Date) => Value::Date(
            temporal::parse_compact_date(i)
                .ok_or_else(|| incorrect_value("DATE", &i.to_string()))?,
        ),
        (Value::Int(i), SqlType::DateTime) => Value::DateTime(
            temporal::parse_compact_datetime(i)
                .ok_or_else(|| incorrect_value("DATETIME", &i.to_string()))?,
        ),
        // Date -> DateTime is midnight of that day; the reverse truncates.
        (Value::Date(d), SqlType::DateTime) => Value::DateTime(
            d.checked_mul(MICROS_PER_DAY)
                .ok_or_else(|| incorrect_value("DATETIME", &d.to_string()))?,
        ),
        (Value::DateTime(us), SqlType::Date) => Value::Date(us.div_euclid(MICROS_PER_DAY)),
        // Text and compact-integer renderings of a temporal.
        (Value::Date(d), SqlType::VarChar) => Value::Str(temporal::format_date(d)),
        (Value::DateTime(us), SqlType::VarChar) => Value::Str(temporal::format_datetime(us)),
        (Value::Date(d), SqlType::Int) => Value::Int(
            temporal::compact_date(d).ok_or_else(|| incorrect_value("DATE", &d.to_string()))?,
        ),
        (Value::DateTime(us), SqlType::Int) => Value::Int(
            temporal::compact_datetime(us)
                .ok_or_else(|| incorrect_value("DATETIME", &us.to_string()))?,
        ),
        (Value::Bytes(b), SqlType::VarChar) => Value::Str(String::from_utf8(b).map_err(|_| {
            SqlError::new(ErrorCode::BadNull, "blob is not valid utf8".to_string())
        })?),
        (vv @ (Value::Str(_) | Value::Vector(_)), SqlType::Vector { dim }) => Value::Vector(
            vector::coerce_value(vv, dim).map_err(|e| SqlError::new(ErrorCode::WrongValue, e))?,
        ),
        (Value::Bytes(b), SqlType::Vector { dim }) => {
            let vec = crate::sql::exec::func::vector_arg("vector", &Value::Bytes(b))?;
            Value::Vector(
                vector::coerce_value(Value::Vector(vec), dim)
                    .map_err(|e| SqlError::new(ErrorCode::WrongValue, e))?,
            )
        }
        (v, t) if v.sql_type() == Some(t) => v,
        (v, t) => {
            return Err(SqlError::new(
                ErrorCode::WrongValueCount,
                format!("cannot store {v:?} into {t:?} column"),
            ))
        }
    })
}

/// Loud incorrect-value error of a temporal coercion (the parse failed).
fn incorrect_value(domain: &str, s: &str) -> SqlError {
    SqlError::new(
        ErrorCode::WrongValue,
        format!("Incorrect {domain} value: '{s}'"),
    )
}

