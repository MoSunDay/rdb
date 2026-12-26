//! Pure-Rust GF(2^8) Cauchy Reed-Solomon erasure coding (`RS 4+2`, `RS 6+3`, custom) (`22-5`).
//!
//! - Zero external C/FFI dependencies; systematic Cauchy generator matrix guarantees
//!   every `k x k` submatrix is invertible for any `k + m <= 256`.
//! - Hardware-accelerated AVX2 / SSSE3 nibble-split `pshufb` multiply-accumulate
//!   (`32B`/`16B` per vector step) with portable scalar lookup fallback.
//! - Per-shard CRC32C verification automatically turns silent bit-rot into an erasure
//!   and reconstructs the intact payload as long as at least `k` valid shards survive.

use std::sync::OnceLock;

use super::types::{extent_crc32c, ExtentError, ExtentResult};

/// Primitive polynomial for GF(2^8): x^8 + x^4 + x^3 + x^2 + 1 (`0x11D`).
const GF_POLY: u16 = 0x11D;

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
unsafe fn gf_mul_add_avx2(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16]) {
    use std::arch::x86_64::{
        __m128i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256, _mm_loadu_si128,
    };
    let lo128 = _mm_loadu_si128(lo.as_ptr().cast::<__m128i>());
    let hi128 = _mm_loadu_si128(hi.as_ptr().cast::<__m128i>());
    let vlo = _mm256_broadcastsi128_si256(lo128);
    let vhi = _mm256_broadcastsi128_si256(hi128);
    let mask = _mm256_set1_epi8(0x0F);

    let len = dst.len().min(src.len());
    let mut i = 0usize;
    while i + 32 <= len {
        let s = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let d = _mm256_loadu_si256(dst.as_ptr().add(i).cast());
        let s_lo = _mm256_and_si256(s, mask);
        let s_hi = _mm256_and_si256(_mm256_srli_epi16(s, 4), mask);
        let prod = _mm256_xor_si256(_mm256_shuffle_epi8(vlo, s_lo), _mm256_shuffle_epi8(vhi, s_hi));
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
        let s_lo = _mm_and_si128(s, mask);
        let s_hi = _mm_and_si128(_mm_srli_epi16(s, 4), mask);
        let prod = _mm_xor_si128(_mm_shuffle_epi8(vlo, s_lo), _mm_shuffle_epi8(vhi, s_hi));
        _mm_storeu_si128(dst.as_mut_ptr().add(i).cast(), _mm_xor_si128(d, prod));
        i += 16;
    }
    while i < len {
        let v = *src.get_unchecked(i);
        *dst.get_unchecked_mut(i) ^= lo[(v & 0x0F) as usize] ^ hi[(v >> 4) as usize];
        i += 1;
    }
}

/// Vectorized GF(2^8) multiply-accumulate: `dst[i] ^= gf_mul(coeff, src[i])`.
pub fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    let len = dst.len().min(src.len());
    if coeff == 1 {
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

/// Encode `payload` into `k` systematic data shards + `m` Cauchy parity shards with per-shard CRC32C.
pub fn rs_encode_stripe(data_shards: u8, parity_shards: u8, payload: &[u8]) -> ExtentResult<EcEncodedStripe> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    let shard_len = payload.len().div_ceil(k).max(1);
    let mut shards = Vec::with_capacity(k + m);
    for i in 0..k {
        let mut s = vec![0u8; shard_len];
        let start = i * shard_len;
        if start < payload.len() {
            let take = (payload.len() - start).min(shard_len);
            s[..take].copy_from_slice(&payload[start..start + take]);
        }
        shards.push(s);
    }
    let mat = build_cauchy_matrix(k, m);
    for r in 0..m {
        let mut parity = vec![0u8; shard_len];
        for c in 0..k {
            gf_mul_add_slice(&mut parity, &shards[c], mat[k + r][c]);
        }
        shards.push(parity);
    }
    let shard_crcs: Vec<u32> = shards.iter().map(|s| extent_crc32c(s)).collect();
    Ok(EcEncodedStripe {
        data_shards,
        parity_shards,
        orig_len: payload.len(),
        shard_len,
        shards,
        shard_crcs,
    })
}

/// Reconstruct the exact `orig_len` payload from any `>= k` valid shards (auto-healing bit-rot).
pub fn rs_reconstruct_stripe(
    data_shards: u8,
    parity_shards: u8,
    orig_len: usize,
    shards: &mut [Option<Vec<u8>>],
    expected_crcs: Option<&[u32]>,
) -> ExtentResult<Vec<u8>> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    if shards.len() != k + m {
        return Err(ExtentError::InvalidArg("shard slice length mismatch".into()));
    }
    let shard_len = orig_len.div_ceil(k).max(1);

    for (idx, slot) in shards.iter_mut().enumerate() {
        let bad = match slot {
            Some(buf) if buf.len() != shard_len => true,
            Some(buf) => expected_crcs
                .and_then(|crcs| crcs.get(idx).copied())
                .is_some_and(|want| extent_crc32c(buf) != want),
            None => false,
        };
        if bad {
            *slot = None;
        }
    }

    let present: Vec<usize> = shards
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.is_some().then_some(i))
        .collect();
    if present.len() < k {
        return Err(ExtentError::QuorumFailed {
            acked: present.len(),
            needed: k,
            detail: format!("insufficient valid EC shards ({}/{k})", present.len()),
        });
    }

    let all_data_ok = (0..k).all(|i| shards[i].is_some());
    if !all_data_ok {
        let mat = build_cauchy_matrix(k, m);
        let chosen = &present[..k];
        let sub: Vec<Vec<u8>> = chosen.iter().map(|&r| mat[r].clone()).collect();
        let inv = invert_matrix(sub)?;
        let sources: Vec<Vec<u8>> = chosen
            .iter()
            .filter_map(|&idx| shards[idx].clone())
            .collect();
        if sources.len() != k {
            return Err(ExtentError::Protocol("missing chosen shard".into()));
        }
        for d_idx in 0..k {
            if shards[d_idx].is_some() {
                continue;
            }
            let mut recovered = vec![0u8; shard_len];
            for (c, src) in sources.iter().enumerate() {
                gf_mul_add_slice(&mut recovered, src, inv[d_idx][c]);
            }
            if let Some(want) = expected_crcs.and_then(|crcs| crcs.get(d_idx).copied()) {
                let got = extent_crc32c(&recovered);
                if got != want {
                    return Err(ExtentError::ChecksumMismatch {
                        extent_id: d_idx as u64,
                        offset: 0,
                        expected: want,
                        actual: got,
                    });
                }
            }
            shards[d_idx] = Some(recovered);
        }
    }

    let mut out = Vec::with_capacity(orig_len);
    for slot in shards.iter().take(k) {
        let Some(buf) = slot.as_ref() else {
            return Err(ExtentError::Protocol("data shard missing after decode".into()));
        };
        let rem = orig_len.saturating_sub(out.len());
        if rem == 0 {
            break;
        }
        out.extend_from_slice(&buf[..rem.min(buf.len())]);
    }
    Ok(out)
}
