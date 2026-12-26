//! Per-dimension centered SQ8 quantization and AVX2/NEON `u8 * i8` SIMD kernels (`21-3`).
//!
//! Represents each dimension as `v[d] = mid[d] + scale[d] * (c[d] - 128)` where
//! `mid[d] = min[d] + 128 * scale[d]` and `c[d] in [0, 255]`. Centering around `mid[d]`
//! eliminates catastrophic cancellation in L2/Dot/Cosine and doubles signed `i8` query
//! resolution across full `[-64, 64]` while proving zero `i16` saturation in AVX2
//! `_mm256_maddubs_epi16` (`255 * 64 * 2 = 32,640 <= 32,767`).

use crate::search::vecmath_simd;

use super::hnsw::HnswMetric;

/// Asymmetric query representation pre-quantized to `i8` in `[-64, 64]`.
pub struct Sq8Query {
    pub qw: Vec<i8>,
    pub w_scale: f32,
    pub c_q: f32,
    pub q_inv: f32,
    pub metric: HnswMetric,
}

/// Fit per-dimension `(min, scale)` and quantize flat `f32` vectors (`n * dim`) into SQ8 codes
/// and centered `sq8_norm_sq[i] = sum_d (scale[d] * (codes[i,d] - 128))^2`.
pub fn quantize_matrix_f32(data: &[f32], dim: usize) -> (Vec<f32>, Vec<f32>, Vec<u8>, Vec<f32>) {
    let n = data.len().checked_div(dim).unwrap_or(0);
    if n == 0 || dim == 0 {
        return (vec![0.0; dim], vec![1e-9; dim], Vec::new(), Vec::new());
    }
    let mut min = vec![f32::INFINITY; dim];
    let mut max = vec![f32::NEG_INFINITY; dim];
    for i in 0..n {
        let row = &data[i * dim..(i + 1) * dim];
        for (d, &x) in row.iter().enumerate() {
            if x.is_finite() {
                if x < min[d] { min[d] = x; }
                if x > max[d] { max[d] = x; }
            }
        }
    }
    let mut scale = Vec::with_capacity(dim);
    let mut inv_scale = Vec::with_capacity(dim);
    for d in 0..dim {
        if !min[d].is_finite() || !max[d].is_finite() || min[d] > max[d] {
            min[d] = 0.0;
            scale.push(1e-9);
            inv_scale.push(0.0);
        } else {
            let s = ((max[d] - min[d]) / 255.0).max(1e-9);
            scale.push(s);
            inv_scale.push(1.0 / s);
        }
    }
    let mut codes = vec![0u8; n * dim];
    let mut norm_sq = vec![0.0f32; n];
    let threads = std::thread::available_parallelism().map_or(1, |v| v.get()).clamp(1, 16);
    if n >= 2_048 && threads > 1 {
        let chunk_rows = n.div_ceil(threads);
        std::thread::scope(|sc| {
            let mut c_rest = codes.as_mut_slice();
            let mut n_rest = norm_sq.as_mut_slice();
            let mut start = 0usize;
            while start < n {
                let take = chunk_rows.min(n - start);
                let (c_chunk, c_tail) = c_rest.split_at_mut(take * dim);
                let (n_chunk, n_tail) = n_rest.split_at_mut(take);
                c_rest = c_tail;
                n_rest = n_tail;
                let d_slice = &data[start * dim..(start + take) * dim];
                let (min_r, scale_r, inv_r) = (&min, &scale, &inv_scale);
                sc.spawn(move || encode_chunk(d_slice, dim, min_r, scale_r, inv_r, c_chunk, n_chunk));
                start += take;
            }
        });
    } else {
        encode_chunk(data, dim, &min, &scale, &inv_scale, &mut codes, &mut norm_sq);
    }
    (min, scale, codes, norm_sq)
}

fn encode_chunk(
    data: &[f32], dim: usize, min: &[f32], scale: &[f32], inv_scale: &[f32],
    codes: &mut [u8], norm_sq: &mut [f32],
) {
    for i in 0..norm_sq.len() {
        let src = &data[i * dim..(i + 1) * dim];
        let dst = &mut codes[i * dim..(i + 1) * dim];
        let mut s2 = 0.0f32;
        for d in 0..dim {
            let x = if src[d].is_finite() { src[d] } else { min[d] };
            let q = ((x - min[d]) * inv_scale[d]).round().clamp(0.0, 255.0) as u8;
            dst[d] = q;
            let sc = scale[d] * (f32::from(q) - 128.0);
            s2 += sc * sc;
        }
        norm_sq[i] = s2;
    }
}

