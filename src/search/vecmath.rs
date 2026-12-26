//! Shared vector math (pure functions) + contiguous `f32`/`inv_norm` `VectorMatrix`
//! cache layout for SIMD kNN and `VSIM` (`17-4`).

use super::vecmath_simd;

pub type VectorSetRow = (Vec<u8>, Vec<f64>, Option<Vec<u8>>);

/// Contiguous row-major `f32` vector storage with precomputed `inv_norms` for
/// cache-friendly SIMD AVX2+FMA / NEON scans (zero per-row pointer chasing).
#[derive(Debug, Clone)]
pub struct VectorMatrix {
    pub dim: usize,
    pub docids: Vec<Vec<u8>>,
    pub data_f32: Vec<f32>,
    pub inv_norms: Vec<f32>,
    pub attrs: Vec<Option<Vec<u8>>>,
}

impl VectorMatrix {
    pub fn from_doc_vectors(dim: usize, rows: Vec<(Vec<u8>, Vec<f64>)>) -> Self {
        let n = rows.len();
        let mut docids = Vec::with_capacity(n);
        let mut data_f32 = Vec::with_capacity(n * dim);
        let mut inv_norms = Vec::with_capacity(n);
        for (id, vec) in rows {
            if vec.len() != dim {
                continue;
            }
            let start = data_f32.len();
            data_f32.extend(vec.iter().map(|&x| x as f32));
            inv_norms.push(vecmath_simd::inv_norm_f32(&data_f32[start..start + dim]));
            docids.push(id);
        }
        Self { dim, docids, data_f32, inv_norms, attrs: Vec::new() }
    }

    pub fn from_vectorset_rows(dim: usize, rows: Vec<VectorSetRow>) -> Self {
        let n = rows.len();
        let mut docids = Vec::with_capacity(n);
        let mut data_f32 = Vec::with_capacity(n * dim);
        let mut inv_norms = Vec::with_capacity(n);
        let mut attrs = Vec::with_capacity(n);
        for (id, vec, attr) in rows {
            if vec.len() != dim {
                continue;
            }
            let start = data_f32.len();
            data_f32.extend(vec.iter().map(|&x| x as f32));
            inv_norms.push(vecmath_simd::inv_norm_f32(&data_f32[start..start + dim]));
            docids.push(id);
            attrs.push(attr);
        }
        Self { dim, docids, data_f32, inv_norms, attrs }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.docids.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.docids.is_empty()
    }
}

/// Dot product; vectors of unequal length contribute only to the
/// shorter length (callers always pass equal lengths).
#[inline]
pub fn dot(a: &[f64], b: &[f64]) -> f64 {
    vecmath_simd::dot_f64(a, b)
}

#[inline]
pub fn l2_sq(a: &[f64], b: &[f64]) -> f64 {
    vecmath_simd::l2_sq_f64(a, b)
}

#[inline]
pub fn l2(a: &[f64], b: &[f64]) -> f64 {
    vecmath_simd::l2_sq_f64(a, b).sqrt()
}

#[inline]
pub fn norm(a: &[f64]) -> f64 {
    vecmath_simd::norm_f64(a)
}

/// Cosine similarity; a zero vector has no direction, so any pair
/// touching one scores 0 (-> VSIM's (cos+1)/2 = 0.5).
#[inline]
pub fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let (na, nb) = (norm(a), norm(b));
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    (dot(a, b) / (na * nb)).clamp(-1.0, 1.0)
}


use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

#[derive(Clone, Copy)]
struct SimdTask {
    kind: u8, // 0 = l2_sq, 1 = cosine
    mat: usize,
    inv: usize,
    query: usize,
    out: usize,
    dim: usize,
    n_rows: usize,
    q_inv: f32,
}

struct PoolState {
    gen: u64,
    task: Option<SimdTask>,
    remaining: usize,
}

struct SimdPool {
    n_workers: usize,
    lock: Mutex<PoolState>,
    cv_work: Condvar,
    cv_done: Condvar,
    busy: AtomicUsize,
}

