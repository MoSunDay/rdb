//! Fixed-width 384-bit unsigned integer arithmetic (`U384`) for exact wide
//! decimal division and IEEE-754 decimal/f64 cross-multiplication.

use std::cmp::Ordering;

/// Little-endian 384-bit unsigned integer (`[u64; 6]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct U384([u64; 6]);

impl U384 {
    pub(super) fn from_u128(v: u128) -> Self {
        Self([v as u64, (v >> 64) as u64, 0, 0, 0, 0])
    }

    pub(super) fn to_u128(self) -> Option<u128> {
        if self.0[2..].iter().all(|&w| w == 0) {
            Some(u128::from(self.0[0]) | (u128::from(self.0[1]) << 64))
        } else {
            None
        }
    }

    pub(super) fn cmp_u384(&self, other: &Self) -> Ordering {
        for i in (0..6).rev() {
            match self.0[i].cmp(&other.0[i]) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        Ordering::Equal
    }

    pub(super) fn add_u64(self, rhs: u64) -> Option<Self> {
        let mut out = self.0;
        let mut carry = u128::from(rhs);
        for limb in &mut out {
            let sum = u128::from(*limb) + carry;
            *limb = sum as u64;
            carry = sum >> 64;
            if carry == 0 {
                break;
            }
        }
        (carry == 0).then_some(Self(out))
    }

    pub(super) fn mul_u64(self, rhs: u64) -> Option<Self> {
        let mut out = [0u64; 6];
        let mut carry = 0u128;
        for i in 0..6 {
            let prod = u128::from(self.0[i]) * u128::from(rhs) + carry;
            out[i] = prod as u64;
            carry = prod >> 64;
        }
        (carry == 0).then_some(Self(out))
    }

    pub(super) fn mul_pow10(mut self, mut exp: u32) -> Option<Self> {
        const TEN_19: u64 = 10_000_000_000_000_000_000;
        while exp >= 19 {
            self = self.mul_u64(TEN_19)?;
            exp -= 19;
        }
        if exp > 0 {
            self = self.mul_u64(10u64.pow(exp))?;
        }
        Some(self)
    }

    pub(super) fn mul_pow5(mut self, mut exp: u32) -> Option<Self> {
        const FIVE_27: u64 = 7_450_580_596_923_828_125;
        while exp >= 27 {
            self = self.mul_u64(FIVE_27)?;
            exp -= 27;
        }
        if exp > 0 {
            self = self.mul_u64(5u64.pow(exp))?;
        }
        Some(self)
    }

    pub(super) fn shl(self, bits: u32) -> Option<Self> {
        if bits == 0 {
            return Some(self);
        }
        if bits >= 384 {
            return self.0.iter().all(|&w| w == 0).then_some(Self([0; 6]));
        }
        let ws = (bits / 64) as usize;
        let bs = bits % 64;
        if self.0[(6 - ws)..].iter().any(|&w| w != 0) {
            return None;
        }
        if bs > 0 && (self.0[5 - ws] >> (64 - bs)) != 0 {
            return None;
        }
        let mut out = [0u64; 6];
        for i in (ws..6).rev() {
            let mut v = self.0[i - ws] << bs;
            if bs > 0 && i > ws {
                v |= self.0[i - ws - 1] >> (64 - bs);
            }
            out[i] = v;
        }
        Some(Self(out))
    }

    pub(super) fn div_rem_u128(self, divisor: u128) -> (Self, u128) {
        debug_assert!(divisor != 0);
        let mut q = [0u64; 6];
        let mut rem = 0u128;
        for limb_idx in (0..6).rev() {
            let word = self.0[limb_idx];
            if word == 0 && rem == 0 {
                continue;
            }
            let mut q_word = 0u64;
            for bit in (0..64).rev() {
                let overflow = (rem >> 127) != 0;
                rem = (rem << 1) | u128::from((word >> bit) & 1);
                if overflow || rem >= divisor {
                    rem = rem.wrapping_sub(divisor);
                    q_word |= 1u64 << bit;
                }
            }
            q[limb_idx] = q_word;
        }
        (Self(q), rem)
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::super::expr_decimal::{
        cmp_decimal_decimal, cmp_decimal_f64, cmp_decimal_int, div_decimal,
    };
    use crate::sql::parse::error::ErrorCode;
    use crate::sql::storage::schema::Value;

    #[test]
    fn div_rounds_away_from_zero_by_exact_quotient_sign() {
        assert_eq!(div_decimal(-1, 15000, 5, 0), Ok(Value::Decimal(-1, 9)));
        assert_eq!(div_decimal(1, 15000, 5, 0), Ok(Value::Decimal(1, 9)));
        assert_eq!(div_decimal(1, -15000, 5, 0), Ok(Value::Decimal(-1, 9)));
        assert_eq!(div_decimal(-1, -15000, 5, 0), Ok(Value::Decimal(1, 9)));
    }

    #[test]
    fn div_rounds_exact_ties_away_from_zero() {
        assert_eq!(div_decimal(-5, 20000, 0, 0), Ok(Value::Decimal(-3, 4)));
        assert_eq!(div_decimal(5, 20000, 0, 0), Ok(Value::Decimal(3, 4)));
    }

    #[test]
    fn wide_div_keeps_exact_precision_and_errors_only_on_real_overflow() {
        // |ma| * 10^4 overflows i128 (9007199254740993e20 * 1e4 = ~9e39 > i128::MAX),
        // yet the exact quotient fits i128 with zero f64 loss past 2^53.
        let big = 9_007_199_254_740_993i128 * 10i128.pow(20);
        let div = 10i128.pow(20);
        assert_eq!(
            div_decimal(big, div, 0, 0),
            Ok(Value::Decimal(90_071_992_547_409_930_000, 4))
        );
        // Wide divisor scale (1e33 / 2e5 * 1e5 -> 1e33 / 2.00000 = 5e32.0000).
        let a = 10i128.pow(33);
        let b = 2 * 10i128.pow(5);
        assert_eq!(
            div_decimal(a, b, 0, 5),
            Ok(Value::Decimal(5 * 10i128.pow(36), 4))
        );
        // Half-away tie on wide path (negative and positive).
        let p35 = 10i128.pow(35);
        assert_eq!(
            div_decimal(p35 + 5, 100_000, 0, 0),
            Ok(Value::Decimal(10i128.pow(34) + 1, 4))
        );
        assert_eq!(
            div_decimal(-(p35 + 5), 100_000, 0, 0),
            Ok(Value::Decimal(-(10i128.pow(34) + 1), 4))
        );
        // Genuine overflow: 1e33 / 1e-5 = 1e38 at scale 4 -> 1e42 > i128::MAX -> 1264 WrongValue.
        let err = div_decimal(10i128.pow(33), 1, 0, 5).unwrap_err();
        assert_eq!(err.code, ErrorCode::WrongValue);
    }

    #[test]
    fn exact_decimal_vs_f64_and_int_and_decimal_extremes() {
        use Ordering::*;
        // Beyond 2^53: 9007199254740993.00 > 9007199254740992.0 (f64 coarsening previously returned Equal!).
        assert_eq!(
            cmp_decimal_f64(900_719_925_474_099_300, 2, 9_007_199_254_740_992.0),
            Some(Greater)
        );
        assert_eq!(
            cmp_decimal_f64(900_719_925_474_099_300, 2, 9_007_199_254_740_994.0),
            Some(Less)
        );
        assert_eq!(
            cmp_decimal_f64(-900_719_925_474_099_300, 2, -9_007_199_254_740_992.0),
            Some(Less)
        );
        assert_eq!(cmp_decimal_f64(0, 6, -0.0), Some(Equal));
        assert_eq!(cmp_decimal_f64(1, 0, f64::INFINITY), Some(Less));
        assert_eq!(cmp_decimal_f64(1, 0, f64::NEG_INFINITY), Some(Greater));
        assert_eq!(cmp_decimal_f64(1, 0, f64::NAN), None);
        assert_eq!(
            cmp_decimal_f64(1, 38, f64::MIN_POSITIVE / 2.0),
            Some(Greater)
        );
        assert_eq!(cmp_decimal_f64(i128::MAX, 0, f64::MAX), Some(Less));

        // Decimal vs Int extremes at scale 38 (zero overflow).
        assert_eq!(cmp_decimal_int(i128::MAX, 38, i64::MAX), Less);
        assert_eq!(cmp_decimal_int(i128::MAX, 38, i64::MIN), Greater);
        assert_eq!(cmp_decimal_int(i128::MIN, 38, i64::MIN), Greater);
        assert_eq!(cmp_decimal_int(10i128.pow(38), 38, 1), Equal);
        assert_eq!(cmp_decimal_int(-10i128.pow(38), 38, -1), Equal);
        assert_eq!(cmp_decimal_int(i128::from(i64::MIN), 0, i64::MIN), Equal);

        // Decimal vs Decimal extreme cross-scale (zero overflow).
        assert_eq!(cmp_decimal_decimal(i128::MAX - 5, 0, 0, 38), Greater);
        assert_eq!(cmp_decimal_decimal(1, 0, 10i128.pow(38), 38), Equal);
        assert_eq!(cmp_decimal_decimal(1, 0, 10i128.pow(38) - 1, 38), Greater);
    }
}
