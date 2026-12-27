//! Parallel multi-stripe LZ4 wire & snapshot chunk codec (`FLAG_LZ4_PAR`, `27-1`).
//!
//! Uses persistent `par_pool` workers + per-worker reusable thread-local scratch buffers
//! so multi-MiB compression/decompression incurs ZERO `clone`/`exit`/`mmap`/`munmap` overhead.

use std::cell::RefCell;

use super::par_pool::{run_par_batch, run_par_mut, PAR_LANES};
use super::types::{extent_crc32c, ExtentError, ExtentId, ExtentResult, MAX_EXTENT_FRAME_BYTES};

/// Wire flag bit indicating multi-stripe parallel LZ4 body encoding.
pub(crate) const FLAG_LZ4_PAR: u8 = 0x10;
const WIRE_HEADER_LEN: usize = 24;

thread_local! {
    static STRIPE_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn compress_stripe(src: &[u8]) -> Option<Vec<u8>> {
    let max_out = lz4_flex::block::get_maximum_output_size(src.len());
    STRIPE_SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        if sc.len() < max_out {
            sc.resize(max_out, 0);
        }
        let n = lz4_flex::block::compress_into(src, &mut sc[..max_out]).ok()?;
        Some(sc[..n].to_vec())
    })
}

/// Compress an `OP_APPEND_BATCH_AT` frame in parallel across up to 4 stripes if it saves >= 25%.
pub(crate) fn maybe_compress_batch_wire_par(raw_wire: &[u8]) -> Option<Vec<u8>> {
    if raw_wire.len() < WIRE_HEADER_LEN + 32 + 64 * 1024 + 4 {
        return None;
    }
    let body = &raw_wire[WIRE_HEADER_LEN..raw_wire.len() - 4];
    let sample = &body[32..(32 + 16 * 1024).min(body.len())];
    let mut probe = [0u8; 20 * 1024];
    let sample_comp = lz4_flex::block::compress_into(sample, &mut probe).ok()?;
    if sample_comp * 4 >= sample.len() * 3 {
        return None;
    }

    let n_stripes = if body.len() >= 512 * 1024 { PAR_LANES } else { 1 };
    let stripe_len = body.len().div_ceil(n_stripes);
    let slices: Vec<&[u8]> = body.chunks(stripe_len).collect();
    let actual_stripes = slices.len();
    let parts = run_par_batch(&slices, |s| compress_stripe(s));

    let mut comp_parts = Vec::with_capacity(actual_stripes);
    let mut payload_sum = 0usize;
    for p in parts {
        let v = p?;
        payload_sum += v.len();
        comp_parts.push(v);
    }
    let meta_len = 8 + actual_stripes * 8;
    let body_comp_len = meta_len + payload_sum;
    if body_comp_len * 4 >= body.len() * 3 {
        return None;
    }

    let mut out = Vec::with_capacity(WIRE_HEADER_LEN + body_comp_len + 4);
    out.extend_from_slice(&raw_wire[..WIRE_HEADER_LEN]);
    out[8] |= FLAG_LZ4_PAR;
    out[20..24].copy_from_slice(&(body_comp_len as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&(actual_stripes as u32).to_le_bytes());
    for (sl, cp) in slices.iter().zip(comp_parts.iter()) {
        out.extend_from_slice(&(sl.len() as u32).to_le_bytes());
        out.extend_from_slice(&(cp.len() as u32).to_le_bytes());
    }
    for cp in &comp_parts {
        out.extend_from_slice(cp);
    }
    let crc = extent_crc32c(&out[WIRE_HEADER_LEN..WIRE_HEADER_LEN + body_comp_len]);
    out.extend_from_slice(&crc.to_le_bytes());
    Some(out)
}

/// Parallel multi-stripe LZ4 decompression directly into reusable `decomp_buf` (zero `mmap`).
pub(crate) fn decompress_par_into(wire_body: &[u8], decomp_buf: &mut Vec<u8>) -> ExtentResult<()> {
    if wire_body.len() < 8 {
        return Err(ExtentError::Protocol("truncated lz4_par header".into()));
    }
    let total_uncomp = u32::from_le_bytes([wire_body[0], wire_body[1], wire_body[2], wire_body[3]]) as usize;
    let n_stripes = u32::from_le_bytes([wire_body[4], wire_body[5], wire_body[6], wire_body[7]]) as usize;
    if total_uncomp > MAX_EXTENT_FRAME_BYTES + 1024 || n_stripes == 0 || n_stripes > 16 {
        return Err(ExtentError::Protocol(format!("invalid lz4_par header: uncomp={total_uncomp} stripes={n_stripes}")));
    }
    let meta_len = 8 + n_stripes * 8;
    if wire_body.len() < meta_len {
        return Err(ExtentError::Protocol("truncated lz4_par table".into()));
    }

    let mut specs = Vec::with_capacity(n_stripes);
    let mut src_off = meta_len;
    let mut dst_sum = 0usize;
    for i in 0..n_stripes {
        let base = 8 + i * 8;
        let ulen = u32::from_le_bytes([wire_body[base], wire_body[base + 1], wire_body[base + 2], wire_body[base + 3]]) as usize;
        let clen = u32::from_le_bytes([wire_body[base + 4], wire_body[base + 5], wire_body[base + 6], wire_body[base + 7]]) as usize;
        let src_end = src_off.checked_add(clen).ok_or_else(|| ExtentError::Protocol("lz4_par src overflow".into()))?;
        if src_end > wire_body.len() {
            return Err(ExtentError::Protocol("truncated lz4_par stripe payload".into()));
        }
        specs.push((&wire_body[src_off..src_end], ulen));
        src_off = src_end;
        dst_sum = dst_sum.checked_add(ulen).ok_or_else(|| ExtentError::Protocol("lz4_par dst overflow".into()))?;
    }
    if dst_sum != total_uncomp {
        return Err(ExtentError::Protocol("lz4_par stripe sum mismatch".into()));
    }

    if decomp_buf.len() < total_uncomp {
        decomp_buf.resize(total_uncomp, 0);
    } else {
        decomp_buf.truncate(total_uncomp);
    }

    let mut jobs: Vec<(&[u8], &mut [u8])> = Vec::with_capacity(n_stripes);
    let mut rest = &mut decomp_buf[..total_uncomp];
    for (src, ulen) in specs {
        let (head, tail) = rest.split_at_mut(ulen);
        jobs.push((src, head));
        rest = tail;
    }

    let results = run_par_mut(&mut jobs, |(src, dst)| {
        let got = lz4_flex::block::decompress_into(src, dst)
            .map_err(|e| ExtentError::Protocol(format!("lz4_par decompress: {e}")))?;
        if got != dst.len() {
            return Err(ExtentError::Protocol("lz4_par stripe size mismatch".into()));
        }
        Ok(())
    });
    for r in results {
        r?;
    }
    Ok(())
}

/// Packed chunk descriptor returned by [`pack_snapshot_chunks_par`].
pub(crate) struct PackedSnapChunk {
    pub(crate) raw_len: u32,
    pub(crate) raw_crc: u32,
    pub(crate) stored_len: u32,
    pub(crate) stored_crc: u32,
    pub(crate) compressed: bool,
    pub(crate) data: Option<Vec<u8>>,
}

/// Parallel 4-lane chunk CRC32C + adaptive per-chunk LZ4 compression (auto-bypassed unless ratio < 75%).
pub(crate) fn pack_snapshot_chunks_par(chunks: &[&[u8]], try_lz4: bool) -> Vec<PackedSnapChunk> {
    let proc_one = |src: &[u8]| -> PackedSnapChunk {
        let raw_crc = extent_crc32c(src);
        if try_lz4 && src.len() >= 4096 {
            let max_out = lz4_flex::block::get_maximum_output_size(src.len());
            let maybe = STRIPE_SCRATCH.with(|cell| {
                let mut sc = cell.borrow_mut();
                if sc.len() < max_out {
                    sc.resize(max_out, 0);
                }
                let n = lz4_flex::block::compress_into(src, &mut sc[..max_out]).ok()?;
                if n * 4 < src.len() * 3 {
                    let stored_crc = extent_crc32c(&sc[..n]);
                    Some((n as u32, stored_crc, sc[..n].to_vec()))
                } else {
                    None
                }
            });
            if let Some((slen, scrc, data)) = maybe {
                return PackedSnapChunk {
                    raw_len: src.len() as u32, raw_crc, stored_len: slen, stored_crc: scrc,
                    compressed: true, data: Some(data),
                };
            }
        }
        PackedSnapChunk {
            raw_len: src.len() as u32, raw_crc, stored_len: src.len() as u32, stored_crc: raw_crc,
            compressed: false, data: None,
        }
    };
    run_par_batch(chunks, |s| proc_one(s))
}

/// Decompress one LZ4 snapshot chunk directly into `dst` and return `extent_crc32c(dst)`.
pub(crate) fn decompress_snap_chunk_into(comp: &[u8], dst: &mut [u8]) -> ExtentResult<u32> {
    let got = lz4_flex::block::decompress_into(comp, dst)
        .map_err(|e| ExtentError::Protocol(format!("snapshot chunk lz4 decompress: {e}")))?;
    if got != dst.len() {
        return Err(ExtentError::Protocol(format!("snapshot chunk decompress len {got} != {}", dst.len())));
    }
    Ok(extent_crc32c(dst))
}

/// Read & decompress one local compressed snapshot chunk using thread-local scratch (0 alloc).
pub(crate) fn local_read_snap_chunk_lz4(
    store: &super::local_store::LocalExtentStore,
    extent_id: ExtentId,
    offset: u64,
    stored_len: usize,
    stored_crc: u32,
    dst: &mut [u8],
) -> ExtentResult<u32> {
    STRIPE_SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        if sc.len() < stored_len {
            sc.resize(stored_len, 0);
        }
        super::local_store::local_read_into_slice(store, extent_id, offset, &mut sc[..stored_len], Some(stored_crc))?;
        decompress_snap_chunk_into(&sc[..stored_len], dst)
    })
}
