use super::*;

#[test]
fn cmp_decimal_domains() {
    use std::cmp::Ordering::*;
    let d = |m: i128, s: u8| Value::Decimal(m, s);
    assert_eq!(cmp_values(&d(123, 2), &d(124, 2)), Ok(Less));
    assert_eq!(cmp_values(&d(-123, 2), &d(123, 2)), Ok(Less));
    // Cross-scale alignment is exact.
    assert_eq!(cmp_values(&d(123, 2), &d(1230, 3)), Ok(Equal));
    assert_eq!(cmp_values(&d(123, 2), &d(12, 1)), Ok(Greater));
    assert_eq!(cmp_values(&d(123, 2), &d(13, 1)), Ok(Less));
    // Decimal vs Int is exact.
    assert_eq!(cmp_values(&d(250, 2), &Value::Int(2)), Ok(Greater));
    assert_eq!(cmp_values(&d(250, 2), &Value::Int(3)), Ok(Less));
    assert_eq!(cmp_values(&Value::Int(2), &d(200, 2)), Ok(Equal));
    // Double/Str operands coarsen through f64 / a decimal parse.
    assert_eq!(cmp_values(&d(150, 2), &Value::Double(1.5)), Ok(Equal));
    assert_eq!(cmp_values(&Value::Double(1.4), &d(150, 2)), Ok(Less));
    assert_eq!(
        cmp_values(&d(150, 2), &Value::Str("1.50".into())),
        Ok(Equal)
    );
    assert_eq!(
        cmp_values(&Value::Str("1.499".into()), &d(150, 2)),
        Ok(Less)
    );
    assert!(cmp_values(&d(150, 2), &Value::Str("x".into())).is_err());
    // Extreme cross-scale Decimal/Int/Double comparisons stay exact with zero overflow.
    assert_eq!(
        cmp_values(&Value::Decimal(i128::MAX - 5, 0), &Value::Decimal(0, 38)),
        Ok(Greater)
    );
    assert_eq!(
        cmp_values(&Value::Decimal(i128::MAX, 38), &Value::Int(i64::MAX)),
        Ok(Less)
    );
    assert_eq!(
        cmp_values(&Value::Decimal(i128::MAX, 38), &Value::Int(i64::MIN)),
        Ok(Greater)
    );
    assert_eq!(
        cmp_values(
            &Value::Decimal(900_719_925_474_099_300, 2),
            &Value::Double(9_007_199_254_740_992.0),
        ),
        Ok(Greater)
    );
}

#[test]
fn eval_decimal_arith_and_truthy() {
    use crate::sql::parse::ast::BinOp::*;
    let bin = |op: BinOp, l: Value, r: Value| {
        eval(
            &Expr::BinaryOp {
                left: Box::new(Expr::Lit(l)),
                op,
                right: Box::new(Expr::Lit(r)),
            },
            &Scope,
            &[],
        )
    };
    let d = |m: i128, s: u8| Value::Decimal(m, s);
    // Same-scale add/sub ride i128 directly.
    assert_eq!(bin(Add, d(123, 2), d(456, 2)), Ok(d(579, 2)));
    assert_eq!(bin(Sub, d(123, 2), d(456, 2)), Ok(d(-333, 2)));
    // Cross-scale aligns to the coarser scale; Int lifts to scale 0.
    assert_eq!(bin(Add, d(123, 2), d(4, 1)), Ok(d(163, 2)));
    assert_eq!(bin(Add, d(123, 2), Value::Int(1)), Ok(d(223, 2)));
    // Mul multiplies mantissae and adds scales.
    assert_eq!(bin(Mul, d(123, 2), d(45, 1)), Ok(d(5535, 3)));
    assert_eq!(bin(Mul, d(5, 0), Value::Int(6)), Ok(d(30, 0)));
    // Div scales to the dividend scale + 4 (MySQL
    // div_precision_increment), div-by-zero is NULL.
    assert_eq!(bin(Div, d(100, 0), d(4, 0)), Ok(Value::Decimal(250_000, 4)));
    assert_eq!(bin(Div, d(1, 0), d(4, 0)), Ok(Value::Decimal(2500, 4)));
    assert_eq!(bin(Div, d(1, 2), d(3, 0)), Ok(Value::Decimal(3333, 6)));
    assert_eq!(bin(Div, d(1, 0), d(0, 0)), Ok(Value::Null));
    assert_eq!(bin(Mod, d(7, 0), d(3, 0)), Ok(d(1, 0)));
    assert_eq!(bin(Mod, d(123, 2), Value::Int(1)), Ok(d(23, 2)));
    assert_eq!(bin(Mod, d(7, 0), d(0, 0)), Ok(Value::Null));
    // Mixed with Double: double mode (coarsened).
    assert_eq!(
        bin(Add, d(150, 2), Value::Double(1.0)),
        Ok(Value::Double(2.5))
    );
    // Truthiness is the mantissa.
    assert_eq!(truthy(&d(0, 4)), Ok(false));
    assert_eq!(truthy(&d(1, 38)), Ok(true));
    // Unary neg keeps the scale.
    assert_eq!(
        eval(&Expr::Neg(Box::new(Expr::Lit(d(123, 2)))), &Scope, &[],),
        Ok(d(-123, 2))
    );
    // Overflow refuses rather than wrapping.
    assert!(bin(Add, Value::Decimal(i128::MAX, 0), d(1, 0)).is_err());
    assert!(bin(Mul, Value::Decimal(i128::MAX / 2, 0), d(4, 0)).is_err());
    // Scale sum beyond 38 refuses (mul) instead of mis-storing.
    assert!(bin(Mul, d(1, 20), d(1, 20)).is_err());
}

