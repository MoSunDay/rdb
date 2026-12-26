//! AVX2 SIMD filter & vectorized aggregation kernels for automatic SQL HTAP (`19-4`).
//!
//! Pure-functional kernels operating over dense columnar arrays (`&[i64]`, `&[f64]`,
//! validity bytes `&[u8]`) with runtime `is_x86_feature_detected!("avx2")` dispatch
//! and exact portable scalar fallback.

use crate::sql::parse::ast::BinOp;

use super::{HtapCol, HtapPred, HtapTable};

/// Packed bitmask of surviving rows (1 bit per row, 64 rows per `u64` word).
pub(super) fn eval_predicates_mask(table: &HtapTable, preds: &[HtapPred]) -> Vec<u64> {
    let nrows = table.nrows;
    let words = nrows.div_ceil(64);
    let mut mask = vec![u64::MAX; words];
    let tail = nrows & 63;
    if tail != 0 && !mask.is_empty() {
        let last = mask.len() - 1;
        mask[last] = (1u64 << tail) - 1;
    }
    for pred in preds {
        apply_one_pred(table, pred, &mut mask);
    }
    mask
}

fn apply_one_pred(table: &HtapTable, pred: &HtapPred, mask: &mut [u64]) {
    match (&table.cols[pred.col_idx], pred) {
        (HtapCol::Int { vals, valid, .. }, HtapPred { op, rhs_int: Some(rhs), .. }) => {
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                // SAFETY: runtime AVX2 detection succeeded above.
                unsafe { apply_i64_pred_avx2(vals, valid, *op, *rhs, mask) };
                return;
            }
            apply_i64_pred_scalar(vals, valid, *op, *rhs, mask);
        }
        (HtapCol::Double { vals, valid }, HtapPred { op, rhs_f64: Some(rhs), .. }) => {
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                // SAFETY: runtime AVX2 detection succeeded above.
                unsafe { apply_f64_pred_avx2(vals, valid, *op, *rhs, mask) };
                return;
            }
            apply_f64_pred_scalar(vals, valid, *op, *rhs, mask);
        }
        (HtapCol::Int { vals, valid, .. }, HtapPred { op, rhs_f64: Some(rhs), .. }) => {
            for (wi, m) in mask.iter_mut().enumerate() {
                let mut cur = *m;
                if cur == 0 {
                    continue;
                }
                let base = wi * 64;
                let mut keep = 0u64;
                while cur != 0 {
                    let b = cur.trailing_zeros() as usize;
                    let i = base + b;
                    if valid[i] != 0 && cmp_f64(vals[i] as f64, *op, *rhs) {
                        keep |= 1u64 << b;
                    }
                    cur &= cur - 1;
                }
                *m = keep;
            }
        }
        _ => {
            mask.fill(0);
        }
    }
}

#[inline]
fn cmp_i64(a: i64, op: BinOp, b: i64) -> bool {
    match op {
        BinOp::Eq => a == b,
        BinOp::NotEq => a != b,
        BinOp::Lt => a < b,
        BinOp::LtEq => a <= b,
        BinOp::Gt => a > b,
        BinOp::GtEq => a >= b,
        _ => false,
    }
}

#[inline]
fn cmp_f64(a: f64, op: BinOp, b: f64) -> bool {
    match op {
        BinOp::Eq => a == b,
        BinOp::NotEq => a != b,
        BinOp::Lt => a < b,
        BinOp::LtEq => a <= b,
        BinOp::Gt => a > b,
        BinOp::GtEq => a >= b,
        _ => false,
    }
}

fn apply_i64_pred_scalar(vals: &[i64], valid: &[u8], op: BinOp, rhs: i64, mask: &mut [u64]) {
    for (wi, m) in mask.iter_mut().enumerate() {
        let mut cur = *m;
        if cur == 0 {
            continue;
        }
        let base = wi * 64;
        let mut keep = 0u64;
        while cur != 0 {
            let b = cur.trailing_zeros() as usize;
            let i = base + b;
            if valid[i] != 0 && cmp_i64(vals[i], op, rhs) {
                keep |= 1u64 << b;
            }
            cur &= cur - 1;
        }
        *m = keep;
    }
}

