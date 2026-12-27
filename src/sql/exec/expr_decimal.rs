//! Decimal (fixed-point i128) arithmetic, exact comparison, and scaling helpers.
//!
//! `Value::Decimal` stores `mantissa * 10^-scale`; everything here is
//! exact integer math (using an internal 384-bit unsigned integer where
//! intermediate scaling exceeds `i128`) that errors on overflow instead
//! of silently coarsening to `f64`.

use std::cmp::Ordering;

use super::expr_decimal_wide::U384;

use crate::sql::parse::ast::BinOp;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{format_decimal, Value, MAX_DECIMAL_SCALE};

/// Exact fixed-point arithmetic for Decimal (and Int) operands. Ints
/// enter as scale-0 decimals; Add/Sub/Mod align to the coarser scale,
/// Mul multiplies mantissae and adds scales; Div ([`div_decimal`])
/// carries the dividend's scale + 4 and rounds half away from zero.
/// Division by zero is NULL, like the int path.
pub(super) fn arith_decimal(op: &BinOp, l: &Value, r: &Value) -> SqlResult<Value> {
    use BinOp::*;
    let (ma, sa) = match l {
        Value::Decimal(m, s) => (*m, *s),
        Value::Int(i) => (i128::from(*i), 0),
        other => {
            return Err(SqlError::new(
                ErrorCode::NotSupported,
                format!("arithmetic on {other:?} and {r:?}"),
            ))
        }
    };
    let (mb, sb) = match r {
        Value::Decimal(m, s) => (*m, *s),
        Value::Int(i) => (i128::from(*i), 0),
        other => {
            return Err(SqlError::new(
                ErrorCode::NotSupported,
                format!("arithmetic on {l:?} and {other:?}"),
            ))
        }
    };
    let overflow = || {
        SqlError::new(
            ErrorCode::NotSupported,
            format!("decimal arithmetic overflow: {l:?} {op:?} {r:?}"),
        )
    };
    let align = |m: i128, s: u8, to: u8| rescale_decimal(m, s, to).map_err(|_| overflow());
    Ok(match op {
        Add => {
            let s = sa.max(sb);
            Value::Decimal(
                align(ma, sa, s)?
                    .checked_add(align(mb, sb, s)?)
                    .ok_or_else(overflow)?,
                s,
            )
        }
        Sub => {
            let s = sa.max(sb);
            Value::Decimal(
                align(ma, sa, s)?
                    .checked_sub(align(mb, sb, s)?)
                    .ok_or_else(overflow)?,
                s,
            )
        }
        Mul => {
            let s = sa + sb;
            if s > MAX_DECIMAL_SCALE {
                return Err(overflow());
            }
            Value::Decimal(ma.checked_mul(mb).ok_or_else(overflow)?, s)
        }
        Div => {
            if mb == 0 {
                return Ok(Value::Null);
            }
            div_decimal(ma, mb, sa, sb)?
        }
        Mod => {
            if mb == 0 {
                return Ok(Value::Null);
            }
            let s = sa.max(sb);
            Value::Decimal(
                align(ma, sa, s)?
                    .checked_rem(align(mb, sb, s)?)
                    .ok_or_else(overflow)?,
                s,
            )
        }
        _ => unreachable!("arith guards the operator set"),
    })
}

/// `10^scale` for a decimal scale (1..=10^38, always inside i128).
pub(super) fn pow10(scale: u8) -> i128 {
    debug_assert!(scale <= MAX_DECIMAL_SCALE);
    10i128.pow(u32::from(scale))
}

fn pow10_u128(scale: u8) -> u128 {
    debug_assert!(scale <= MAX_DECIMAL_SCALE);
    10u128.pow(u32::from(scale))
}

/// Exact zero-overflow comparison of two `Value::Decimal` numbers across
/// arbitrary scales `0..=38` using integer/fraction quotient-remainder split.
pub(super) fn cmp_decimal_decimal(a: i128, sa: u8, b: i128, sb: u8) -> Ordering {
    if sa == sb {
        return a.cmp(&b);
    }
    match (a.cmp(&0), b.cmp(&0)) {
        (Ordering::Equal, Ordering::Equal) => return Ordering::Equal,
        (Ordering::Less, Ordering::Equal | Ordering::Greater)
        | (Ordering::Equal, Ordering::Greater) => return Ordering::Less,
        (Ordering::Greater, Ordering::Equal | Ordering::Less)
        | (Ordering::Equal, Ordering::Less) => return Ordering::Greater,
        _ => {}
    }
    let pa = pow10_u128(sa);
    let pb = pow10_u128(sb);
    let (ua, ub) = (a.unsigned_abs(), b.unsigned_abs());
    let (ia, ra) = (ua / pa, ua % pa);
    let (ib, rb) = (ub / pb, ub % pb);
    let mag_ord = ia.cmp(&ib).then_with(|| {
        // Both remainders satisfy ra < 10^sa and rb < 10^sb, so lifting
        // the smaller scale never exceeds 10^38 < u128::MAX.
        if sa <= sb {
            (ra * pow10_u128(sb - sa)).cmp(&rb)
        } else {
            ra.cmp(&(rb * pow10_u128(sa - sb)))
        }
    });
    if a < 0 {
        mag_ord.reverse()
    } else {
        mag_ord
    }
}

