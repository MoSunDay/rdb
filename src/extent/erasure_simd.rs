//! GF(2^8) lookup tables and AVX2/SSSE3 SIMD slice kernels for Reed-Solomon EC (`26-1`).

use std::sync::OnceLock;

/// Primitive polynomial for GF(2^8): x^8 + x^4 + x^3 + x^2 + 1 (`0x11D`).
const GF_POLY: u16 = 0x11D;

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


/// Dual-output 64B-unrolled AVX2 GF(2^8) multiply-store: loads `src` ONCE for 2 destinations (`27-3`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_mul_set_2_avx2(
    d0: &mut [u8], d1: &mut [u8], src: &[u8],
    lo0: &[u8; 16], hi0: &[u8; 16], lo1: &[u8; 16], hi1: &[u8; 16],
) {
    use std::arch::x86_64::{
        __m128i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256, _mm_loadu_si128, _mm_prefetch, _MM_HINT_T0,
    };
    let vlo0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(lo0.as_ptr().cast::<__m128i>()));
    let vhi0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(hi0.as_ptr().cast::<__m128i>()));
    let vlo1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(lo1.as_ptr().cast::<__m128i>()));
    let vhi1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(hi1.as_ptr().cast::<__m128i>()));
    let mask = _mm256_set1_epi8(0x0F);
    let len = src.len().min(d0.len()).min(d1.len());
    let mut i = 0usize;
    while i + 64 <= len {
        if i + 512 < len { _mm_prefetch(src.as_ptr().add(i + 512).cast(), _MM_HINT_T0); }
        let s0 = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let s1 = _mm256_loadu_si256(src.as_ptr().add(i + 32).cast());
        let s0_lo = _mm256_and_si256(s0, mask);
        let s0_hi = _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask);
        let s1_lo = _mm256_and_si256(s1, mask);
        let s1_hi = _mm256_and_si256(_mm256_srli_epi16(s1, 4), mask);
        _mm256_storeu_si256(d0.as_mut_ptr().add(i).cast(), _mm256_xor_si256(_mm256_shuffle_epi8(vlo0, s0_lo), _mm256_shuffle_epi8(vhi0, s0_hi)));
        _mm256_storeu_si256(d0.as_mut_ptr().add(i + 32).cast(), _mm256_xor_si256(_mm256_shuffle_epi8(vlo0, s1_lo), _mm256_shuffle_epi8(vhi0, s1_hi)));
        _mm256_storeu_si256(d1.as_mut_ptr().add(i).cast(), _mm256_xor_si256(_mm256_shuffle_epi8(vlo1, s0_lo), _mm256_shuffle_epi8(vhi1, s0_hi)));
        _mm256_storeu_si256(d1.as_mut_ptr().add(i + 32).cast(), _mm256_xor_si256(_mm256_shuffle_epi8(vlo1, s1_lo), _mm256_shuffle_epi8(vhi1, s1_hi)));
        i += 64;
    }
    while i < len {
        let v = *src.get_unchecked(i);
        *d0.get_unchecked_mut(i) = lo0[(v & 0x0F) as usize] ^ hi0[(v >> 4) as usize];
        *d1.get_unchecked_mut(i) = lo1[(v & 0x0F) as usize] ^ hi1[(v >> 4) as usize];
        i += 1;
    }
}

