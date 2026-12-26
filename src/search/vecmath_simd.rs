//! Runtime-dispatched SIMD vector math (`x86_64` AVX2+FMA / SSE2, `aarch64` NEON,
//! scalar fallback) for 768d/1536d kNN, SPANN rerank, and `VSIM` (`17-4`).

#[inline]
pub fn active_simd_backend() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            return "avx2+fma";
        }
        if is_x86_feature_detected!("sse2") {
            return "sse2";
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        return "neon";
    }
    #[allow(unreachable_code)]
    "scalar"
}

#[inline]
pub fn dot_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(&x, &y)| x * y).sum()
}

#[inline]
pub fn l2_sq_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(&x, &y)| { let d = x - y; d * d }).sum()
}

#[inline]
pub fn dot_f64_scalar(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(&x, &y)| x * y).sum()
}

#[inline]
pub fn l2_sq_f64_scalar(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(&x, &y)| { let d = x - y; d * d }).sum()
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn hsum256_ps(v: __m256) -> f32 {
        let sum128 = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps(v, 1));
        let sums = _mm_add_ps(sum128, _mm_movehl_ps(sum128, sum128));
        _mm_cvtss_f32(_mm_add_ss(sums, _mm_shuffle_ps(sums, sums, 0x55)))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn hsum256_pd(v: __m256d) -> f64 {
        let sum128 = _mm_add_pd(_mm256_castpd256_pd128(v), _mm256_extractf128_pd(v, 1));
        _mm_cvtsd_f64(_mm_add_sd(sum128, _mm_unpackhi_pd(sum128, sum128)))
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
        let (n, pa, pb) = (a.len().min(b.len()), a.as_ptr(), b.as_ptr());
        let (mut s0, mut s1, mut s2, mut s3) =
            (_mm256_setzero_ps(), _mm256_setzero_ps(), _mm256_setzero_ps(), _mm256_setzero_ps());
        let mut i = 0usize;
        while i + 32 <= n {
            s0 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), s0);
            s1 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)), s1);
            s2 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)), s2);
            s3 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)), s3);
            i += 32;
        }
        let mut acc = _mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3));
        while i + 8 <= n {
            acc = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), acc);
            i += 8;
        }
        let mut sum = hsum256_ps(acc);
        while i < n { sum += *pa.add(i) * *pb.add(i); i += 1; }
        sum
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn l2_sq_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
        let (n, pa, pb) = (a.len().min(b.len()), a.as_ptr(), b.as_ptr());
        let (mut s0, mut s1, mut s2, mut s3) =
            (_mm256_setzero_ps(), _mm256_setzero_ps(), _mm256_setzero_ps(), _mm256_setzero_ps());
        let mut i = 0usize;
        while i + 32 <= n {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            let d1 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)));
            let d2 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)));
            let d3 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)));
            s0 = _mm256_fmadd_ps(d0, d0, s0);
            s1 = _mm256_fmadd_ps(d1, d1, s1);
            s2 = _mm256_fmadd_ps(d2, d2, s2);
            s3 = _mm256_fmadd_ps(d3, d3, s3);
            i += 32;
        }
        let mut acc = _mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3));
        while i + 8 <= n {
            let d = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            acc = _mm256_fmadd_ps(d, d, acc);
            i += 8;
        }
        let mut sum = hsum256_ps(acc);
        while i < n { let d = *pa.add(i) - *pb.add(i); sum += d * d; i += 1; }
        sum
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_f64_avx2(a: &[f64], b: &[f64]) -> f64 {
        let (n, pa, pb) = (a.len().min(b.len()), a.as_ptr(), b.as_ptr());
        let (mut s0, mut s1, mut s2, mut s3) =
            (_mm256_setzero_pd(), _mm256_setzero_pd(), _mm256_setzero_pd(), _mm256_setzero_pd());
        let mut i = 0usize;
        while i + 16 <= n {
            s0 = _mm256_fmadd_pd(_mm256_loadu_pd(pa.add(i)), _mm256_loadu_pd(pb.add(i)), s0);
            s1 = _mm256_fmadd_pd(_mm256_loadu_pd(pa.add(i + 4)), _mm256_loadu_pd(pb.add(i + 4)), s1);
            s2 = _mm256_fmadd_pd(_mm256_loadu_pd(pa.add(i + 8)), _mm256_loadu_pd(pb.add(i + 8)), s2);
            s3 = _mm256_fmadd_pd(_mm256_loadu_pd(pa.add(i + 12)), _mm256_loadu_pd(pb.add(i + 12)), s3);
            i += 16;
        }
        let mut acc = _mm256_add_pd(_mm256_add_pd(s0, s1), _mm256_add_pd(s2, s3));
        while i + 4 <= n {
            acc = _mm256_fmadd_pd(_mm256_loadu_pd(pa.add(i)), _mm256_loadu_pd(pb.add(i)), acc);
            i += 4;
        }
        let mut sum = hsum256_pd(acc);
        while i < n { sum += *pa.add(i) * *pb.add(i); i += 1; }
        sum
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn l2_sq_f64_avx2(a: &[f64], b: &[f64]) -> f64 {
        let (n, pa, pb) = (a.len().min(b.len()), a.as_ptr(), b.as_ptr());
        let (mut s0, mut s1, mut s2, mut s3) =
            (_mm256_setzero_pd(), _mm256_setzero_pd(), _mm256_setzero_pd(), _mm256_setzero_pd());
        let mut i = 0usize;
        while i + 16 <= n {
            let d0 = _mm256_sub_pd(_mm256_loadu_pd(pa.add(i)), _mm256_loadu_pd(pb.add(i)));
            let d1 = _mm256_sub_pd(_mm256_loadu_pd(pa.add(i + 4)), _mm256_loadu_pd(pb.add(i + 4)));
            let d2 = _mm256_sub_pd(_mm256_loadu_pd(pa.add(i + 8)), _mm256_loadu_pd(pb.add(i + 8)));
            let d3 = _mm256_sub_pd(_mm256_loadu_pd(pa.add(i + 12)), _mm256_loadu_pd(pb.add(i + 12)));
            s0 = _mm256_fmadd_pd(d0, d0, s0);
            s1 = _mm256_fmadd_pd(d1, d1, s1);
            s2 = _mm256_fmadd_pd(d2, d2, s2);
            s3 = _mm256_fmadd_pd(d3, d3, s3);
            i += 16;
        }
        let mut acc = _mm256_add_pd(_mm256_add_pd(s0, s1), _mm256_add_pd(s2, s3));
        while i + 4 <= n {
            let d = _mm256_sub_pd(_mm256_loadu_pd(pa.add(i)), _mm256_loadu_pd(pb.add(i)));
            acc = _mm256_fmadd_pd(d, d, acc);
            i += 4;
        }
        let mut sum = hsum256_pd(acc);
        while i < n { let d = *pa.add(i) - *pb.add(i); sum += d * d; i += 1; }
        sum
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn batch_l2_sq_f32_avx2(matrix: &[f32], dim: usize, query: &[f32], out: &mut [f32]) {
        for (row_idx, slot) in out.iter_mut().enumerate() {
            let start = row_idx * dim;
            *slot = l2_sq_f32_avx2(&matrix[start..start + dim], query);
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn batch_cosine_f32_avx2(
        matrix: &[f32],
        inv_norms: &[f32],
        dim: usize,
        query: &[f32],
        q_inv_norm: f32,
        out: &mut [f32],
    ) {
        if q_inv_norm == 0.0 {
            out.fill(0.0);
            return;
        }
        for (row_idx, slot) in out.iter_mut().enumerate() {
            let inv = inv_norms[row_idx];
            if inv == 0.0 {
                *slot = 0.0;
            } else {
                let start = row_idx * dim;
                *slot = (dot_f32_avx2(&matrix[start..start + dim], query) * inv * q_inv_norm)
                    .clamp(-1.0, 1.0);
            }
        }
    }

    #[target_feature(enable = "sse2")]
    pub unsafe fn dot_f32_sse2(a: &[f32], b: &[f32]) -> f32 {
        let (n, mut acc, mut i) = (a.len().min(b.len()), _mm_setzero_ps(), 0usize);
        while i + 4 <= n {
            acc = _mm_add_ps(acc, _mm_mul_ps(_mm_loadu_ps(a.as_ptr().add(i)), _mm_loadu_ps(b.as_ptr().add(i))));
            i += 4;
        }
        let sums = _mm_add_ps(acc, _mm_movehl_ps(acc, acc));
        let mut sum = _mm_cvtss_f32(_mm_add_ss(sums, _mm_shuffle_ps(sums, sums, 0x55)));
        while i < n { sum += a[i] * b[i]; i += 1; }
        sum
    }

    #[target_feature(enable = "sse2")]
    pub unsafe fn l2_sq_f32_sse2(a: &[f32], b: &[f32]) -> f32 {
        let (n, mut acc, mut i) = (a.len().min(b.len()), _mm_setzero_ps(), 0usize);
        while i + 4 <= n {
            let d = _mm_sub_ps(_mm_loadu_ps(a.as_ptr().add(i)), _mm_loadu_ps(b.as_ptr().add(i)));
            acc = _mm_add_ps(acc, _mm_mul_ps(d, d));
            i += 4;
        }
        let sums = _mm_add_ps(acc, _mm_movehl_ps(acc, acc));
        let mut sum = _mm_cvtss_f32(_mm_add_ss(sums, _mm_shuffle_ps(sums, sums, 0x55)));
        while i < n { let d = a[i] - b[i]; sum += d * d; i += 1; }
        sum
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub unsafe fn dot_f32_neon(a: &[f32], b: &[f32]) -> f32 {
        let (n, mut acc, mut i) = (a.len().min(b.len()), vdupq_n_f32(0.0), 0usize);
        while i + 4 <= n {
            acc = vfmaq_f32(acc, vld1q_f32(a.as_ptr().add(i)), vld1q_f32(b.as_ptr().add(i)));
            i += 4;
        }
        let mut sum = vaddvq_f32(acc);
        while i < n { sum += a[i] * b[i]; i += 1; }
        sum
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn l2_sq_f32_neon(a: &[f32], b: &[f32]) -> f32 {
        let (n, mut acc, mut i) = (a.len().min(b.len()), vdupq_n_f32(0.0), 0usize);
        while i + 4 <= n {
            let d = vsubq_f32(vld1q_f32(a.as_ptr().add(i)), vld1q_f32(b.as_ptr().add(i)));
            acc = vfmaq_f32(acc, d, d);
            i += 4;
        }
        let mut sum = vaddvq_f32(acc);
        while i < n { let d = a[i] - b[i]; sum += d * d; i += 1; }
        sum
    }
}

#[inline]
pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            return unsafe { x86::dot_f32_avx2(a, b) };
        }
        if is_x86_feature_detected!("sse2") {
            return unsafe { x86::dot_f32_sse2(a, b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        return unsafe { neon::dot_f32_neon(a, b) };
    }
    #[allow(unreachable_code)]
    dot_f32_scalar(a, b)
}

#[inline]
pub fn l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            return unsafe { x86::l2_sq_f32_avx2(a, b) };
        }
        if is_x86_feature_detected!("sse2") {
            return unsafe { x86::l2_sq_f32_sse2(a, b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        return unsafe { neon::l2_sq_f32_neon(a, b) };
    }
    #[allow(unreachable_code)]
    l2_sq_f32_scalar(a, b)
}

#[inline]
pub fn norm_f32(a: &[f32]) -> f32 { dot_f32(a, a).sqrt() }

#[inline]
pub fn inv_norm_f32(a: &[f32]) -> f32 {
    let n = norm_f32(a);
    if n == 0.0 || !n.is_finite() { 0.0 } else { 1.0 / n }
}

#[inline]
pub fn cosine_with_norm_f32(a: &[f32], inv_norm_a: f32, b: &[f32], inv_norm_b: f32) -> f32 {
    if inv_norm_a == 0.0 || inv_norm_b == 0.0 { return 0.0; }
    (dot_f32(a, b) * inv_norm_a * inv_norm_b).clamp(-1.0, 1.0)
}

#[inline]
pub fn dot_f64(a: &[f64], b: &[f64]) -> f64 {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
        return unsafe { x86::dot_f64_avx2(a, b) };
    }
    dot_f64_scalar(a, b)
}

#[inline]
pub fn l2_sq_f64(a: &[f64], b: &[f64]) -> f64 {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
        return unsafe { x86::l2_sq_f64_avx2(a, b) };
    }
    l2_sq_f64_scalar(a, b)
}

#[inline]
pub fn norm_f64(a: &[f64]) -> f64 { dot_f64(a, a).sqrt() }

#[inline]
pub fn cosine_with_norm_f64(a: &[f64], inv_norm_a: f64, b: &[f64], inv_norm_b: f64) -> f64 {
    if inv_norm_a == 0.0 || inv_norm_b == 0.0 { return 0.0; }
    (dot_f64(a, b) * inv_norm_a * inv_norm_b).clamp(-1.0, 1.0)
}

const PAR_ELEM_THRESHOLD: usize = 262_144;

pub(crate) fn batch_l2_sq_f32_slice(matrix: &[f32], dim: usize, query: &[f32], out: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
        unsafe { x86::batch_l2_sq_f32_avx2(matrix, dim, query, out) };
        return;
    }
    for (r, slot) in out.iter_mut().enumerate() {
        *slot = l2_sq_f32(&matrix[r * dim..(r + 1) * dim], query);
    }
}

pub(crate) fn batch_cosine_f32_slice(
    matrix: &[f32], inv_norms: &[f32], dim: usize, query: &[f32], q_inv_norm: f32, out: &mut [f32],
) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
        unsafe { x86::batch_cosine_f32_avx2(matrix, inv_norms, dim, query, q_inv_norm, out) };
        return;
    }
    for (r, slot) in out.iter_mut().enumerate() {
        *slot = cosine_with_norm_f32(&matrix[r * dim..(r + 1) * dim], inv_norms[r], query, q_inv_norm);
    }
}

/// Batch squared L2 over row-major `matrix` (`n * dim`) with SIMD + zero-spawn pool scaling.
pub fn batch_l2_sq_f32(matrix: &[f32], dim: usize, query: &[f32], out: &mut [f32]) {
    if dim == 0 || out.is_empty() { return; }
    if out.len().saturating_mul(dim) >= PAR_ELEM_THRESHOLD && out.len() >= 128 {
        super::vecmath::run_par_l2_f32(matrix, dim, query, out);
        return;
    }
    batch_l2_sq_f32_slice(matrix, dim, query, out);
}

/// Batch cosine similarity over row-major `matrix` (`n * dim`) with precomputed `inv_norms`.
pub fn batch_cosine_f32(
    matrix: &[f32], inv_norms: &[f32], dim: usize, query: &[f32], q_inv_norm: f32, out: &mut [f32],
) {
    if dim == 0 || out.is_empty() { return; }
    if out.len().saturating_mul(dim) >= PAR_ELEM_THRESHOLD && out.len() >= 128 {
        super::vecmath::run_par_cos_f32(matrix, inv_norms, dim, query, q_inv_norm, out);
        return;
    }
    batch_cosine_f32_slice(matrix, inv_norms, dim, query, q_inv_norm, out);
}