#[test]
fn coerce_decimal_columns() {
    let dec = |p: u8, s: u8| SqlType::Decimal {
        precision: p,
        scale: s,
    };
    // Int scales up exactly.
    assert_eq!(
        coerce(Value::Int(7), dec(18, 2)),
        Ok(Value::Decimal(700, 2))
    );
    // Strings parse at their own scale, then rescale to the column's.
    assert_eq!(
        coerce(Value::Str("12.345".into()), dec(18, 2)),
        Ok(Value::Decimal(1235, 2)) // rounded half-up from 1234.5
    );
    assert_eq!(
        coerce(Value::Str("-12.345".into()), dec(18, 2)),
        Ok(Value::Decimal(-1235, 2)) // half away from zero
    );
    assert_eq!(
        coerce(Value::Str("12.34".into()), dec(18, 2)),
        Ok(Value::Decimal(1234, 2))
    );
    // Malformed strings are incorrect values (1292 style).
    let err = coerce(Value::Str("12.3.4".into()), dec(18, 2)).unwrap_err();
    assert_eq!(err.code, ErrorCode::WrongValue);
    // Cross-scale decimals rescale both directions.
    assert_eq!(
        coerce(Value::Decimal(1234, 3), dec(18, 2)),
        Ok(Value::Decimal(123, 2)) // 1.234 -> 1.23 (round down)
    );
    assert_eq!(
        coerce(Value::Decimal(1235, 3), dec(18, 2)),
        Ok(Value::Decimal(124, 2)) // 1.235 -> 1.24 (half away)
    );
    assert_eq!(
        coerce(Value::Decimal(12, 0), dec(18, 3)),
        Ok(Value::Decimal(12_000, 3))
    );
    // Doubles round half-away at the column scale (through the f64
    // product -- binary-representable inputs only).
    assert_eq!(
        coerce(Value::Double(1.006), dec(18, 2)),
        Ok(Value::Decimal(101, 2))
    );
    assert_eq!(
        coerce(Value::Double(-1.006), dec(18, 2)),
        Ok(Value::Decimal(-101, 2))
    );
    assert_eq!(
        coerce(Value::Double(1.004), dec(18, 2)),
        Ok(Value::Decimal(100, 2))
    );
    // Decimal -> other domains.
    assert_eq!(
        coerce(Value::Decimal(123, 2), SqlType::Int),
        Ok(Value::Int(1))
    );
    assert_eq!(
        coerce(Value::Decimal(-190, 2), SqlType::Int),
        Ok(Value::Int(-1))
    );
    assert_eq!(
        coerce(Value::Decimal(150, 2), SqlType::Double),
        Ok(Value::Double(1.5))
    );
    assert_eq!(
        coerce(Value::Decimal(-123, 2), SqlType::VarChar),
        Ok(Value::Str("-1.23".into()))
    );
    // An Int mantissa beyond the column scale is out of range (loud).
    let err = coerce(Value::Int(i64::MAX), dec(38, 38)).unwrap_err();
    assert_eq!(err.code, ErrorCode::WrongValue);
}