fn simd_pool() -> &'static SimdPool {
    static POOL: OnceLock<SimdPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n_workers = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 6);
        let pool = SimdPool {
            n_workers,
            lock: Mutex::new(PoolState { gen: 0, task: None, remaining: 0 }),
            cv_work: Condvar::new(),
            cv_done: Condvar::new(),
            busy: AtomicUsize::new(0),
        };
        // Safety: OnceLock gives 'static lifetime to the leaked/boxed state via static ref below.
        pool
    })
}

fn ensure_pool_started() -> &'static SimdPool {
    static STARTED: OnceLock<()> = OnceLock::new();
    let pool = simd_pool();
    STARTED.get_or_init(|| {
        for wid in 0..pool.n_workers {
            let _ = std::thread::Builder::new()
                .name(format!("rdb-simd-{wid}"))
                .spawn(move || {
                    let p = simd_pool();
                    let mut seen_gen = 0u64;
                    loop {
                        let task = {
                            let mut g = p
                                .lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            while g.gen == seen_gen {
                                g = p
                                    .cv_work
                                    .wait(g)
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                            }
                            seen_gen = g.gen;
                            let Some(t) = g.task else {
                                continue;
                            };
                            t
                        };
                        exec_worker_slice(task, wid, p.n_workers + 1);
                        let mut g = p
                            .lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        g.remaining -= 1;
                        if g.remaining == 0 {
                            p.cv_done.notify_one();
                        }
                    }
                });
        }
    });
    pool
}

fn exec_worker_slice(t: SimdTask, tid: usize, total_parts: usize) {
    let chunk = t.n_rows.div_ceil(total_parts);
    let r0 = tid * chunk;
    if r0 >= t.n_rows {
        return;
    }
    let cnt = chunk.min(t.n_rows - r0);
    unsafe {
        let mat = std::slice::from_raw_parts((t.mat as *const f32).add(r0 * t.dim), cnt * t.dim);
        let query = std::slice::from_raw_parts(t.query as *const f32, t.dim);
        let out = std::slice::from_raw_parts_mut((t.out as *mut f32).add(r0), cnt);
        if t.kind == 0 {
            vecmath_simd::batch_l2_sq_f32_slice(mat, t.dim, query, out);
        } else {
            let inv = std::slice::from_raw_parts((t.inv as *const f32).add(r0), cnt);
            vecmath_simd::batch_cosine_f32_slice(mat, inv, t.dim, query, t.q_inv, out);
        }
    }
}