/// Exact zero-overflow comparison of `Decimal(a, sa)` against `Int(b)`,
/// including extreme `i64::MIN`/`i64::MAX` at `sa == 38`.
pub(super) fn cmp_decimal_int(a: i128, sa: u8, b: i64) -> Ordering {
    match (a.cmp(&0), b.cmp(&0)) {
        (Ordering::Equal, Ordering::Equal) => return Ordering::Equal,
        (Ordering::Less, Ordering::Equal | Ordering::Greater)
        | (Ordering::Equal, Ordering::Greater) => return Ordering::Less,
        (Ordering::Greater, Ordering::Equal | Ordering::Less)
        | (Ordering::Equal, Ordering::Less) => return Ordering::Greater,
        _ => {}
    }
    let p = pow10_u128(sa);
    let ua = a.unsigned_abs();
    let ub = u128::from(b.unsigned_abs());
    let (ia, ra) = (ua / p, ua % p);
    let mag_ord = ia.cmp(&ub).then_with(|| ra.cmp(&0));
    if a < 0 {
        mag_ord.reverse()
    } else {
        mag_ord
    }
}

/// Exact IEEE-754 comparison of `Decimal(m, scale)` against `f64`.
///
/// Decomposes finite `f` into its exact dyadic rational `sig * 2^exp` and
/// cross-multiplies in 384-bit exact integer arithmetic so values above `2^53`
/// never suffer false equality or order inversion. Returns `None` for `NaN`.
pub(super) fn cmp_decimal_f64(m: i128, scale: u8, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    if f == 0.0 {
        return Some(m.cmp(&0));
    }
    if f.is_infinite() {
        return Some(if f.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    if m == 0 {
        return Some(if f > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    if m < 0 && f > 0.0 {
        return Some(Ordering::Less);
    }
    if m > 0 && f < 0.0 {
        return Some(Ordering::Greater);
    }

    let mag_ord = cmp_pos_decimal_pos_f64(m.unsigned_abs(), scale, f.abs());
    Some(if m < 0 { mag_ord.reverse() } else { mag_ord })
}

fn cmp_pos_decimal_pos_f64(ua: u128, scale: u8, f_abs: f64) -> Ordering {
    let bits = f_abs.to_bits();
    let raw_exp = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (mut sig, mut exp) = if raw_exp == 0 {
        (frac, -1074i32)
    } else {
        ((1u64 << 52) | frac, raw_exp - 1023 - 52)
    };
    let tz = sig.trailing_zeros();
    sig >>= tz;
    exp += tz as i32;

    // Magnitude range short-circuits: 10^-38 > 2^-127 and ua / 10^s < 2^128.
    let sig_bits = 64 - sig.leading_zeros() as i32;
    if exp + sig_bits > 128 {
        return Ordering::Less;
    }
    if exp + sig_bits <= -127 {
        return Ordering::Greater;
    }

    // Exact cross-multiplication of ua / (5^s * 2^s) vs sig * 2^exp.
    // All products are strictly bounded below 2^309 < 2^384.
    let s = u32::from(scale);
    if exp >= 0 {
        let lhs = U384::from_u128(ua);
        let Some(rhs) = U384::from_u128(u128::from(sig))
            .mul_pow10(s)
            .and_then(|v| v.shl(exp as u32))
        else {
            return Ordering::Less;
        };
        lhs.cmp_u384(&rhs)
    } else {
        let k = (-exp) as u32;
        if k >= s {
            match (
                U384::from_u128(ua).shl(k - s),
                U384::from_u128(u128::from(sig)).mul_pow5(s),
            ) {
                (Some(lhs), Some(rhs)) => lhs.cmp_u384(&rhs),
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (None, None) => (ua as f64 / 10f64.powi(s as i32))
                    .total_cmp(&((sig as f64) * 2f64.powi(exp))),
            }
        } else {
            let lhs = U384::from_u128(ua);
            let Some(rhs) = U384::from_u128(u128::from(sig))
                .mul_pow5(s)
                .and_then(|v| v.shl(s - k))
            else {
                return Ordering::Less;
            };
            lhs.cmp_u384(&rhs)
        }
    }
}

/// Exact MySQL-style division: the quotient carries the dividend's
/// scale + 4 (`div_precision_increment`) and the remainder rounds half
/// away from zero. Uses an exact `U384` intermediate whenever
/// `|ma| * 10^(t - sa + sb)` overflows `i128`, returning MySQL 1264/1292
/// out-of-range (`WrongValue`) only when the final rounded quotient
/// exceeds `i128`.
pub(crate) fn div_decimal(ma: i128, mb: i128, sa: u8, sb: u8) -> SqlResult<Value> {
    debug_assert!(mb != 0);
    let t = (sa + 4).min(MAX_DECIMAL_SCALE);
    let lift = u32::from(t) - u32::from(sa) + u32::from(sb);
    let out_of_range = || {
        decimal_out_of_range(
            &format!("{} / {}", format_decimal(ma, sa), format_decimal(mb, sb)),
            t,
        )
    };

    // Fast path: pre-scaled dividend fits i128 directly.
    if let Some(p) = 10i128.checked_pow(lift) {
        if let Some(d) = ma.checked_mul(p) {
            if let (Some(q), Some(r)) = (d.checked_div(mb), d.checked_rem(mb)) {
                let negative = (d < 0) != (mb < 0);
                let rem_abs = r.unsigned_abs();
                let div_abs = mb.unsigned_abs();
                let bump = rem_abs != 0 && rem_abs >= div_abs - rem_abs;
                let q = if bump {
                    q.checked_add(if negative { -1 } else { 1 })
                } else {
                    Some(q)
                };
                return match q {
                    Some(q) => Ok(Value::Decimal(q, t)),
                    None => Err(out_of_range()),
                };
            }
        }
    }

    // Exact wide intermediate path (|ma| * 10^lift <= 2^127 * 10^42 < 2^268 < 2^384).
    let negative = (ma < 0) != (mb < 0);
    let div_abs = mb.unsigned_abs();
    let dividend = U384::from_u128(ma.unsigned_abs())
        .mul_pow10(lift)
        .ok_or_else(out_of_range)?;
    let (mut quot, rem) = dividend.div_rem_u128(div_abs);
    if rem != 0 && rem >= div_abs - rem {
        quot = quot.add_u64(1).ok_or_else(out_of_range)?;
    }
    let q_u128 = quot.to_u128().ok_or_else(out_of_range)?;
    let signed_q = if negative {
        if q_u128 == (1u128 << 127) {
            i128::MIN
        } else if q_u128 <= i128::MAX as u128 {
            -(q_u128 as i128)
        } else {
            return Err(out_of_range());
        }
    } else if q_u128 <= i128::MAX as u128 {
        q_u128 as i128
    } else {
        return Err(out_of_range());
    };
    Ok(Value::Decimal(signed_q, t))
}

/// Store shape for a DECIMAL(precision, scale) column: rescale to the
/// column scale (rounding half away from zero), then bound the
/// mantissa by the declared width -- |m| >= 10^precision means the
/// integer part needs more than precision-scale digits (MySQL 1264).
pub(super) fn fit_column(
    m: i128,
    from: u8,
    precision: u8,
    scale: u8,
    shown: &str,
) -> SqlResult<Value> {
    let m = rescale_decimal(m, from, scale)?;
    if m.unsigned_abs() >= pow10(precision) as u128 {
        return Err(decimal_out_of_range(shown, scale));
    }
    Ok(Value::Decimal(m, scale))
}

/// MySQL 1264-style out-of-range error for decimal coercions and arithmetic.
pub(super) fn decimal_out_of_range(text: &str, scale: u8) -> SqlError {
    SqlError::new(
        ErrorCode::WrongValue,
        format!("Out of range value for DECIMAL({scale}): '{text}'"),
    )
}

/// Approximate a decimal as f64 (mantissa / 10^scale) for explicit
/// DOUBLE casts and mixed-mode Double arithmetic.
pub(super) fn decimal_to_f64(m: i128, scale: u8) -> f64 {
    m as f64 / pow10(scale.min(38)) as f64
}

/// Re-scale a decimal mantissa from `from` to `to` digits behind the
/// point. Scaling up must stay inside i128; scaling down rounds half
/// away from zero (MySQL cast style). Errors on overflow.
pub(super) fn rescale_decimal(m: i128, from: u8, to: u8) -> SqlResult<i128> {
    match to.cmp(&from) {
        Ordering::Equal => Ok(m),
        Ordering::Greater => m
            .checked_mul(pow10(to - from))
            .ok_or_else(|| decimal_out_of_range(&format_decimal(m, from), to)),
        Ordering::Less => {
            let d = pow10(from - to);
            let q = m / d;
            let r = m % d;
            if r != 0 && r.unsigned_abs() * 2 >= d.unsigned_abs() {
                Ok(if m < 0 { q - 1 } else { q + 1 })
            } else {
                Ok(q)
            }
        }
    }
}

/// Maximum recursive expression evaluation depth before failing safely
/// instead of overflowing the worker thread stack.
const MAX_EXPR_EVAL_DEPTH: usize = 256;

thread_local! {
    static EVAL_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) struct EvalDepthGuard;
impl Drop for EvalDepthGuard {
    fn drop(&mut self) {
        EVAL_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

pub(super) fn enter_eval_depth() -> crate::sql::parse::error::SqlResult<EvalDepthGuard> {
    let depth = EVAL_DEPTH.with(|d| {
        let next = d.get() + 1;
        d.set(next);
        next
    });
    let guard = EvalDepthGuard;
    if depth > MAX_EXPR_EVAL_DEPTH {
        return Err(crate::sql::parse::error::SqlError::new(
            crate::sql::parse::error::ErrorCode::NotSupported,
            format!("expression nesting depth exceeds limit ({MAX_EXPR_EVAL_DEPTH})"),
        ));
    }
    Ok(guard)
}