/// Precompute centered per-node `i8` query tables ONCE in parallel for parallel HNSW build.
pub fn precompute_node_queries(
    n: usize, dim: usize, metric: HnswMetric, min: &[f32], scale: &[f32], codes: &[u8],
) -> (Vec<i8>, Vec<f32>, Vec<f32>) {
    let mut node_qw = vec![0i8; n * dim];
    let mut node_w_scale = vec![0.0f32; n];
    let mut node_c_q = vec![0.0f32; n];
    let mid: Vec<f32> = (0..dim).map(|d| min[d] + 128.0 * scale[d]).collect();
    let threads = std::thread::available_parallelism().map_or(1, |v| v.get()).clamp(1, 16);
    let fill_chunk = |c_in: &[u8], qw_out: &mut [i8], ws_out: &mut [f32], cq_out: &mut [f32]| {
        let mut w_tmp = vec![0.0f32; dim];
        for i in 0..ws_out.len() {
            let code = &c_in[i * dim..(i + 1) * dim];
            let (mut c_base, mut max_abs) = (0.0f32, 0.0f32);
            for d in 0..dim {
                let dq = scale[d] * (f32::from(code[d]) - 128.0);
                let wd = match metric {
                    HnswMetric::L2Sq => { c_base += dq * dq; -2.0 * dq * scale[d] }
                    HnswMetric::Dot => { let qd = mid[d] + dq; c_base -= qd * mid[d]; -qd * scale[d] }
                    HnswMetric::Cosine => { let qd = mid[d] + dq; c_base += qd * mid[d]; qd * scale[d] }
                };
                w_tmp[d] = wd;
                max_abs = max_abs.max(wd.abs());
            }
            let ws = if max_abs > 0.0 { max_abs / 64.0 } else { 0.0 };
            let inv_ws = if ws > 0.0 { 1.0 / ws } else { 0.0 };
            let dst = &mut qw_out[i * dim..(i + 1) * dim];
            let mut sum_qw = 0i32;
            for d in 0..dim {
                let qv = (w_tmp[d] * inv_ws).round().clamp(-64.0, 64.0) as i8;
                sum_qw += i32::from(qv);
                dst[d] = qv;
            }
            ws_out[i] = ws;
            cq_out[i] = c_base - 128.0 * ws * (sum_qw as f32);
        }
    };
    if n >= 2_048 && threads > 1 {
        let chunk_rows = n.div_ceil(threads);
        std::thread::scope(|sc| {
            let (mut qw_rest, mut ws_rest, mut cq_rest) = (
                node_qw.as_mut_slice(), node_w_scale.as_mut_slice(), node_c_q.as_mut_slice(),
            );
            let mut start = 0usize;
            while start < n {
                let take = chunk_rows.min(n - start);
                let (qw_c, qw_t) = qw_rest.split_at_mut(take * dim);
                let (ws_c, ws_t) = ws_rest.split_at_mut(take);
                let (cq_c, cq_t) = cq_rest.split_at_mut(take);
                qw_rest = qw_t; ws_rest = ws_t; cq_rest = cq_t;
                let c_slice = &codes[start * dim..(start + take) * dim];
                let f = &fill_chunk;
                sc.spawn(move || f(c_slice, qw_c, ws_c, cq_c));
                start += take;
            }
        });
    } else {
        fill_chunk(codes, &mut node_qw, &mut node_w_scale, &mut node_c_q);
    }
    (node_qw, node_w_scale, node_c_q)
}

/// Zero-alloc preparation of centered asymmetric `Sq8Query` into reusable scratch buffers.
pub fn prepare_sq8_query_into(
    min: &[f32], scale: &[f32], metric: HnswMetric, query: &[f32],
    w_buf: &mut Vec<f32>, qw_buf: &mut Vec<i8>,
) -> (f32, f32, f32) {
    let dim = min.len();
    w_buf.resize(dim, 0.0);
    qw_buf.resize(dim, 0);
    let (mut c_q_base, mut max_abs) = (0.0f32, 0.0f32);
    for d in 0..dim {
        let mid = min[d] + 128.0 * scale[d];
        let wd = match metric {
            HnswMetric::L2Sq => { let dq = query[d] - mid; c_q_base += dq * dq; -2.0 * dq * scale[d] }
            HnswMetric::Dot => { c_q_base -= query[d] * mid; -query[d] * scale[d] }
            HnswMetric::Cosine => { c_q_base += query[d] * mid; query[d] * scale[d] }
        };
        w_buf[d] = wd;
        max_abs = max_abs.max(wd.abs());
    }
    let w_scale = if max_abs > 0.0 { max_abs / 64.0 } else { 0.0 };
    let inv_ws = if w_scale > 0.0 { 1.0 / w_scale } else { 0.0 };
    let mut sum_qw = 0i32;
    for d in 0..dim {
        let qv = (w_buf[d] * inv_ws).round().clamp(-64.0, 64.0) as i8;
        sum_qw += i32::from(qv);
        qw_buf[d] = qv;
    }
    let c_q = c_q_base - 128.0 * w_scale * (sum_qw as f32);
    let q_inv = if metric == HnswMetric::Cosine { vecmath_simd::inv_norm_f32(query) } else { 0.0 };
    (w_scale, c_q, q_inv)
}

