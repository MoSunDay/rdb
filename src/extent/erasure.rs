//! Pure-Rust GF(2^8) Cauchy Reed-Solomon erasure coding (`RS 4+2`, `RS 6+3`, custom) (`22-5`, `24-3`).
//!
//! - Zero external C/FFI dependencies; systematic Cauchy generator matrix guarantees
//!   every `k x k` submatrix is invertible for any `k + m <= 256`.
//! - Hardware-accelerated AVX2 2-way 64B unrolled + prefetched nibble-split `pshufb`
//!   kernels (`gf_mul_set_avx2`, `gf_mul_add_avx2`, `gf_xor_avx2`) with SSSE3 and scalar fallback.
//! - L1-cache-blocked (`32 KiB`) tiled encoding/decoding + pure-stdlib `std::thread::scope`
//!   stripe-chunk parallelism for large stripes (`>= 256 KiB`), zero source cloning on decode.

use std::sync::OnceLock;

use super::types::{extent_crc32c, ExtentError, ExtentResult};

/// Primitive polynomial for GF(2^8): x^8 + x^4 + x^3 + x^2 + 1 (`0x11D`).
const GF_POLY: u16 = 0x11D;
const EC_L1_TILE: usize = 32 * 1024;
const EC_PAR_MIN_SHARD: usize = 512 * 1024;
const EC_PAR_THREADS: usize = 4;

/// Predefined or custom Reed-Solomon erasure coding schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcScheme {
    /// 4 data + 2 parity (`1.50x` storage overhead, tolerates 2 shard failures).
    Rs4_2,
    /// 6 data + 3 parity (`1.50x` storage overhead, tolerates 3 shard failures).
    Rs6_3,
    /// Custom `(data, parity)` with `1 <= data <= 16`, `1 <= parity <= 8`.
    Custom { data: u8, parity: u8 },
}

impl EcScheme {
    #[inline]
    pub const fn params(self) -> (u8, u8) {
        match self {
            Self::Rs4_2 => (4, 2),
            Self::Rs6_3 => (6, 3),
            Self::Custom { data, parity } => (data, parity),
        }
    }

    #[inline]
    pub const fn total_shards(self) -> usize {
        let (k, m) = self.params();
        k as usize + m as usize
    }

    #[inline]
    pub fn storage_overhead(self) -> f64 {
        let (k, m) = self.params();
        f64::from(k + m) / f64::from(k.max(1))
    }
}

struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
    mul: [[u8; 256]; 256],
    lo16: [[u8; 16]; 256],
    hi16: [[u8; 16]; 256],
}

fn gf_tables() -> &'static GfTables {
    static TABLES: OnceLock<GfTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255usize {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= GF_POLY;
            }
        }
        exp[510] = exp[0];
        exp[511] = exp[1];

        let mut mul = [[0u8; 256]; 256];
        let mut lo16 = [[0u8; 16]; 256];
        let mut hi16 = [[0u8; 16]; 256];
        for a in 1..256usize {
            for b in 1..256usize {
                mul[a][b] = exp[log[a] as usize + log[b] as usize];
            }
            for nib in 0..16usize {
                lo16[a][nib] = mul[a][nib];
                hi16[a][nib] = mul[a][nib << 4];
            }
        }
        GfTables { exp, log, mul, lo16, hi16 }
    })
}

#[inline]
pub fn gf_mul(a: u8, b: u8) -> u8 {
    gf_tables().mul[a as usize][b as usize]
}

#[inline]
pub fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    let t = gf_tables();
    t.exp[255 - t.log[a as usize] as usize]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_xor_avx2(dst: &mut [u8], src: &[u8]) {
    use std::arch::x86_64::{_mm256_loadu_si256, _mm256_storeu_si256, _mm256_xor_si256};
    let len = dst.len().min(src.len());
    let mut i = 0usize;
    while i + 64 <= len {
        let s0 = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let s1 = _mm256_loadu_si256(src.as_ptr().add(i + 32).cast());
        let d0 = _mm256_loadu_si256(dst.as_ptr().add(i).cast());
        let d1 = _mm256_loadu_si256(dst.as_ptr().add(i + 32).cast());
        _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), _mm256_xor_si256(d0, s0));
        _mm256_storeu_si256(dst.as_mut_ptr().add(i + 32).cast(), _mm256_xor_si256(d1, s1));
        i += 64;
    }
    while i < len {
        *dst.get_unchecked_mut(i) ^= *src.get_unchecked(i);
        i += 1;
    }
}