// Exact division semantics: the result scale is the dividend scale plus
// four (capped at 38) and the discarded remainder rounds half away from
// zero, so 2/3 -> 0.6667 and -2/3 -> -0.6667 like MySQL.
#[test]
fn eval_division_decimal_scale_and_rounding() {
    use crate::sql::parse::ast::BinOp::*;
    let bin = |op, l, r| {
        eval(
            &Expr::BinaryOp {
                left: Box::new(Expr::Lit(l)),
                op,
                right: Box::new(Expr::Lit(r)),
            },
            &Scope,
            &[],
        )
    };
    let d = |m: i128, s: u8| Value::Decimal(m, s);
    assert_eq!(bin(Div, d(1, 0), d(8, 0)), Ok(d(1250, 4)));
    assert_eq!(bin(Div, d(2, 0), d(3, 0)), Ok(d(6667, 4)));
    assert_eq!(bin(Div, d(-2, 0), d(3, 0)), Ok(d(-6667, 4)));
    assert_eq!(bin(Div, d(1, 0), d(6, 0)), Ok(d(1667, 4)));
    // Scales ride along: dividend scale carries, divisor scale lifts.
    assert_eq!(bin(Div, d(1, 3), d(2, 0)), Ok(d(5000, 7)));
    assert_eq!(bin(Div, d(1, 0), d(25, 2)), Ok(d(40_000, 4)));
    // Past the i128 quotient budget exact wide division returns out-of-range (WrongValue).
    let over = bin(Div, Value::Decimal(i128::MAX, 0), d(1, 38)).unwrap_err();
    assert_eq!(over.code, ErrorCode::WrongValue);
}

// The column width is enforced after rounding, so a value that fits
// before rescaling but crosses the precision edge afterwards is loud.
#[test]
fn coerce_decimal_precision_bounds() {
    let dec5 = SqlType::Decimal {
        precision: 5,
        scale: 2,
    };
    assert_eq!(coerce(Value::Int(999), dec5), Ok(Value::Decimal(99900, 2)));
    let over = |v| {
        let e = coerce(v, dec5).unwrap_err();
        (e.code, e.msg.contains("Out of range"))
    };
    assert_eq!(over(Value::Int(1000)), (ErrorCode::WrongValue, true));
    assert_eq!(over(Value::Int(-1000)), (ErrorCode::WrongValue, true));
    // 999.995 rounds up to 1000.00: six digits, past the edge.
    assert_eq!(
        over(Value::Decimal(999_995, 3)),
        (ErrorCode::WrongValue, true)
    );
    // Doubles go through the shortest round-trip text, which avoids the
    // classic 2.675 -> 2.67 f64 artifact.
    let dec2 = SqlType::Decimal {
        precision: 18,
        scale: 2,
    };
    assert_eq!(
        coerce(Value::Double(2.675), dec2),
        Ok(Value::Decimal(268, 2))
    );
}

#[test]
fn coerce_vector_literals_and_dimension_gate() {
    let v3 = SqlType::Vector { dim: 3 };
    // The '[e,e,...]' literal spelling parses (whitespace tolerated).
    assert_eq!(
        coerce(Value::Str("[1, 2.5, -3]".into()), v3),
        Ok(Value::Vector(vec![1.0, 2.5, -3.0]))
    );
    // A Vector value passes through when the dimension matches.
    assert_eq!(
        coerce(Value::Vector(vec![0.0, 1.0, 2.0]), v3),
        Ok(Value::Vector(vec![0.0, 1.0, 2.0]))
    );
    // Dimension mismatches and unparsable domains are WrongValue.
    let dim = |v| {
        let e = coerce(v, v3).unwrap_err();
        (e.code, e.msg.clone())
    };
    let (c, m) = dim(Value::Str("[1,2]".into()));
    assert_eq!(c, ErrorCode::WrongValue);
    assert!(m.contains("2 dimensions"), "{m}");
    let (c, _) = dim(Value::Vector(vec![1.0, 2.0]));
    assert_eq!(c, ErrorCode::WrongValue);
    let (c, _) = dim(Value::Str("nope".into()));
    assert_eq!(c, ErrorCode::WrongValue);
    let (c, _) = dim(Value::Int(3));
    assert_eq!(c, ErrorCode::WrongValueCount);
}