/// Dual-output 64B-unrolled AVX2 GF(2^8) multiply-accumulate: loads `src` ONCE for 2 destinations (`27-3`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_mul_add_2_avx2(
    d0: &mut [u8], d1: &mut [u8], src: &[u8],
    lo0: &[u8; 16], hi0: &[u8; 16], lo1: &[u8; 16], hi1: &[u8; 16],
) {
    use std::arch::x86_64::{
        __m128i, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_xor_si256, _mm_loadu_si128, _mm_prefetch, _MM_HINT_T0,
    };
    let vlo0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(lo0.as_ptr().cast::<__m128i>()));
    let vhi0 = _mm256_broadcastsi128_si256(_mm_loadu_si128(hi0.as_ptr().cast::<__m128i>()));
    let vlo1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(lo1.as_ptr().cast::<__m128i>()));
    let vhi1 = _mm256_broadcastsi128_si256(_mm_loadu_si128(hi1.as_ptr().cast::<__m128i>()));
    let mask = _mm256_set1_epi8(0x0F);
    let len = src.len().min(d0.len()).min(d1.len());
    let mut i = 0usize;
    while i + 64 <= len {
        if i + 512 < len { _mm_prefetch(src.as_ptr().add(i + 512).cast(), _MM_HINT_T0); }
        let s0 = _mm256_loadu_si256(src.as_ptr().add(i).cast());
        let s1 = _mm256_loadu_si256(src.as_ptr().add(i + 32).cast());
        let s0_lo = _mm256_and_si256(s0, mask);
        let s0_hi = _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask);
        let s1_lo = _mm256_and_si256(s1, mask);
        let s1_hi = _mm256_and_si256(_mm256_srli_epi16(s1, 4), mask);
        let a0 = _mm256_loadu_si256(d0.as_ptr().add(i).cast());
        let a1 = _mm256_loadu_si256(d0.as_ptr().add(i + 32).cast());
        let b0 = _mm256_loadu_si256(d1.as_ptr().add(i).cast());
        let b1 = _mm256_loadu_si256(d1.as_ptr().add(i + 32).cast());
        _mm256_storeu_si256(d0.as_mut_ptr().add(i).cast(), _mm256_xor_si256(a0, _mm256_xor_si256(_mm256_shuffle_epi8(vlo0, s0_lo), _mm256_shuffle_epi8(vhi0, s0_hi))));
        _mm256_storeu_si256(d0.as_mut_ptr().add(i + 32).cast(), _mm256_xor_si256(a1, _mm256_xor_si256(_mm256_shuffle_epi8(vlo0, s1_lo), _mm256_shuffle_epi8(vhi0, s1_hi))));
        _mm256_storeu_si256(d1.as_mut_ptr().add(i).cast(), _mm256_xor_si256(b0, _mm256_xor_si256(_mm256_shuffle_epi8(vlo1, s0_lo), _mm256_shuffle_epi8(vhi1, s0_hi))));
        _mm256_storeu_si256(d1.as_mut_ptr().add(i + 32).cast(), _mm256_xor_si256(b1, _mm256_xor_si256(_mm256_shuffle_epi8(vlo1, s1_lo), _mm256_shuffle_epi8(vhi1, s1_hi))));
        i += 64;
    }
    while i < len {
        let v = *src.get_unchecked(i);
        *d0.get_unchecked_mut(i) ^= lo0[(v & 0x0F) as usize] ^ hi0[(v >> 4) as usize];
        *d1.get_unchecked_mut(i) ^= lo1[(v & 0x0F) as usize] ^ hi1[(v >> 4) as usize];
        i += 1;
    }
}

/// Fused dual-output GF(2^8) multiply-store (`d0 = c0*src`, `d1 = c1*src`, `27-3`).
pub fn gf_mul_set_2_slice(d0: &mut [u8], d1: &mut [u8], src: &[u8], c0: u8, c1: u8) {
    let len = src.len().min(d0.len()).min(d1.len());
    #[cfg(target_arch = "x86_64")]
    if c0 > 1 && c1 > 1 && std::is_x86_feature_detected!("avx2") {
        let t = gf_tables();
        unsafe {
            gf_mul_set_2_avx2(
                &mut d0[..len], &mut d1[..len], &src[..len],
                &t.lo16[c0 as usize], &t.hi16[c0 as usize], &t.lo16[c1 as usize], &t.hi16[c1 as usize],
            );
        }
        return;
    }
    gf_mul_set_slice(&mut d0[..len], &src[..len], c0);
    gf_mul_set_slice(&mut d1[..len], &src[..len], c1);
}

/// Fused dual-output GF(2^8) multiply-accumulate (`d0 ^= c0*src`, `d1 ^= c1*src`, `27-3`).
pub fn gf_mul_add_2_slice(d0: &mut [u8], d1: &mut [u8], src: &[u8], c0: u8, c1: u8) {
    let len = src.len().min(d0.len()).min(d1.len());
    #[cfg(target_arch = "x86_64")]
    if c0 > 1 && c1 > 1 && std::is_x86_feature_detected!("avx2") {
        let t = gf_tables();
        unsafe {
            gf_mul_add_2_avx2(
                &mut d0[..len], &mut d1[..len], &src[..len],
                &t.lo16[c0 as usize], &t.hi16[c0 as usize], &t.lo16[c1 as usize], &t.hi16[c1 as usize],
            );
        }
        return;
    }
    gf_mul_add_slice(&mut d0[..len], &src[..len], c0);
    gf_mul_add_slice(&mut d1[..len], &src[..len], c1);
}
