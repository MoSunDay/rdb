//! Cached GF(2^8) Cauchy generator and Gauss-Jordan decode-inverse matrices (`22-5`, `27-3`).
//!
//! Pure-Rust zero-FFI matrix construction and `(k, m, present_mask)` decode-inverse cache
//! so repeated stripes with the same failure pattern pay zero Gauss-Jordan inversion cost.

use std::sync::{Arc, OnceLock};

use dashmap::DashMap;

use super::erasure_simd::{gf_inv, gf_mul};
use super::types::{ExtentError, ExtentResult};

pub(crate) type MatrixArc = Arc<Vec<Vec<u8>>>;
type CauchyCache = DashMap<(u8, u8), MatrixArc>;
type InvCache = DashMap<(u8, u8, u64), MatrixArc>;

pub(crate) fn build_cauchy_matrix(k: usize, m: usize) -> Vec<Vec<u8>> {
    let mut mat = vec![vec![0u8; k]; k + m];
    for (r, row) in mat.iter_mut().take(k).enumerate() {
        row[r] = 1;
    }
    for r in 0..m {
        let xr = (k + r) as u8;
        for (c, cell) in mat[k + r].iter_mut().enumerate().take(k) {
            *cell = gf_inv(xr ^ (c as u8));
        }
    }
    mat
}

pub(crate) fn cached_cauchy_matrix(k: usize, m: usize) -> Arc<Vec<Vec<u8>>> {
    static CAUCHY_CACHE: OnceLock<CauchyCache> = OnceLock::new();
    let cache = CAUCHY_CACHE.get_or_init(DashMap::new);
    let key = (k as u8, m as u8);
    if let Some(hit) = cache.get(&key) {
        return Arc::clone(hit.value());
    }
    let mat = Arc::new(build_cauchy_matrix(k, m));
    let entry = cache.entry(key).or_insert_with(|| Arc::clone(&mat));
    Arc::clone(entry.value())
}

pub(crate) fn invert_matrix(mut a: Vec<Vec<u8>>) -> ExtentResult<Vec<Vec<u8>>> {
    let k = a.len();
    let mut inv = vec![vec![0u8; k]; k];
    for (i, row) in inv.iter_mut().enumerate() {
        row[i] = 1;
    }
    for col in 0..k {
        let pivot = (col..k)
            .find(|&r| a[r][col] != 0)
            .ok_or_else(|| ExtentError::Protocol("singular RS matrix".into()))?;
        if pivot != col {
            a.swap(col, pivot);
            inv.swap(col, pivot);
        }
        let scale = gf_inv(a[col][col]);
        if scale != 1 {
            for j in 0..k {
                a[col][j] = gf_mul(a[col][j], scale);
                inv[col][j] = gf_mul(inv[col][j], scale);
            }
        }
        for r in 0..k {
            if r == col {
                continue;
            }
            let factor = a[r][col];
            if factor != 0 {
                for j in 0..k {
                    a[r][j] ^= gf_mul(factor, a[col][j]);
                    inv[r][j] ^= gf_mul(factor, inv[col][j]);
                }
            }
        }
    }
    Ok(inv)
}

/// Cached `(k, m, present_mask)` decode inverse matrix (eliminates per-stripe Gauss-Jordan, `27-3`).
pub(crate) fn cached_decode_inverse(k: usize, m: usize, chosen: &[usize]) -> ExtentResult<Arc<Vec<Vec<u8>>>> {
    static INV_CACHE: OnceLock<InvCache> = OnceLock::new();
    let can_cache = k + m <= 64;
    let mask = if can_cache {
        chosen.iter().fold(0u64, |acc, &idx| acc | (1u64 << idx))
    } else {
        0
    };
    if can_cache {
        let cache = INV_CACHE.get_or_init(DashMap::new);
        let key = (k as u8, m as u8, mask);
        if let Some(hit) = cache.get(&key) {
            return Ok(Arc::clone(hit.value()));
        }
        let mat = cached_cauchy_matrix(k, m);
        let sub: Vec<Vec<u8>> = chosen.iter().map(|&r| mat[r].clone()).collect();
        let inv = Arc::new(invert_matrix(sub)?);
        if cache.len() < 4096 {
            cache.insert(key, Arc::clone(&inv));
        }
        return Ok(inv);
    }
    let mat = cached_cauchy_matrix(k, m);
    let sub: Vec<Vec<u8>> = chosen.iter().map(|&r| mat[r].clone()).collect();
    Ok(Arc::new(invert_matrix(sub)?))
}