/// 2-way 64B unrolled AVX2 GF(2^8) multiply-store (`dst[i] = coeff * src[i]`, zero `dst` load).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_mul_set_avx2(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16]) {
    use std::arch::x86_64::{
        __m128i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256, _mm_loadu_si128, _mm_prefetch, _MM_HINT_T0,
    };
    let vlo = _mm256_broadcastsi128_si256(_mm_loadu_si128(lo.as_ptr().cast::<__m128i>()));
    let vhi = _mm256_broadcastsi128_si256(_mm_loadu_si128(hi.as_ptr().cast::<__m128i>()));
    let mask = _mm256_set1_epi8(0x0F);

    let len = dst.len().min(src.len());
    let mut i = 0usize;
    while i + 64 <= len {
        if i + 512 < len {
            _mm_prefetch(src.as_ptr().add(i + 512).cast(), _MM_HINT_T0);
        }
        let s0 = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let s1 = _mm256_loadu_si256(src.as_ptr().add(i + 32).cast());
        let p0 = _mm256_xor_si256(
            _mm256_shuffle_epi8(vlo, _mm256_and_si256(s0, mask)),
            _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask)),
        );
        let p1 = _mm256_xor_si256(
            _mm256_shuffle_epi8(vlo, _mm256_and_si256(s1, mask)),
            _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(s1, 4), mask)),
        );
        _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), p0);
        _mm256_storeu_si256(dst.as_mut_ptr().add(i + 32).cast(), p1);
        i += 64;
    }
    while i < len {
        let v = *src.get_unchecked(i);
        *dst.get_unchecked_mut(i) = lo[(v & 0x0F) as usize] ^ hi[(v >> 4) as usize];
        i += 1;
    }
}

/// 2-way 64B unrolled AVX2 GF(2^8) multiply-accumulate (`dst[i] ^= coeff * src[i]`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_mul_add_avx2(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16]) {
    use std::arch::x86_64::{
        __m128i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256, _mm_loadu_si128, _mm_prefetch, _MM_HINT_T0,
    };
    let vlo = _mm256_broadcastsi128_si256(_mm_loadu_si128(lo.as_ptr().cast::<__m128i>()));
    let vhi = _mm256_broadcastsi128_si256(_mm_loadu_si128(hi.as_ptr().cast::<__m128i>()));
    let mask = _mm256_set1_epi8(0x0F);

    let len = dst.len().min(src.len());
    let mut i = 0usize;
    while i + 64 <= len {
        if i + 512 < len {
            _mm_prefetch(src.as_ptr().add(i + 512).cast(), _MM_HINT_T0);
        }
        let s0 = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let s1 = _mm256_loadu_si256(src.as_ptr().add(i + 32).cast());
        let d0 = _mm256_loadu_si256(dst.as_ptr().add(i).cast());
        let d1 = _mm256_loadu_si256(dst.as_ptr().add(i + 32).cast());
        let p0 = _mm256_xor_si256(
            _mm256_shuffle_epi8(vlo, _mm256_and_si256(s0, mask)),
            _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask)),
        );
        let p1 = _mm256_xor_si256(
            _mm256_shuffle_epi8(vlo, _mm256_and_si256(s1, mask)),
            _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(s1, 4), mask)),
        );
        _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), _mm256_xor_si256(d0, p0));
        _mm256_storeu_si256(dst.as_mut_ptr().add(i + 32).cast(), _mm256_xor_si256(d1, p1));
        i += 64;
    }
    while i + 32 <= len {
        let s = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let d = _mm256_loadu_si256(dst.as_ptr().add(i).cast());
        let prod = _mm256_xor_si256(
            _mm256_shuffle_epi8(vlo, _mm256_and_si256(s, mask)),
            _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(s, 4), mask)),
        );
        _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), _mm256_xor_si256(d, prod));
        i += 32;
    }
    while i < len {
        let v = *src.get_unchecked(i);
        *dst.get_unchecked_mut(i) ^= lo[(v & 0x0F) as usize] ^ hi[(v >> 4) as usize];
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf_mul_add_ssse3(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16]) {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_loadu_si128, _mm_set1_epi8, _mm_shuffle_epi8,
        _mm_srli_epi16, _mm_storeu_si128, _mm_xor_si128,
    };
    let vlo = _mm_loadu_si128(lo.as_ptr().cast::<__m128i>());
    let vhi = _mm_loadu_si128(hi.as_ptr().cast::<__m128i>());
    let mask = _mm_set1_epi8(0x0F);

    let len = dst.len().min(src.len());
    let mut i = 0usize;
    while i + 16 <= len {
        let s = _mm_loadu_si128(src.as_ptr().add(i).cast());
        let d = _mm_loadu_si128(dst.as_ptr().add(i).cast());
        let prod = _mm_xor_si128(
            _mm_shuffle_epi8(vlo, _mm_and_si128(s, mask)),
            _mm_shuffle_epi8(vhi, _mm_and_si128(_mm_srli_epi16(s, 4), mask)),
        );
        _mm_storeu_si128(dst.as_mut_ptr().add(i).cast(), _mm_xor_si128(d, prod));
        i += 16;
    }
    while i < len {
        let v = *src.get_unchecked(i);
        *dst.get_unchecked_mut(i) ^= lo[(v & 0x0F) as usize] ^ hi[(v >> 4) as usize];
        i += 1;
    }
}

