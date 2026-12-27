//! Pure-Rust GF(2^8) Cauchy Reed-Solomon erasure coding (`RS 4+2`, `RS 6+3`, custom) (`22-5`, `24-3`, `27-3`).
//!
//! - Zero external C/FFI dependencies; systematic Cauchy generator matrix guarantees
//!   every `k x k` submatrix is invertible for any `k + m <= 256`.
//! - Cached `(k, m, present_mask)` inverted decode matrices eliminate per-stripe Gauss-Jordan overhead.
//! - 2D L1-32 KiB horizontal-sliced parallel AVX2-64B dual-output decode + fused SSE4.2 CRC32C
//!   direct-into-output writes across `min(8, cores)` persistent workers (zero `memset(0)`, zero extra copy).

use super::erasure_matrix::{cached_cauchy_matrix, cached_decode_inverse};
use super::erasure_simd::{gf_mul_add_2_slice, gf_mul_set_2_slice};
use super::par_pool::{effective_par_lanes, run_par_batch_lanes, run_par_mut_lanes, MAX_EC_PAR_LANES};
use super::types::{extent_crc32c, extent_crc32c_combine, ExtentError, ExtentResult};

pub use super::erasure_simd::{gf_inv, gf_mul, gf_mul_add_slice, gf_mul_set_slice};

const EC_L1_TILE: usize = 32 * 1024;
const EC_PAR_MIN_SHARD: usize = 256 * 1024;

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

fn validate_params(k: u8, m: u8) -> ExtentResult<(usize, usize)> {
    if k == 0 || m == 0 || usize::from(k) + usize::from(m) > 255 {
        return Err(ExtentError::InvalidArg(format!("invalid RS({k},{m}) parameters")));
    }
    Ok((usize::from(k), usize::from(m)))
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

/// Apply dual-output AVX2-64B GF multiply-set/add across `dst_rows` from `srcs[..k]` for one L1 tile.
#[inline]
fn mul_tile_multi_dst(dst_rows: &mut [&mut [u8]], srcs: &[&[u8]], coeffs: &[&[u8]], tile_off: usize, tile_end: usize) {
    let n_dst = dst_rows.len();
    for (c, src) in srcs.iter().enumerate() {
        let st = &src[tile_off..tile_end];
        let mut r = 0usize;
        while r + 2 <= n_dst {
            let (left, right) = dst_rows.split_at_mut(r + 1);
            if c == 0 {
                gf_mul_set_2_slice(left[r], right[0], st, coeffs[r][0], coeffs[r + 1][0]);
            } else {
                gf_mul_add_2_slice(left[r], right[0], st, coeffs[r][c], coeffs[r + 1][c]);
            }
            r += 2;
        }
        if r < n_dst {
            if c == 0 {
                gf_mul_set_slice(dst_rows[r], st, coeffs[r][0]);
            } else {
                gf_mul_add_slice(dst_rows[r], st, coeffs[r][c]);
            }
        }
    }
}

/// Encode `payload` into `k` systematic data shards + `m` Cauchy parity shards with per-shard CRC32C.
/// Uses balanced 2D L1-32 KiB horizontal bands + dual-output AVX2-64B parity generation across `min(8, cores)`
/// persistent workers so both `RS(4,2)` and `RS(6,3)` scale linearly without shard-count imbalance (`27-3`).
pub fn rs_encode_stripe(data_shards: u8, parity_shards: u8, payload: &[u8]) -> ExtentResult<EcEncodedStripe> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    let shard_len = payload.len().div_ceil(k).max(1);
    let mat = cached_cauchy_matrix(k, m);
    let total = k + m;
    #[allow(clippy::uninit_vec)]
    let mut shards: Vec<Vec<u8>> = (0..total).map(|_| {
        let mut v = Vec::with_capacity(shard_len);
        unsafe { v.set_len(shard_len); }
        v
    }).collect();

    let n_bands = if shard_len >= EC_PAR_MIN_SHARD {
        effective_par_lanes(MAX_EC_PAR_LANES).min(shard_len.div_ceil(EC_L1_TILE).max(1))
    } else {
        1
    };
    let band_step = shard_len.div_ceil(n_bands).div_ceil(EC_L1_TILE) * EC_L1_TILE;
    let mut bands: Vec<(usize, usize)> = Vec::with_capacity(n_bands);
    let mut b_off = 0usize;
    while b_off < shard_len {
        let b_end = (b_off + band_step).min(shard_len);
        bands.push((b_off, b_end));
        b_off = b_end;
    }
    let shard_ptrs: Vec<usize> = shards.iter_mut().map(|v| v.as_mut_ptr() as usize).collect();
    let coeff_rows: Vec<&[u8]> = (0..m).map(|p| mat[k + p].as_slice()).collect();

    let band_crcs: Vec<(usize, Vec<u32>)> = run_par_batch_lanes(&bands, MAX_EC_PAR_LANES, |&(b0, b1)| {
        let mut crcs = vec![0xFFFF_FFFFu32; total];
        let mut off = b0;
        while off < b1 {
            let end = (off + EC_L1_TILE).min(b1);
            let tlen = end - off;
            let mut src_ptrs: Vec<(*const u8, usize)> = Vec::with_capacity(k);
            for d in 0..k {
                let dst = unsafe { std::slice::from_raw_parts_mut((shard_ptrs[d] as *mut u8).add(off), tlen) };
                let p0 = d * shard_len + off;
                if p0 + tlen <= payload.len() {
                    let s = &payload[p0..p0 + tlen];
                    dst.copy_from_slice(s);
                    src_ptrs.push((s.as_ptr(), tlen));
                } else {
                    if p0 < payload.len() {
                        let avail = payload.len() - p0;
                        dst[..avail].copy_from_slice(&payload[p0..payload.len()]);
                        dst[avail..].fill(0);
                    } else {
                        dst.fill(0);
                    }
                    src_ptrs.push((dst.as_ptr(), tlen));
                }
                crcs[d] = crate::kafka::record::crc32c_update(crcs[d], dst);
            }
            let mut parity_dsts: Vec<&mut [u8]> = (0..m)
                .map(|p| unsafe { std::slice::from_raw_parts_mut((shard_ptrs[k + p] as *mut u8).add(off), tlen) })
                .collect();
            let srcs: Vec<&[u8]> = src_ptrs.iter().map(|&(p, l)| unsafe { std::slice::from_raw_parts(p, l) }).collect();
            mul_tile_multi_dst(&mut parity_dsts, &srcs, &coeff_rows, 0, tlen);
            for (p, dst) in parity_dsts.iter().enumerate() {
                crcs[k + p] = crate::kafka::record::crc32c_update(crcs[k + p], dst);
            }
            off = end;
        }
        (b1 - b0, crcs.into_iter().map(|c| !c).collect())
    });

    let mut shard_crcs = vec![0u32; total];
    for (bi, (blen, bc)) in band_crcs.into_iter().enumerate() {
        for (acc, c) in shard_crcs.iter_mut().zip(bc) {
            *acc = if bi == 0 { c } else { extent_crc32c_combine(*acc, c, blen) };
        }
    }
    Ok(EcEncodedStripe { data_shards, parity_shards, orig_len: payload.len(), shard_len, shards, shard_crcs })
}