fn apply_f64_pred_scalar(vals: &[f64], valid: &[u8], op: BinOp, rhs: f64, mask: &mut [u64]) {
    for (wi, m) in mask.iter_mut().enumerate() {
        let mut cur = *m;
        if cur == 0 {
            continue;
        }
        let base = wi * 64;
        let mut keep = 0u64;
        while cur != 0 {
            let b = cur.trailing_zeros() as usize;
            let i = base + b;
            if valid[i] != 0 && cmp_f64(vals[i], op, rhs) {
                keep |= 1u64 << b;
            }
            cur &= cur - 1;
        }
        *m = keep;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn apply_i64_pred_avx2(vals: &[i64], valid: &[u8], op: BinOp, rhs: i64, mask: &mut [u64]) {
    use std::arch::x86_64::*;
    let n = vals.len();
    let vr = _mm256_set1_epi64x(rhs);
    let mut i = 0usize;
    while i + 4 <= n {
        let wi = i >> 6;
        if mask[wi] == 0 {
            i = (wi + 1) << 6;
            continue;
        }
        let v = _mm256_loadu_si256(vals.as_ptr().add(i) as *const __m256i);
        let cmp = match op {
            BinOp::Gt => _mm256_cmpgt_epi64(v, vr),
            BinOp::Lt => _mm256_cmpgt_epi64(vr, v),
            BinOp::Eq => _mm256_cmpeq_epi64(v, vr),
            BinOp::NotEq => _mm256_xor_si256(_mm256_cmpeq_epi64(v, vr), _mm256_set1_epi64x(-1)),
            BinOp::GtEq => _mm256_xor_si256(_mm256_cmpgt_epi64(vr, v), _mm256_set1_epi64x(-1)),
            BinOp::LtEq => _mm256_xor_si256(_mm256_cmpgt_epi64(v, vr), _mm256_set1_epi64x(-1)),
            _ => _mm256_setzero_si256(),
        };
        let mut bits = _mm256_movemask_pd(_mm256_castsi256_pd(cmp)) as u64;
        // Clear any NULL lane using validity bytes.
        let vmask = (u64::from(valid[i] != 0))
            | (u64::from(valid[i + 1] != 0) << 1)
            | (u64::from(valid[i + 2] != 0) << 2)
            | (u64::from(valid[i + 3] != 0) << 3);
        bits &= vmask;
        let shift = i & 63;
        mask[wi] &= !(0xFu64 << shift) | (bits << shift);
        i += 4;
    }
    while i < n {
        let wi = i >> 6;
        let shift = i & 63;
        if (mask[wi] & (1u64 << shift)) != 0 && (valid[i] == 0 || !cmp_i64(vals[i], op, rhs)) {
            mask[wi] &= !(1u64 << shift);
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn apply_f64_pred_avx2(vals: &[f64], valid: &[u8], op: BinOp, rhs: f64, mask: &mut [u64]) {
    use std::arch::x86_64::*;
    let n = vals.len();
    let vr = _mm256_set1_pd(rhs);
    let mut i = 0usize;
    while i + 4 <= n {
        let wi = i >> 6;
        if mask[wi] == 0 {
            i = (wi + 1) << 6;
            continue;
        }
        let v = _mm256_loadu_pd(vals.as_ptr().add(i));
        let cmp = match op {
            BinOp::Gt => _mm256_cmp_pd::<_CMP_GT_OQ>(v, vr),
            BinOp::GtEq => _mm256_cmp_pd::<_CMP_GE_OQ>(v, vr),
            BinOp::Lt => _mm256_cmp_pd::<_CMP_LT_OQ>(v, vr),
            BinOp::LtEq => _mm256_cmp_pd::<_CMP_LE_OQ>(v, vr),
            BinOp::Eq => _mm256_cmp_pd::<_CMP_EQ_OQ>(v, vr),
            BinOp::NotEq => _mm256_cmp_pd::<_CMP_NEQ_OQ>(v, vr),
            _ => _mm256_setzero_pd(),
        };
        let mut bits = _mm256_movemask_pd(cmp) as u64;
        let vmask = (u64::from(valid[i] != 0))
            | (u64::from(valid[i + 1] != 0) << 1)
            | (u64::from(valid[i + 2] != 0) << 2)
            | (u64::from(valid[i + 3] != 0) << 3);
        bits &= vmask;
        let shift = i & 63;
        mask[wi] &= !(0xFu64 << shift) | (bits << shift);
        i += 4;
    }
    while i < n {
        let wi = i >> 6;
        let shift = i & 63;
        if (mask[wi] & (1u64 << shift)) != 0 && (valid[i] == 0 || !cmp_f64(vals[i], op, rhs)) {
            mask[wi] &= !(1u64 << shift);
        }
        i += 1;
    }
}