/// Vectorized GF(2^8) multiply-store: `dst[i] = gf_mul(coeff, src[i])` (avoids loading `dst`).
pub fn gf_mul_set_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    let len = dst.len().min(src.len());
    if coeff == 0 {
        dst[..len].fill(0);
        return;
    }
    if coeff == 1 {
        dst[..len].copy_from_slice(&src[..len]);
        return;
    }
    let t = gf_tables();
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            unsafe {
                gf_mul_set_avx2(&mut dst[..len], &src[..len], &t.lo16[coeff as usize], &t.hi16[coeff as usize]);
            }
            return;
        }
    }
    let row = &t.mul[coeff as usize];
    for (d, &s) in dst[..len].iter_mut().zip(&src[..len]) {
        *d = row[s as usize];
    }
}

/// Vectorized GF(2^8) multiply-accumulate: `dst[i] ^= gf_mul(coeff, src[i])`.
pub fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    let len = dst.len().min(src.len());
    if coeff == 1 {
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("avx2") {
            unsafe { gf_xor_avx2(&mut dst[..len], &src[..len]); }
            return;
        }
        for (d, &s) in dst[..len].iter_mut().zip(&src[..len]) {
            *d ^= s;
        }
        return;
    }
    let t = gf_tables();
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            unsafe {
                gf_mul_add_avx2(&mut dst[..len], &src[..len], &t.lo16[coeff as usize], &t.hi16[coeff as usize]);
            }
            return;
        }
        if std::is_x86_feature_detected!("ssse3") {
            unsafe {
                gf_mul_add_ssse3(&mut dst[..len], &src[..len], &t.lo16[coeff as usize], &t.hi16[coeff as usize]);
            }
            return;
        }
    }
    let row = &t.mul[coeff as usize];
    for (d, &s) in dst[..len].iter_mut().zip(&src[..len]) {
        *d ^= row[s as usize];
    }
}

fn validate_params(k: u8, m: u8) -> ExtentResult<(usize, usize)> {
    if k == 0 || m == 0 || usize::from(k) + usize::from(m) > 255 {
        return Err(ExtentError::InvalidArg(format!("invalid RS({k},{m}) parameters")));
    }
    Ok((usize::from(k), usize::from(m)))
}