/// Prepare centered asymmetric `Sq8Query` (allocating convenience wrapper).
pub fn prepare_sq8_query(min: &[f32], scale: &[f32], metric: HnswMetric, query: &[f32]) -> Sq8Query {
    let (mut w_buf, mut qw) = (Vec::with_capacity(min.len()), Vec::with_capacity(min.len()));
    let (w_scale, c_q, q_inv) = prepare_sq8_query_into(min, scale, metric, query, &mut w_buf, &mut qw);
    Sq8Query { qw, w_scale, c_q, q_inv, metric }
}

/// Exact integer dot product `sum_d (a[d] as i32) * (b[d] as i32)` (`b[d] in [-64, 64]`).
#[inline]
pub fn dot_u8_i8(a: &[u8], b: &[i8]) -> i32 {
    debug_assert_eq!(a.len(), b.len());
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            return unsafe { dot_u8_i8_avx2(a, b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        return unsafe { dot_u8_i8_neon(a, b) };
    }
    #[allow(unreachable_code)]
    dot_u8_i8_scalar(a, b)
}

#[inline]
pub fn dot_u8_i8_scalar(a: &[u8], b: &[i8]) -> i32 {
    a.iter().zip(b.iter()).map(|(&x, &y)| i32::from(x) * i32::from(y)).sum()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn dot_u8_i8_avx2(a: &[u8], b: &[i8]) -> i32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let (pa, pb) = (a.as_ptr(), b.as_ptr());
    let ones = _mm256_set1_epi16(1);
    let (mut acc0, mut acc1) = (_mm256_setzero_si256(), _mm256_setzero_si256());
    let (mut acc2, mut acc3) = (_mm256_setzero_si256(), _mm256_setzero_si256());
    let mut i = 0usize;
    while i + 128 <= n {
        let a0 = _mm256_loadu_si256(pa.add(i) as *const __m256i);
        let b0 = _mm256_loadu_si256(pb.add(i) as *const __m256i);
        let a1 = _mm256_loadu_si256(pa.add(i + 32) as *const __m256i);
        let b1 = _mm256_loadu_si256(pb.add(i + 32) as *const __m256i);
        let a2 = _mm256_loadu_si256(pa.add(i + 64) as *const __m256i);
        let b2 = _mm256_loadu_si256(pb.add(i + 64) as *const __m256i);
        let a3 = _mm256_loadu_si256(pa.add(i + 96) as *const __m256i);
        let b3 = _mm256_loadu_si256(pb.add(i + 96) as *const __m256i);
        acc0 = _mm256_add_epi32(acc0, _mm256_madd_epi16(_mm256_maddubs_epi16(a0, b0), ones));
        acc1 = _mm256_add_epi32(acc1, _mm256_madd_epi16(_mm256_maddubs_epi16(a1, b1), ones));
        acc2 = _mm256_add_epi32(acc2, _mm256_madd_epi16(_mm256_maddubs_epi16(a2, b2), ones));
        acc3 = _mm256_add_epi32(acc3, _mm256_madd_epi16(_mm256_maddubs_epi16(a3, b3), ones));
        i += 128;
    }
    while i + 32 <= n {
        let a0 = _mm256_loadu_si256(pa.add(i) as *const __m256i);
        let b0 = _mm256_loadu_si256(pb.add(i) as *const __m256i);
        acc0 = _mm256_add_epi32(acc0, _mm256_madd_epi16(_mm256_maddubs_epi16(a0, b0), ones));
        i += 32;
    }
    let acc = _mm256_add_epi32(_mm256_add_epi32(acc0, acc1), _mm256_add_epi32(acc2, acc3));
    let s128 = _mm_add_epi32(_mm256_castsi256_si128(acc), _mm256_extracti128_si256(acc, 1));
    let s2 = _mm_add_epi32(s128, _mm_shuffle_epi32(s128, 0b01_00_11_10));
    let s1 = _mm_add_epi32(s2, _mm_shuffle_epi32(s2, 0b10_11_00_01));
    let mut total = _mm_cvtsi128_si32(s1);
    while i < n {
        total += i32::from(*pa.add(i)) * i32::from(*pb.add(i));
        i += 1;
    }
    total
}

#[cfg(target_arch = "aarch64")]
unsafe fn dot_u8_i8_neon(a: &[u8], b: &[i8]) -> i32 {
    use std::arch::aarch64::*;
    let (n, pa, pb) = (a.len(), a.as_ptr(), b.as_ptr());
    let mut acc = vdupq_n_s32(0);
    let mut i = 0usize;
    while i + 16 <= n {
        let (au, bs) = (vld1q_u8(pa.add(i)), vld1q_s8(pb.add(i)));
        let alo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(au)));
        let ahi = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(au)));
        acc = vpadalq_s16(acc, vmulq_s16(alo, vmovl_s8(vget_low_s8(bs))));
        acc = vpadalq_s16(acc, vmulq_s16(ahi, vmovl_s8(vget_high_s8(bs))));
        i += 16;
    }
    let mut total = vaddvq_s32(acc);
    while i < n {
        total += i32::from(*pa.add(i)) * i32::from(*pb.add(i));
        i += 1;
    }
    total
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub fn sq8_dist_raw(
    metric: HnswMetric, qw: &[i8], w_scale: f32, c_q: f32, q_inv: f32,
    code: &[u8], norm_sq: f32, inv_norm: f32,
) -> f32 {
    let dot = dot_u8_i8(code, qw) as f32 * w_scale;
    match metric {
        HnswMetric::L2Sq => c_q + norm_sq + dot,
        HnswMetric::Dot => c_q + dot,
        HnswMetric::Cosine => 1.0 - q_inv * inv_norm * (c_q + dot),
    }
}