fn dispatch_par(task: SimdTask) {
    let p = ensure_pool_started();
    // If another concurrent query is using the pool, run locally without contending.
    if p.busy.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
        exec_worker_slice(task, 0, 1);
        return;
    }
    {
        let mut g = p
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.task = Some(task);
        g.remaining = p.n_workers;
        g.gen = g.gen.wrapping_add(1);
        p.cv_work.notify_all();
    }
    // Caller thread computes the last slice itself while workers run.
    exec_worker_slice(task, p.n_workers, p.n_workers + 1);
    {
        let mut g = p
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while g.remaining > 0 {
            g = p
                .cv_done
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
    p.busy.store(0, Ordering::Release);
}

pub(crate) fn run_par_l2_f32(matrix: &[f32], dim: usize, query: &[f32], out: &mut [f32]) {
    dispatch_par(SimdTask {
        kind: 0,
        mat: matrix.as_ptr() as usize,
        inv: 0,
        query: query.as_ptr() as usize,
        out: out.as_mut_ptr() as usize,
        dim,
        n_rows: out.len(),
        q_inv: 0.0,
    });
}

pub(crate) fn run_par_cos_f32(
    matrix: &[f32], inv_norms: &[f32], dim: usize, query: &[f32], q_inv: f32, out: &mut [f32],
) {
    dispatch_par(SimdTask {
        kind: 1,
        mat: matrix.as_ptr() as usize,
        inv: inv_norms.as_ptr() as usize,
        query: query.as_ptr() as usize,
        out: out.as_mut_ptr() as usize,
        dim,
        n_rows: out.len(),
        q_inv,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::vecmath_simd::*;

    #[test]
    fn cosine_reference_points() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-12);
        assert!((cosine(&[1.0, 0.0], &[0.0, 1.0]) - 0.0).abs() < 1e-12);
        assert!((cosine(&[1.0, 0.0], &[-1.0, 0.0]) + 1.0).abs() < 1e-12);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 0.0]), 0.0);
    }

    #[test]
    fn l2_reference_points() {
        assert!((l2(&[0.0, 0.0], &[3.0, 4.0]) - 5.0).abs() < 1e-12);
        assert_eq!(l2(&[1.0], &[1.0]), 0.0);
    }

    #[test]
    fn simd_matches_scalar_across_dims_f32_and_f64() {
        for dim in [0usize, 1, 2, 3, 7, 8, 15, 16, 31, 32, 33, 127, 768, 1536] {
            let a32: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.0137).sin()).collect();
            let b32: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.0211 + 0.5).cos()).collect();
            let a64: Vec<f64> = (0..dim).map(|i| ((i as f64) * 0.0137).sin()).collect();
            let b64: Vec<f64> = (0..dim).map(|i| ((i as f64) * 0.0211 + 0.5).cos()).collect();

            let d32_s = dot_f32_scalar(&a32, &b32);
            let d32_v = dot_f32(&a32, &b32);
            assert!((d32_v - d32_s).abs() <= 1e-5 * d32_s.abs().max(1.0), "dot_f32 dim={dim}");

            let l32_s = l2_sq_f32_scalar(&a32, &b32);
            let l32_v = l2_sq_f32(&a32, &b32);
            assert!((l32_v - l32_s).abs() <= 1e-5 * l32_s.abs().max(1.0), "l2_sq_f32 dim={dim}");

            let cos32 = cosine_with_norm_f32(&a32, inv_norm_f32(&a32), &b32, inv_norm_f32(&b32));
            let cos32_s = if dim == 0 {
                0.0
            } else {
                let na = dot_f32_scalar(&a32, &a32).sqrt();
                let nb = dot_f32_scalar(&b32, &b32).sqrt();
                if na == 0.0 || nb == 0.0 { 0.0 } else { (d32_s / (na * nb)).clamp(-1.0, 1.0) }
            };
            assert!((cos32 - cos32_s).abs() <= 1e-5, "cos_f32 dim={dim}: {cos32} vs {cos32_s}");

            let d64_s = dot_f64_scalar(&a64, &b64);
            let d64_v = dot_f64(&a64, &b64);
            assert!((d64_v - d64_s).abs() <= 1e-12 * d64_s.abs().max(1.0), "dot_f64 dim={dim}");

            let l64_s = l2_sq_f64_scalar(&a64, &b64);
            let l64_v = l2_sq_f64(&a64, &b64);
            assert!((l64_v - l64_s).abs() <= 1e-12 * l64_s.abs().max(1.0), "l2_sq_f64 dim={dim}");
        }
    }

    #[test]
    fn batch_kernels_match_single_row_and_handle_zero_norm() {
        let dim = 37;
        let n = 5;
        let mut mat = vec![0.0f32; n * dim];
        let mut invs = vec![0.0f32; n];
        for r in 0..n {
            if r != 2 {
                for c in 0..dim {
                    mat[r * dim + c] = ((r * 13 + c) as f32 * 0.07).cos();
                }
                invs[r] = inv_norm_f32(&mat[r * dim..(r + 1) * dim]);
            }
        }
        let q: Vec<f32> = (0..dim).map(|c| (c as f32 * 0.11).sin()).collect();
        let q_inv = inv_norm_f32(&q);
        let mut out_l2 = vec![0.0f32; n];
        let mut out_cos = vec![0.0f32; n];
        batch_l2_sq_f32(&mat, dim, &q, &mut out_l2);
        batch_cosine_f32(&mat, &invs, dim, &q, q_inv, &mut out_cos);
        for r in 0..n {
            let row = &mat[r * dim..(r + 1) * dim];
            assert!((out_l2[r] - l2_sq_f32(row, &q)).abs() <= 1e-6);
            assert!((out_cos[r] - cosine_with_norm_f32(row, invs[r], &q, q_inv)).abs() <= 1e-6);
        }
        assert_eq!(out_cos[2], 0.0);
    }
}