/// Build systematic `(k + m) x k` Cauchy generator matrix `[I_k ; P_{m x k}]`.
fn build_cauchy_matrix(k: usize, m: usize) -> Vec<Vec<u8>> {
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

/// Invert a `k x k` non-singular matrix over GF(2^8) via Gauss-Jordan elimination.
fn invert_matrix(mut a: Vec<Vec<u8>>) -> ExtentResult<Vec<Vec<u8>>> {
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

/// Result of encoding one payload stripe into `data_shards + parity_shards` CRC-protected shards.
#[derive(Debug, Clone)]
pub struct EcEncodedStripe {
    pub data_shards: u8,
    pub parity_shards: u8,
    pub orig_len: usize,
    pub shard_len: usize,
    pub shards: Vec<Vec<u8>>,
    pub shard_crcs: Vec<u32>,
}

/// Compute `dst_rows[r] = sum_c coeff[r][c] * srcs[c]` using L1-cache-blocked 32 KiB tiles.
fn mul_matrix_tiled(dst_rows: &mut [&mut [u8]], srcs: &[&[u8]], coeffs: &[&[u8]]) {
    let len = dst_rows.first().map_or(0, |r| r.len());
    let mut off = 0usize;
    while off < len {
        let end = (off + EC_L1_TILE).min(len);
        for (c, src) in srcs.iter().enumerate() {
            let st = &src[off..end];
            for (r, dst) in dst_rows.iter_mut().enumerate() {
                if c == 0 {
                    gf_mul_set_slice(&mut dst[off..end], st, coeffs[r][0]);
                } else {
                    gf_mul_add_slice(&mut dst[off..end], st, coeffs[r][c]);
                }
            }
        }
        off = end;
    }
}

fn mul_matrix_parallel(dst_vecs: &mut [Vec<u8>], srcs: &[&[u8]], coeffs: &[&[u8]], shard_len: usize) {
    if shard_len < EC_PAR_MIN_SHARD || dst_vecs.is_empty() {
        let mut refs: Vec<&mut [u8]> = dst_vecs.iter_mut().map(Vec::as_mut_slice).collect();
        mul_matrix_tiled(&mut refs, srcs, coeffs);
        return;
    }
    let n_dst = dst_vecs.len();
    let chunk = shard_len.div_ceil(EC_PAR_THREADS).div_ceil(64) * 64;
    let mut row_chunks: Vec<Vec<&mut [u8]>> = dst_vecs
        .iter_mut()
        .map(|v| v.chunks_mut(chunk).collect())
        .collect();
    let n_parts = row_chunks[0].len();
    let mut parts_dst: Vec<Vec<&mut [u8]>> = (0..n_parts).map(|_| Vec::with_capacity(n_dst)).collect();
    for mut rcs in row_chunks.drain(..) {
        for (p_idx, slice) in rcs.drain(..).enumerate() {
            parts_dst[p_idx].push(slice);
        }
    }
    std::thread::scope(|sc| {
        for (p_idx, mut dsts) in parts_dst.into_iter().enumerate() {
            let base = p_idx * chunk;
            let end = (base + chunk).min(shard_len);
            sc.spawn(move || {
                let sub_srcs: Vec<&[u8]> = srcs.iter().map(|s| &s[base..end]).collect();
                mul_matrix_tiled(&mut dsts, &sub_srcs, coeffs);
            });
        }
    });
}

/// Encode one parity shard directly from `payload` in L1-blocked 32 KiB tiles + fused CRC32C.
fn encode_one_parity_from_payload(
    payload: &[u8],
    k: usize,
    shard_len: usize,
    coeffs: &[u8],
) -> (Vec<u8>, u32) {
    let mut parity = vec![0u8; shard_len];
    let mut crc = 0xFFFF_FFFFu32;
    let mut tail_pad = [0u8; EC_L1_TILE];
    let mut off = 0usize;
    while off < shard_len {
        let end = (off + EC_L1_TILE).min(shard_len);
        let tlen = end - off;
        let dst = &mut parity[off..end];
        for (c, &coeff) in coeffs.iter().enumerate().take(k) {
            let p0 = c * shard_len + off;
            let src: &[u8] = if p0 + tlen <= payload.len() {
                &payload[p0..p0 + tlen]
            } else if p0 < payload.len() {
                let avail = payload.len() - p0;
                tail_pad[..avail].copy_from_slice(&payload[p0..payload.len()]);
                tail_pad[avail..tlen].fill(0);
                &tail_pad[..tlen]
            } else {
                tail_pad[..tlen].fill(0);
                &tail_pad[..tlen]
            };
            if c == 0 {
                gf_mul_set_slice(dst, src, coeff);
            } else {
                gf_mul_add_slice(dst, src, coeff);
            }
        }
        crc = crate::kafka::record::crc32c_update(crc, dst);
        off = end;
    }
    (parity, !crc)
}

fn copy_one_data_shard(payload: &[u8], i: usize, shard_len: usize) -> (Vec<u8>, u32) {
    let start = i * shard_len;
    let end = (start + shard_len).min(payload.len());
    let buf = if start < payload.len() && end - start == shard_len {
        payload[start..end].to_vec()
    } else {
        let mut s = vec![0u8; shard_len];
        if start < payload.len() {
            s[..end - start].copy_from_slice(&payload[start..end]);
        }
        s
    };
    let crc = extent_crc32c(&buf);
    (buf, crc)
}

/// Encode `payload` into `k` systematic data shards + `m` Cauchy parity shards with per-shard CRC32C.
/// For large stripes (`shard_len >= 512 KiB`), runs all `k` data copies + all `m` L1-tiled AVX2
/// parity encodings + CRC32C simultaneously in ONE `std::thread::scope` (eliminating serial mmap page faults!).
pub fn rs_encode_stripe(data_shards: u8, parity_shards: u8, payload: &[u8]) -> ExtentResult<EcEncodedStripe> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    let shard_len = payload.len().div_ceil(k).max(1);
    let mat = build_cauchy_matrix(k, m);

    let (shards, shard_crcs): (Vec<Vec<u8>>, Vec<u32>) = if shard_len >= EC_PAR_MIN_SHARD {
        std::thread::scope(|sc| {
            let mut handles = Vec::with_capacity(k + m);
            for i in 0..k {
                handles.push(sc.spawn(move || copy_one_data_shard(payload, i, shard_len)));
            }
            for r in 0..m {
                let row = mat[k + r].as_slice();
                handles.push(sc.spawn(move || encode_one_parity_from_payload(payload, k, shard_len, row)));
            }
            let mut shs = Vec::with_capacity(k + m);
            let mut crcs = Vec::with_capacity(k + m);
            for h in handles {
                let (s, c) = h.join().unwrap_or_else(|_| (vec![0u8; shard_len], 0));
                shs.push(s);
                crcs.push(c);
            }
            (shs, crcs)
        })
    } else {
        let mut shs = Vec::with_capacity(k + m);
        let mut crcs = Vec::with_capacity(k + m);
        for i in 0..k {
            let (s, c) = copy_one_data_shard(payload, i, shard_len);
            shs.push(s);
            crcs.push(c);
        }
        for r in 0..m {
            let (s, c) = encode_one_parity_from_payload(payload, k, shard_len, &mat[k + r]);
            shs.push(s);
            crcs.push(c);
        }
        (shs, crcs)
    };
    Ok(EcEncodedStripe { data_shards, parity_shards, orig_len: payload.len(), shard_len, shards, shard_crcs })
}

/// Reconstruct the exact `orig_len` payload from any `>= k` valid shards (auto-healing bit-rot).
pub fn rs_reconstruct_stripe(
    data_shards: u8,
    parity_shards: u8,
    orig_len: usize,
    shards: &mut [Option<Vec<u8>>],
    expected_crcs: Option<&[u32]>,
) -> ExtentResult<Vec<u8>> {
    rs_reconstruct_stripe_opts(data_shards, parity_shards, orig_len, shards, expected_crcs, false)
}

/// Internal reconstruct helper allowing callers that already verified input shard CRC32Cs
/// (e.g. `tiering::read_one_ec_stripe`) to avoid duplicate CRC passes while still verifying
/// every newly reconstructed shard against `expected_crcs`.
pub(crate) fn rs_reconstruct_stripe_opts(
    data_shards: u8,
    parity_shards: u8,
    orig_len: usize,
    shards: &mut [Option<Vec<u8>>],
    expected_crcs: Option<&[u32]>,
    inputs_crc_verified: bool,
) -> ExtentResult<Vec<u8>> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    if shards.len() != k + m {
        return Err(ExtentError::InvalidArg("shard slice length mismatch".into()));
    }
    let shard_len = orig_len.div_ceil(k).max(1);

    for (idx, slot) in shards.iter_mut().enumerate() {
        let bad = match slot {
            Some(buf) if buf.len() != shard_len => true,
            Some(buf) if !inputs_crc_verified => expected_crcs
                .and_then(|crcs| crcs.get(idx).copied())
                .is_some_and(|want| extent_crc32c(buf) != want),
            _ => false,
        };
        if bad {
            *slot = None;
        }
    }

    let present: Vec<usize> = shards.iter().enumerate().filter_map(|(i, s)| s.is_some().then_some(i)).collect();
    if present.len() < k {
        return Err(ExtentError::QuorumFailed {
            acked: present.len(),
            needed: k,
            detail: format!("insufficient valid EC shards ({}/{k})", present.len()),
        });
    }

    let missing_data: Vec<usize> = (0..k).filter(|&i| shards[i].is_none()).collect();
    if !missing_data.is_empty() {
        let mat = build_cauchy_matrix(k, m);
        let chosen = &present[..k];
        let sub: Vec<Vec<u8>> = chosen.iter().map(|&r| mat[r].clone()).collect();
        let inv = invert_matrix(sub)?;
        let src_refs: Vec<&[u8]> = chosen.iter().filter_map(|&idx| shards[idx].as_deref()).collect();
        if src_refs.len() != k {
            return Err(ExtentError::Protocol("missing chosen shard".into()));
        }
        let recovered: Vec<(Vec<u8>, u32)> = if shard_len >= EC_PAR_MIN_SHARD && missing_data.len() > 1 {
            std::thread::scope(|sc| {
                let hs: Vec<_> = missing_data
                    .iter()
                    .map(|&d| {
                        let row = inv[d].as_slice();
                        let sref = src_refs.as_slice();
                        sc.spawn(move || {
                            let mut dst = vec![0u8; shard_len];
                            let mut crc = 0xFFFF_FFFFu32;
                            let mut off = 0usize;
                            while off < shard_len {
                                let end = (off + EC_L1_TILE).min(shard_len);
                                let dslice = &mut dst[off..end];
                                for (c, s) in sref.iter().enumerate() {
                                    if c == 0 {
                                        gf_mul_set_slice(dslice, &s[off..end], row[0]);
                                    } else {
                                        gf_mul_add_slice(dslice, &s[off..end], row[c]);
                                    }
                                }
                                crc = crate::kafka::record::crc32c_update(crc, dslice);
                                off = end;
                            }
                            (dst, !crc)
                        })
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap_or_else(|_| (vec![0u8; shard_len], 0))).collect()
            })
        } else {
            let coeff_refs: Vec<&[u8]> = missing_data.iter().map(|&d| inv[d].as_slice()).collect();
            let mut recs: Vec<Vec<u8>> = (0..missing_data.len()).map(|_| vec![0u8; shard_len]).collect();
            mul_matrix_parallel(&mut recs, &src_refs, &coeff_refs, shard_len);
            recs.into_iter().map(|b| { let c = extent_crc32c(&b); (b, c) }).collect()
        };
        for (d_idx, (buf, got_crc)) in missing_data.into_iter().zip(recovered) {
            if let Some(want) = expected_crcs.and_then(|crcs| crcs.get(d_idx).copied()) {
                if got_crc != want {
                    return Err(ExtentError::ChecksumMismatch {
                        extent_id: d_idx as u64, offset: 0, expected: want, actual: got_crc,
                    });
                }
            }
            shards[d_idx] = Some(buf);
        }
    }

    let mut out = vec![0u8; orig_len];
    if shard_len >= EC_PAR_MIN_SHARD && k > 1 {
        std::thread::scope(|sc| {
            let mut rem = out.as_mut_slice();
            for slot in shards.iter().take(k) {
                if rem.is_empty() { break; }
                let take = rem.len().min(shard_len);
                let (head, tail) = rem.split_at_mut(take);
                rem = tail;
                if let Some(buf) = slot.as_deref() {
                    sc.spawn(move || head.copy_from_slice(&buf[..take]));
                }
            }
        });
    } else {
        let mut pos = 0usize;
        for slot in shards.iter().take(k) {
            let Some(buf) = slot.as_ref() else {
                return Err(ExtentError::Protocol("data shard missing after decode".into()));
            };
            let take = orig_len.saturating_sub(pos).min(buf.len());
            if take == 0 { break; }
            out[pos..pos + take].copy_from_slice(&buf[..take]);
            pos += take;
        }
    }
    Ok(out)
}

/// Zero-intermediate-allocation stripe reconstruction directly into `dst[0..rel_end-rel_start]` (`24-3`).
/// For full-stripe reads (`rel_start == 0 && rel_end == orig_len`), recovers missing data shards
/// directly into `dst` without allocating any intermediate `1 MiB` or `256 KiB` buffers!
#[allow(clippy::too_many_arguments)]
pub(crate) fn rs_reconstruct_stripe_into_slice(
    data_shards: u8,
    parity_shards: u8,
    orig_len: usize,
    rel_start: usize,
    rel_end: usize,
    shards: &mut [Option<Vec<u8>>],
    expected_crcs: Option<&[u32]>,
    inputs_crc_verified: bool,
    dst: &mut [u8],
) -> ExtentResult<()> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    if shards.len() != k + m || dst.len() != rel_end.saturating_sub(rel_start) {
        return Err(ExtentError::InvalidArg("shard or dst slice length mismatch".into()));
    }
    let shard_len = orig_len.div_ceil(k).max(1);
    for (idx, slot) in shards.iter_mut().enumerate() {
        let bad = match slot {
            Some(buf) if buf.len() != shard_len => true,
            Some(buf) if !inputs_crc_verified => expected_crcs
                .and_then(|crcs| crcs.get(idx).copied())
                .is_some_and(|want| extent_crc32c(buf) != want),
            _ => false,
        };
        if bad { *slot = None; }
    }
    let present: Vec<usize> = shards.iter().enumerate().filter_map(|(i, s)| s.is_some().then_some(i)).collect();
    if present.len() < k {
        return Err(ExtentError::QuorumFailed {
            acked: present.len(), needed: k,
            detail: format!("insufficient valid EC shards ({}/{k})", present.len()),
        });
    }
    // Fast direct-into-dst path for full-stripe reads with exact k-aligned orig_len!
    let full_aligned = rel_start == 0 && rel_end == orig_len && orig_len == k * shard_len;
    let missing_data: Vec<usize> = (0..k).filter(|&i| shards[i].is_none()).collect();
    if full_aligned {
        if !missing_data.is_empty() {
            let mat = build_cauchy_matrix(k, m);
            let chosen = &present[..k];
            let sub: Vec<Vec<u8>> = chosen.iter().map(|&r| mat[r].clone()).collect();
            let inv = invert_matrix(sub)?;
            let src_refs: Vec<&[u8]> = chosen.iter().filter_map(|&idx| shards[idx].as_deref()).collect();
            for &d_idx in &missing_data {
                let target = &mut dst[d_idx * shard_len..(d_idx + 1) * shard_len];
                let row = inv[d_idx].as_slice();
                let mut crc = 0xFFFF_FFFFu32;
                let mut off = 0usize;
                while off < shard_len {
                    let end = (off + EC_L1_TILE).min(shard_len);
                    let t = &mut target[off..end];
                    for (c, s) in src_refs.iter().enumerate() {
                        if c == 0 {
                            gf_mul_set_slice(t, &s[off..end], row[0]);
                        } else {
                            gf_mul_add_slice(t, &s[off..end], row[c]);
                        }
                    }
                    crc = crate::kafka::record::crc32c_update(crc, t);
                    off = end;
                }
                if let Some(want) = expected_crcs.and_then(|crcs| crcs.get(d_idx).copied()) {
                    let got = !crc;
                    if got != want {
                        return Err(ExtentError::ChecksumMismatch {
                            extent_id: d_idx as u64, offset: 0, expected: want, actual: got,
                        });
                    }
                }
            }
        }
        for (d_idx, slot) in shards.iter().enumerate().take(k) {
            if let Some(buf) = slot.as_deref() {
                dst[d_idx * shard_len..(d_idx + 1) * shard_len].copy_from_slice(buf);
            }
        }
        return Ok(());
    }
    let dec = rs_reconstruct_stripe_opts(
        data_shards, parity_shards, orig_len, shards, expected_crcs, inputs_crc_verified,
    )?;
    dst.copy_from_slice(&dec[rel_start..rel_end]);
    Ok(())
}