#[inline]
pub fn sq8_dist_prepared(q: &Sq8Query, code: &[u8], norm_sq: f32, inv_norm: f32) -> f32 {
    sq8_dist_raw(q.metric, &q.qw, q.w_scale, q.c_q, q.q_inv, code, norm_sq, inv_norm)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn batch_sq8_dist_avx2(
    metric: HnswMetric,
    codes: &[u8],
    dim: usize,
    sq8_norm_sq: &[f32],
    inv_norms: &[f32],
    qw: &[i8],
    w_scale: f32,
    c_q: f32,
    q_inv: f32,
    ids: &[u32],
    out: &mut [f32],
) {
    use std::arch::x86_64::*;
    let len = ids.len();
    for &id in ids.iter().take(3) {
        let off = (id as usize) * dim;
        let ptr = codes.as_ptr().add(off) as *const i8;
        _mm_prefetch(ptr, _MM_HINT_T0);
        if dim >= 256 { _mm_prefetch(ptr.add(256), _MM_HINT_T0); }
        if dim >= 512 { _mm_prefetch(ptr.add(512), _MM_HINT_T0); }
    }
    for i in 0..len {
        if i + 3 < len {
            let off = (ids[i + 3] as usize) * dim;
            let ptr = codes.as_ptr().add(off) as *const i8;
            _mm_prefetch(ptr, _MM_HINT_T0);
            if dim >= 256 { _mm_prefetch(ptr.add(256), _MM_HINT_T0); }
            if dim >= 512 { _mm_prefetch(ptr.add(512), _MM_HINT_T0); }
        }
        let u = ids[i] as usize;
        let off = u * dim;
        let d_int = dot_u8_i8_avx2(&codes[off..off + dim], qw);
        let dot = (d_int as f32) * w_scale;
        out[i] = match metric {
            HnswMetric::L2Sq => c_q + sq8_norm_sq[u] + dot,
            HnswMetric::Dot => c_q + dot,
            HnswMetric::Cosine => 1.0 - q_inv * inv_norms[u] * (c_q + dot),
        };
    }
}

/// Score a batch of neighbor `ids` into `out` with a single SIMD feature dispatch + 3-ahead prefetch.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn batch_sq8_dist(
    metric: HnswMetric,
    codes: &[u8],
    dim: usize,
    sq8_norm_sq: &[f32],
    inv_norms: &[f32],
    qw: &[i8],
    w_scale: f32,
    c_q: f32,
    q_inv: f32,
    ids: &[u32],
    out: &mut [f32],
) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            unsafe {
                batch_sq8_dist_avx2(
                    metric, codes, dim, sq8_norm_sq, inv_norms, qw, w_scale, c_q, q_inv, ids, out,
                );
            }
            return;
        }
    }
    for (i, &id) in ids.iter().enumerate() {
        let u = id as usize;
        let off = u * dim;
        out[i] = sq8_dist_raw(
            metric, qw, w_scale, c_q, q_inv, &codes[off..off + dim], sq8_norm_sq[u], inv_norms[u],
        );
    }
}