/// Validate input shard lengths & CRC32Cs (parallelized across persistent workers for large shards).
fn filter_valid_shards(
    shards: &mut [Option<Vec<u8>>],
    shard_len: usize,
    expected_crcs: Option<&[u32]>,
    inputs_crc_verified: bool,
) {
    if !inputs_crc_verified && expected_crcs.is_some() && shard_len >= EC_PAR_MIN_SHARD {
        let crcs = expected_crcs.unwrap_or(&[]);
        let mut checks: Vec<_> = shards
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.as_deref(), crcs.get(i).copied()))
            .collect();
        let bads = run_par_batch_lanes(&checks, MAX_EC_PAR_LANES, |&(_, buf_opt, want_opt)| {
            match buf_opt {
                Some(b) if b.len() != shard_len => true,
                Some(b) => want_opt.is_some_and(|w| extent_crc32c(b) != w),
                None => false,
            }
        });
        checks.clear();
        for (slot, is_bad) in shards.iter_mut().zip(bads) {
            if is_bad { *slot = None; }
        }
        return;
    }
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
}

/// 2D horizontal-sliced parallel AVX2-64B decode + present-shard copy straight into `dst[0..orig_len]`.
/// Splits `[0..shard_len]` into L1-aligned bands across up to `min(8, cores)` persistent workers,
/// combining per-band CRC32Cs in O(1) via `extent_crc32c_combine` (`27-3`).
#[allow(clippy::too_many_arguments)]
fn reconstruct_full_into_2d(
    k: usize,
    shard_len: usize,
    orig_len: usize,
    shards: &[Option<Vec<u8>>],
    missing_data: &[usize],
    src_refs: &[&[u8]],
    coeff_rows: &[&[u8]],
    expected_crcs: Option<&[u32]>,
    dst: &mut [u8],
) -> ExtentResult<()> {
    let n_miss = missing_data.len();
    let lanes = if shard_len >= EC_PAR_MIN_SHARD { effective_par_lanes(MAX_EC_PAR_LANES) } else { 1 };
    let band_len = if lanes > 1 {
        shard_len.div_ceil(lanes).div_ceil(EC_L1_TILE) * EC_L1_TILE
    } else {
        shard_len
    };
    let mut bands: Vec<(usize, usize)> = Vec::with_capacity(lanes);
    let mut pos = 0usize;
    while pos < shard_len {
        let end = (pos + band_len).min(shard_len);
        bands.push((pos, end));
        pos = end;
    }

    // Disjoint horizontal output slices per band across all `k` data shards:
    // SAFETY: Every `(d_idx, b0..b1)` occupies a strictly disjoint sub-range `[d_idx*shard_len + b0 .. d_idx*shard_len + b1]` of `dst`.
    let dst_base = dst.as_mut_ptr() as usize;
    let mut band_jobs: Vec<(usize, usize)> = bands.clone();

    let run_band = |&(b0, b1): &(usize, usize)| -> Vec<u32> {
        let mut band_crcs = vec![0xFFFF_FFFFu32; n_miss];
        let mut scratch_tail: Vec<[u8; EC_L1_TILE]> = Vec::new();
        let mut off = b0;
        while off < b1 {
            let end = (off + EC_L1_TILE).min(b1);
            let tlen = end - off;
            if n_miss > 0 {
                // Check if any missing shard overflows `orig_len` in this tile (partial unaligned last shard).
                let need_tail = missing_data.iter().any(|&d| d * shard_len + end > orig_len);
                if !need_tail {
                    let mut tile_dsts: Vec<&mut [u8]> = Vec::with_capacity(n_miss);
                    for &d in missing_data {
                        let ptr = (dst_base + d * shard_len + off) as *mut u8;
                        tile_dsts.push(unsafe { std::slice::from_raw_parts_mut(ptr, tlen) });
                    }
                    mul_tile_multi_dst(&mut tile_dsts, src_refs, coeff_rows, off, end);
                    for (mi, sl) in tile_dsts.iter().enumerate() {
                        band_crcs[mi] = crate::kafka::record::crc32c_update(band_crcs[mi], sl);
                    }
                } else {
                    if scratch_tail.len() < n_miss {
                        scratch_tail.resize(n_miss, [0u8; EC_L1_TILE]);
                    }
                    let mut tile_dsts: Vec<&mut [u8]> = scratch_tail.iter_mut().take(n_miss).map(|b| &mut b[..tlen]).collect();
                    mul_tile_multi_dst(&mut tile_dsts, src_refs, coeff_rows, off, end);
                    for (mi, (&d, sl)) in missing_data.iter().zip(tile_dsts.iter()).enumerate() {
                        band_crcs[mi] = crate::kafka::record::crc32c_update(band_crcs[mi], sl);
                        let g0 = d * shard_len + off;
                        if g0 < orig_len {
                            let copy_n = (orig_len - g0).min(tlen);
                            let ptr = (dst_base + g0) as *mut u8;
                            unsafe { std::slice::from_raw_parts_mut(ptr, copy_n).copy_from_slice(&sl[..copy_n]); }
                        }
                    }
                }
            }
            // Copy present systematic data shards for this L1 tile while cache lines are hot.
            for (d, slot) in shards.iter().enumerate().take(k) {
                if let Some(buf) = slot.as_deref() {
                    let g0 = d * shard_len + off;
                    if g0 < orig_len {
                        let copy_n = (orig_len - g0).min(tlen);
                        let ptr = (dst_base + g0) as *mut u8;
                        unsafe { std::slice::from_raw_parts_mut(ptr, copy_n).copy_from_slice(&buf[off..off + copy_n]); }
                    }
                }
            }
            off = end;
        }
        for c in &mut band_crcs { *c = !*c; }
        band_crcs
    };

    let all_band_crcs: Vec<Vec<u32>> = if band_jobs.len() > 1 {
        run_par_mut_lanes(&mut band_jobs, MAX_EC_PAR_LANES, |b| run_band(b))
    } else {
        band_jobs.iter().map(run_band).collect()
    };

    if let Some(crcs) = expected_crcs {
        for (mi, &d_idx) in missing_data.iter().enumerate() {
            if let Some(&want) = crcs.get(d_idx) {
                let mut combined = 0u32;
                for ((b0, b1), bcrcs) in bands.iter().zip(all_band_crcs.iter()) {
                    combined = extent_crc32c_combine(combined, bcrcs[mi], b1 - b0);
                }
                if combined != want {
                    return Err(ExtentError::ChecksumMismatch {
                        extent_id: d_idx as u64, offset: 0, expected: want, actual: combined,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Reconstruct the exact `orig_len` payload from any `>= k` valid shards (auto-healing bit-rot).
pub fn rs_reconstruct_stripe(
    data_shards: u8, parity_shards: u8, orig_len: usize,
    shards: &mut [Option<Vec<u8>>], expected_crcs: Option<&[u32]>,
) -> ExtentResult<Vec<u8>> {
    rs_reconstruct_stripe_opts(data_shards, parity_shards, orig_len, shards, expected_crcs, false)
}

pub(crate) fn rs_reconstruct_stripe_opts(
    data_shards: u8, parity_shards: u8, orig_len: usize,
    shards: &mut [Option<Vec<u8>>], expected_crcs: Option<&[u32]>, inputs_crc_verified: bool,
) -> ExtentResult<Vec<u8>> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    if shards.len() != k + m {
        return Err(ExtentError::InvalidArg("shard slice length mismatch".into()));
    }
    let shard_len = orig_len.div_ceil(k).max(1);
    filter_valid_shards(shards, shard_len, expected_crcs, inputs_crc_verified);

    let present: Vec<usize> = shards.iter().enumerate().filter_map(|(i, s)| s.is_some().then_some(i)).collect();
    if present.len() < k {
        return Err(ExtentError::QuorumFailed {
            acked: present.len(), needed: k,
            detail: format!("insufficient valid EC shards ({}/{k})", present.len()),
        });
    }
    let missing_data: Vec<usize> = (0..k).filter(|&i| shards[i].is_none()).collect();
    let inv_arc = if !missing_data.is_empty() {
        Some(cached_decode_inverse(k, m, &present[..k])?)
    } else {
        None
    };
    let src_refs: Vec<&[u8]> = if !missing_data.is_empty() {
        present[..k].iter().filter_map(|&idx| shards[idx].as_deref()).collect()
    } else {
        Vec::new()
    };
    let coeff_rows: Vec<&[u8]> = match &inv_arc {
        Some(inv) => missing_data.iter().map(|&d| inv[d].as_slice()).collect(),
        None => Vec::new(),
    };

    // Zero-`memset` allocation: `reconstruct_full_into_2d` strictly overwrites all `0..orig_len` bytes.
    #[allow(clippy::uninit_vec)]
    let mut out = {
        let mut v = Vec::with_capacity(orig_len);
        unsafe { v.set_len(orig_len); }
        v
    };
    reconstruct_full_into_2d(k, shard_len, orig_len, shards, &missing_data, &src_refs, &coeff_rows, expected_crcs, &mut out)?;
    Ok(out)
}

/// Zero-intermediate-allocation stripe reconstruction directly into `dst[0..rel_end-rel_start]` (`24-3` / `27-3`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn rs_reconstruct_stripe_into_slice(
    data_shards: u8, parity_shards: u8, orig_len: usize, rel_start: usize, rel_end: usize,
    shards: &mut [Option<Vec<u8>>], expected_crcs: Option<&[u32]>, inputs_crc_verified: bool, dst: &mut [u8],
) -> ExtentResult<()> {
    let (k, m) = validate_params(data_shards, parity_shards)?;
    if shards.len() != k + m || dst.len() != rel_end.saturating_sub(rel_start) {
        return Err(ExtentError::InvalidArg("shard or dst slice length mismatch".into()));
    }
    let shard_len = orig_len.div_ceil(k).max(1);
    filter_valid_shards(shards, shard_len, expected_crcs, inputs_crc_verified);

    let present: Vec<usize> = shards.iter().enumerate().filter_map(|(i, s)| s.is_some().then_some(i)).collect();
    if present.len() < k {
        return Err(ExtentError::QuorumFailed {
            acked: present.len(), needed: k,
            detail: format!("insufficient valid EC shards ({}/{k})", present.len()),
        });
    }
    if rel_start == 0 && rel_end == orig_len {
        let missing_data: Vec<usize> = (0..k).filter(|&i| shards[i].is_none()).collect();
        let inv_arc = if !missing_data.is_empty() {
            Some(cached_decode_inverse(k, m, &present[..k])?)
        } else {
            None
        };
        let src_refs: Vec<&[u8]> = if !missing_data.is_empty() {
            present[..k].iter().filter_map(|&idx| shards[idx].as_deref()).collect()
        } else {
            Vec::new()
        };
        let coeff_rows: Vec<&[u8]> = match &inv_arc {
            Some(inv) => missing_data.iter().map(|&d| inv[d].as_slice()).collect(),
            None => Vec::new(),
        };
        return reconstruct_full_into_2d(k, shard_len, orig_len, shards, &missing_data, &src_refs, &coeff_rows, expected_crcs, dst);
    }
    let dec = rs_reconstruct_stripe_opts(data_shards, parity_shards, orig_len, shards, expected_crcs, true)?;
    dst.copy_from_slice(&dec[rel_start..rel_end]);
    Ok(())
}