#[test]
fn vector_comparisons_equal_only() {
    use crate::sql::parse::ast::BinOp::*;
    let a = Value::Vector(vec![1.0, 2.0]);
    let b = Value::Vector(vec![1.0, 2.0]);
    let c = Value::Vector(vec![9.0, 9.0]);
    // Equality (both directions) and the string-literal domain.
    let bin = |op: BinOp, l: Value, r: Value| {
        eval(
            &Expr::BinaryOp {
                left: Box::new(Expr::Lit(l)),
                op,
                right: Box::new(Expr::Lit(r)),
            },
            &Scope,
            &[],
        )
    };
    assert_eq!(bin(Eq, a.clone(), b.clone()), Ok(Value::Bool(true)));
    assert_eq!(bin(NotEq, a.clone(), c.clone()), Ok(Value::Bool(true)));
    assert_eq!(bin(Eq, a.clone(), c.clone()), Ok(Value::Bool(false)));
    assert_eq!(
        bin(Eq, a.clone(), Value::Str("[1, 2]".into())),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        bin(Eq, Value::Str("[1, 2]".into()), a.clone()),
        Ok(Value::Bool(true))
    );
    // NULL stays three-valued.
    assert_eq!(bin(Eq, a.clone(), Value::Null), Ok(Value::Null));
    // Ranges refuse between DIFFERENT vectors: no order exists to
    // answer with. (An equal pair is Ordering::Equal, so the range
    // operators answer false rather than erroring.)
    for op in [Lt, LtEq, Gt, GtEq] {
        let e = bin(op, a.clone(), c.clone()).unwrap_err();
        assert_eq!(e.code, ErrorCode::NotSupported);
        assert!(e.msg.contains("cannot compare"), "{e}");
    }
    assert_eq!(bin(Lt, a.clone(), b.clone()), Ok(Value::Bool(false)));
    // A malformed literal on the right side is a wrong value.
    let e = bin(Eq, a, Value::Str("[1,".into())).unwrap_err();
    assert_eq!(e.code, ErrorCode::WrongValue);
    // Cross-domain comparisons refuse.
    let e = cmp_values(&Value::Vector(vec![1.0]), &Value::Int(1)).unwrap_err();
    assert!(e.msg.contains("cannot compare"), "{e}");
}

#[test]
fn cmp_datetime_and_date_preserves_operand_order() {
    use std::cmp::Ordering;
    let d = Value::Date(1); // 1970-01-02 00:00:00
    let dt_later = Value::DateTime(crate::sql::temporal::MICROS_PER_DAY + 1_000_000);
    let dt_same = Value::DateTime(crate::sql::temporal::MICROS_PER_DAY);
    assert_eq!(cmp_values(&d, &dt_later).unwrap(), Ordering::Less);
    assert_eq!(cmp_values(&dt_later, &d).unwrap(), Ordering::Greater);
    assert_eq!(cmp_values(&dt_same, &d).unwrap(), Ordering::Equal);
    assert_eq!(cmp_values(&d, &dt_same).unwrap(), Ordering::Equal);
}

#[test]
fn like_propagates_null_operands() {
    let scope = SingleTableScope { columns: &[] };
    for (lhs, rhs, neg) in [
        (Value::Null, Value::Str("%a%".into()), false),
        (Value::Str("abc".into()), Value::Null, false),
        (Value::Null, Value::Str("%a%".into()), true),
    ] {
        let e = Expr::Like {
            expr: Box::new(Expr::Lit(lhs)),
            pattern: Box::new(Expr::Lit(rhs)),
            negated: neg,
        };
        assert_eq!(eval(&e, &scope, &[]).unwrap(), Value::Null);
    }
}

#[test]
fn deeply_nested_expr_returns_error_instead_of_stack_overflow() {
    let scope = SingleTableScope { columns: &[] };
    let mut e = Expr::Lit(Value::Int(1));
    for _ in 0..300 {
        e = Expr::Neg(Box::new(e));
    }
    let err = eval(&e, &scope, &[]).unwrap_err();
    assert!(err.msg.contains("nesting depth"), "{err}");
}
