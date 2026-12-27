//! Binary wire protocol `RDBEXT1` for Multi-Node Extent replication & streaming Range Read (`22-1`).
//!
//! Envelope (24 bytes):
//! `magic[7]="RDBEXT1" | op(1B) | flags(1B) | rsv(3B) | req_id(8B) | body_len(4B)`
//! followed by `body[body_len]` and trailing `body_crc32c(4B)`.
//! Optional LZ4 compression (`flags & 1 != 0`) uses pure-Rust `lz4_flex::compress_prepend_size`.

use super::wire_lz4::{decompress_par_into, maybe_compress_batch_wire_par, FLAG_LZ4_PAR};
use super::types::{
    error_to_code, extent_crc32c, ChunkSlice, ExtentError, ExtentId, ExtentResult, ExtentStat,
    ExtentState, MAX_EXTENT_FRAME_BYTES,
};

pub(crate) const WIRE_MAGIC: [u8; 7] = *b"RDBEXT1";
pub(crate) const WIRE_HEADER_LEN: usize = 24;
pub(crate) const FLAG_LZ4: u8 = 0x01;
pub(crate) const FLAG_FRAME_CRC_COVERED: u8 = 0x02;
pub(crate) const FLAG_NO_SYNC: u8 = 0x04;
pub(crate) const FLAG_SEAL_AFTER: u8 = 0x08;
const LZ4_MIN_BYTES: usize = 512;

pub(crate) const OP_APPEND: u8 = 1;
pub(crate) const OP_APPEND_AT: u8 = 2;
pub(crate) const OP_SEAL: u8 = 3;
pub(crate) const OP_READ_RANGE: u8 = 4;
pub(crate) const OP_UNLINK: u8 = 5;
pub(crate) const OP_STAT: u8 = 6;
pub(crate) const OP_FENCE: u8 = 7;
pub(crate) const OP_APPEND_BATCH_AT: u8 = 8;
pub(crate) const OP_SYNC: u8 = 9;

pub(crate) const RESP_OK_SLICE: u8 = 0x81;
pub(crate) const RESP_OK_BYTES: u8 = 0x82;
pub(crate) const RESP_OK_STAT: u8 = 0x83;
pub(crate) const RESP_OK_UNIT: u8 = 0x84;
pub(crate) const RESP_ERR: u8 = 0xFF;

#[derive(Debug, Clone)]
pub enum ExtentRequest {
    Append { extent_id: ExtentId, epoch: u64, payload: Vec<u8> },
    AppendAt { extent_id: ExtentId, epoch: u64, offset: u64, crc32c: u32, payload: Vec<u8> },
    Seal { extent_id: ExtentId, epoch: u64 },
    ReadRange { extent_id: ExtentId, offset: u64, len: u32, expected_crc: Option<u32> },
    Unlink { extent_id: ExtentId, epoch: u64 },
    Stat { extent_id: ExtentId },
    FenceEpoch { extent_id: ExtentId, epoch: u64 },
    AppendBatchAt { extent_id: ExtentId, epoch: u64, base_frame_off: u64, chunk_count: u32, raw_frames: Vec<u8> },
    Sync { extent_id: ExtentId, epoch: u64 },
}

#[derive(Debug, Clone)]
pub enum ExtentResponse {
    Slice(ChunkSlice),
    Bytes(Vec<u8>),
    Stat(ExtentStat),
    Unit,
    Err { code: u8, epoch_hint: u64, msg: String },
}

fn read_u64(b: &[u8], pos: &mut usize) -> ExtentResult<u64> {
    let s = b.get(*pos..*pos + 8).ok_or_else(|| ExtentError::Protocol("truncated u64".into()))?;
    *pos += 8;
    Ok(u64::from_le_bytes(s.try_into().map_err(|_| ExtentError::Protocol("bad u64".into()))?))
}

fn read_u32(b: &[u8], pos: &mut usize) -> ExtentResult<u32> {
    let s = b.get(*pos..*pos + 4).ok_or_else(|| ExtentError::Protocol("truncated u32".into()))?;
    *pos += 4;
    Ok(u32::from_le_bytes(s.try_into().map_err(|_| ExtentError::Protocol("bad u32".into()))?))
}

fn wrap_frame(op: u8, req_id: u64, raw_body: &[u8], lz4: bool) -> ExtentResult<Vec<u8>> {
    let (flags, wire_body): (u8, Vec<u8>) = if lz4 && raw_body.len() >= LZ4_MIN_BYTES {
        let comp = lz4_flex::compress_prepend_size(raw_body);
        if comp.len() + 16 < raw_body.len() {
            (FLAG_LZ4, comp)
        } else {
            (0, raw_body.to_vec())
        }
    } else {
        (0, raw_body.to_vec())
    };
    if wire_body.len() > MAX_EXTENT_FRAME_BYTES + 1024 {
        return Err(ExtentError::InvalidArg("frame exceeds wire cap".into()));
    }
    let crc = extent_crc32c(&wire_body);
    let mut out = Vec::with_capacity(WIRE_HEADER_LEN + wire_body.len() + 4);
    out.extend_from_slice(&WIRE_MAGIC);
    out.push(op);
    out.push(flags);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&(wire_body.len() as u32).to_le_bytes());
    out.extend_from_slice(&wire_body);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

pub(crate) fn unwrap_body_owned(flags: u8, wire_body: Vec<u8>, crc: u32) -> ExtentResult<Vec<u8>> {
    let mut tmp = Vec::new();
    let (raw, _) = unwrap_body_reuse(flags, wire_body, crc, &mut tmp)?;
    Ok(raw)
}

/// Zero-`mmap` body unwrap: decompresses `FLAG_LZ4` payloads directly into a reusable `decomp_buf`.
/// Returns `(decoded_body, optional_returned_wire_buf)`.
pub(crate) fn unwrap_body_reuse(
    flags: u8,
    wire_body: Vec<u8>,
    crc: u32,
    decomp_buf: &mut Vec<u8>,
) -> ExtentResult<(Vec<u8>, Option<Vec<u8>>)> {
    let crc_slice = if flags & FLAG_FRAME_CRC_COVERED != 0 && flags & (FLAG_LZ4 | FLAG_LZ4_PAR) == 0 {
        &wire_body[..32.min(wire_body.len())]
    } else {
        &wire_body
    };
    let actual = extent_crc32c(crc_slice);
    if actual != crc {
        return Err(ExtentError::Protocol(format!(
            "wire body crc mismatch: expected={crc:#x} actual={actual:#x}"
        )));
    }
    if flags & FLAG_LZ4_PAR != 0 {
        decompress_par_into(&wire_body, decomp_buf)?;
        let decoded = std::mem::take(decomp_buf);
        Ok((decoded, Some(wire_body)))
    } else if flags & FLAG_LZ4 != 0 {
        if wire_body.len() < 4 {
            return Err(ExtentError::Protocol("truncated lz4 size header".into()));
        }
        let uncomp_len = u32::from_le_bytes([wire_body[0], wire_body[1], wire_body[2], wire_body[3]]) as usize;
        if uncomp_len > MAX_EXTENT_FRAME_BYTES + 1024 {
            return Err(ExtentError::Protocol(format!("lz4 uncompressed len too large: {uncomp_len}")));
        }
        if decomp_buf.len() < uncomp_len {
            decomp_buf.resize(uncomp_len, 0);
        } else {
            decomp_buf.truncate(uncomp_len);
        }
        let got = lz4_flex::block::decompress_into(&wire_body[4..], &mut decomp_buf[..uncomp_len])
            .map_err(|e| ExtentError::Protocol(format!("lz4 decompress: {e}")))?;
        decomp_buf.truncate(got);
        let decoded = std::mem::take(decomp_buf);
        Ok((decoded, Some(wire_body)))
    } else {
        Ok((wire_body, None))
    }
}

/// Byte offset where raw `XCHK` frames begin inside an in-place `OP_APPEND_BATCH_AT` wire buffer
/// (`24B RDBEXT1 header + 32B OP_APPEND_BATCH_AT header = 56B`).
pub(crate) const BATCH_WIRE_PREFIX_LEN: usize = WIRE_HEADER_LEN + 32;

/// Finalize an in-place `OP_APPEND_BATCH_AT` wire buffer (`[24B hdr | 32B op hdr | frames | 4B crc]`)
/// with ZERO payload copies (`24-1`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn frame_append_batch_in_place(
    wire: &mut Vec<u8>,
    req_id: u64,
    extent_id: ExtentId,
    epoch: u64,
    base_frame_off: u64,
    chunk_count: u32,
    sync: bool,
    seal_after: bool,
) -> ExtentResult<()> {
    if wire.len() < BATCH_WIRE_PREFIX_LEN {
        return Err(ExtentError::Protocol("short in-place batch buffer".into()));
    }
    let frames_len = wire.len() - BATCH_WIRE_PREFIX_LEN;
    let body_len = 32 + frames_len;
    if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
        return Err(ExtentError::InvalidArg("batch frame exceeds wire cap".into()));
    }
    wire[0..7].copy_from_slice(&WIRE_MAGIC);
    wire[7] = OP_APPEND_BATCH_AT;
    wire[8] = FLAG_FRAME_CRC_COVERED | if sync { 0 } else { FLAG_NO_SYNC } | if seal_after { FLAG_SEAL_AFTER } else { 0 };
    wire[9..12].fill(0);
    wire[12..20].copy_from_slice(&req_id.to_le_bytes());
    wire[20..24].copy_from_slice(&(body_len as u32).to_le_bytes());
    wire[24..32].copy_from_slice(&extent_id.to_le_bytes());
    wire[32..40].copy_from_slice(&epoch.to_le_bytes());
    wire[40..48].copy_from_slice(&base_frame_off.to_le_bytes());
    wire[48..52].copy_from_slice(&chunk_count.to_le_bytes());
    wire[52..56].copy_from_slice(&(frames_len as u32).to_le_bytes());
    // Trailer CRC32C protects the 32B op header; every XCHK frame inside raw_frames
    // carries its own 24B header CRC32C + full-payload CRC32C verified before disk write.
    let crc = extent_crc32c(&wire[WIRE_HEADER_LEN..BATCH_WIRE_PREFIX_LEN]);
    wire.extend_from_slice(&crc.to_le_bytes());
    Ok(())
}

pub(crate) fn maybe_compress_batch_wire(raw_wire: &[u8]) -> Option<Vec<u8>> {
    maybe_compress_batch_wire_par(raw_wire)
}

pub fn encode_request(req_id: u64, req: &ExtentRequest, lz4: bool) -> ExtentResult<Vec<u8>> {
    let mut b = Vec::with_capacity(64);
    let op = match req {
        ExtentRequest::Append { extent_id, epoch, payload } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&epoch.to_le_bytes());
            b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            b.extend_from_slice(payload);
            OP_APPEND
        }
        ExtentRequest::AppendAt { extent_id, epoch, offset, crc32c, payload } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&epoch.to_le_bytes());
            b.extend_from_slice(&offset.to_le_bytes());
            b.extend_from_slice(&crc32c.to_le_bytes());
            b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            b.extend_from_slice(payload);
            OP_APPEND_AT
        }
        ExtentRequest::Seal { extent_id, epoch } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&epoch.to_le_bytes());
            OP_SEAL
        }
        ExtentRequest::ReadRange { extent_id, offset, len, expected_crc } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&offset.to_le_bytes());
            b.extend_from_slice(&len.to_le_bytes());
            match expected_crc {
                Some(c) => {
                    b.push(1);
                    b.extend_from_slice(&c.to_le_bytes());
                }
                None => b.push(0),
            }
            OP_READ_RANGE
        }
        ExtentRequest::Unlink { extent_id, epoch } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&epoch.to_le_bytes());
            OP_UNLINK
        }
        ExtentRequest::Stat { extent_id } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            OP_STAT
        }
        ExtentRequest::FenceEpoch { extent_id, epoch } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&epoch.to_le_bytes());
            OP_FENCE
        }
        ExtentRequest::AppendBatchAt { extent_id, epoch, base_frame_off, chunk_count, raw_frames } => {
            b.reserve(28 + raw_frames.len());
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&epoch.to_le_bytes());
            b.extend_from_slice(&base_frame_off.to_le_bytes());
            b.extend_from_slice(&chunk_count.to_le_bytes());
            b.extend_from_slice(&(raw_frames.len() as u32).to_le_bytes());
            b.extend_from_slice(raw_frames);
            OP_APPEND_BATCH_AT
        }
        ExtentRequest::Sync { extent_id, epoch } => {
            b.extend_from_slice(&extent_id.to_le_bytes());
            b.extend_from_slice(&epoch.to_le_bytes());
            OP_SYNC
        }
    };
    wrap_frame(op, req_id, &b, lz4)
}

pub fn decode_request(op: u8, body: &[u8]) -> ExtentResult<ExtentRequest> {
    let mut pos = 0usize;
    match op {
        OP_APPEND => {
            let extent_id = read_u64(body, &mut pos)?;
            let epoch = read_u64(body, &mut pos)?;
            let len = read_u32(body, &mut pos)? as usize;
            let payload = body
                .get(pos..pos + len)
                .ok_or_else(|| ExtentError::Protocol("truncated append payload".into()))?
                .to_vec();
            Ok(ExtentRequest::Append { extent_id, epoch, payload })
        }
        OP_APPEND_AT => {
            let extent_id = read_u64(body, &mut pos)?;
            let epoch = read_u64(body, &mut pos)?;
            let offset = read_u64(body, &mut pos)?;
            let crc32c = read_u32(body, &mut pos)?;
            let len = read_u32(body, &mut pos)? as usize;
            let payload = body
                .get(pos..pos + len)
                .ok_or_else(|| ExtentError::Protocol("truncated append_at payload".into()))?
                .to_vec();
            Ok(ExtentRequest::AppendAt { extent_id, epoch, offset, crc32c, payload })
        }
        OP_SEAL => Ok(ExtentRequest::Seal {
            extent_id: read_u64(body, &mut pos)?,
            epoch: read_u64(body, &mut pos)?,
        }),
        OP_READ_RANGE => {
            let extent_id = read_u64(body, &mut pos)?;
            let offset = read_u64(body, &mut pos)?;
            let len = read_u32(body, &mut pos)?;
            let has_crc = *body.get(pos).ok_or_else(|| ExtentError::Protocol("missing crc flag".into()))?;
            pos += 1;
            let expected_crc = if has_crc != 0 { Some(read_u32(body, &mut pos)?) } else { None };
            Ok(ExtentRequest::ReadRange { extent_id, offset, len, expected_crc })
        }
        OP_UNLINK => Ok(ExtentRequest::Unlink {
            extent_id: read_u64(body, &mut pos)?,
            epoch: read_u64(body, &mut pos)?,
        }),
        OP_STAT => Ok(ExtentRequest::Stat { extent_id: read_u64(body, &mut pos)? }),
        OP_FENCE => Ok(ExtentRequest::FenceEpoch {
            extent_id: read_u64(body, &mut pos)?,
            epoch: read_u64(body, &mut pos)?,
        }),
        OP_APPEND_BATCH_AT => {
            let extent_id = read_u64(body, &mut pos)?;
            let epoch = read_u64(body, &mut pos)?;
            let base_frame_off = read_u64(body, &mut pos)?;
            let chunk_count = read_u32(body, &mut pos)?;
            let len = read_u32(body, &mut pos)? as usize;
            let raw_frames = body
                .get(pos..pos + len)
                .ok_or_else(|| ExtentError::Protocol("truncated append_batch_at frames".into()))?
                .to_vec();
            Ok(ExtentRequest::AppendBatchAt { extent_id, epoch, base_frame_off, chunk_count, raw_frames })
        }
        OP_SYNC => Ok(ExtentRequest::Sync {
            extent_id: read_u64(body, &mut pos)?,
            epoch: read_u64(body, &mut pos)?,
        }),
        _ => Err(ExtentError::Protocol(format!("unknown request op {op}"))),
    }
}

pub fn encode_response(req_id: u64, resp: &ExtentResponse, lz4: bool) -> ExtentResult<Vec<u8>> {
    let mut b = Vec::with_capacity(64);
    let op = match resp {
        ExtentResponse::Slice(s) => {
            b.extend_from_slice(&s.extent_id.to_le_bytes());
            b.extend_from_slice(&s.offset.to_le_bytes());
            b.extend_from_slice(&s.len.to_le_bytes());
            b.extend_from_slice(&s.crc32c.to_le_bytes());
            RESP_OK_SLICE
        }
        ExtentResponse::Bytes(data) => {
            b.extend_from_slice(&(data.len() as u32).to_le_bytes());
            b.extend_from_slice(data);
            RESP_OK_BYTES
        }
        ExtentResponse::Stat(st) => {
            b.extend_from_slice(&st.extent_id.to_le_bytes());
            b.push(st.state as u8);
            b.extend_from_slice(&st.epoch.to_le_bytes());
            b.extend_from_slice(&st.len.to_le_bytes());
            b.extend_from_slice(&st.chunk_count.to_le_bytes());
            RESP_OK_STAT
        }
        ExtentResponse::Unit => RESP_OK_UNIT,
        ExtentResponse::Err { code, epoch_hint, msg } => {
            b.push(*code);
            b.extend_from_slice(&epoch_hint.to_le_bytes());
            let mb = msg.as_bytes();
            b.extend_from_slice(&(mb.len() as u32).to_le_bytes());
            b.extend_from_slice(mb);
            RESP_ERR
        }
    };
    wrap_frame(op, req_id, &b, lz4)
}

/// Zero-allocation response decoder (`24-3`): reuses `body`'s allocation in-place for `RESP_OK_BYTES`.
pub fn decode_response_owned(op: u8, mut body: Vec<u8>) -> ExtentResult<ExtentResponse> {
    if op == RESP_OK_BYTES {
        let mut pos = 0usize;
        let len = read_u32(&body, &mut pos)? as usize;
        if pos + len > body.len() {
            return Err(ExtentError::Protocol("truncated bytes response".into()));
        }
        body.copy_within(pos..pos + len, 0);
        body.truncate(len);
        return Ok(ExtentResponse::Bytes(body));
    }
    decode_response(op, &body)
}

pub fn decode_response(op: u8, body: &[u8]) -> ExtentResult<ExtentResponse> {
    let mut pos = 0usize;
    match op {
        RESP_OK_SLICE => Ok(ExtentResponse::Slice(ChunkSlice {
            extent_id: read_u64(body, &mut pos)?,
            offset: read_u64(body, &mut pos)?,
            len: read_u32(body, &mut pos)?,
            crc32c: read_u32(body, &mut pos)?,
        })),
        RESP_OK_BYTES => {
            let len = read_u32(body, &mut pos)? as usize;
            let data = body
                .get(pos..pos + len)
                .ok_or_else(|| ExtentError::Protocol("truncated bytes response".into()))?
                .to_vec();
            Ok(ExtentResponse::Bytes(data))
        }
        RESP_OK_STAT => {
            let extent_id = read_u64(body, &mut pos)?;
            let st_b = *body.get(pos).ok_or_else(|| ExtentError::Protocol("missing stat state".into()))?;
            pos += 1;
            let state = ExtentState::from_u8(st_b)
                .ok_or_else(|| ExtentError::Protocol("invalid stat state".into()))?;
            Ok(ExtentResponse::Stat(ExtentStat {
                extent_id,
                state,
                epoch: read_u64(body, &mut pos)?,
                len: read_u64(body, &mut pos)?,
                chunk_count: read_u64(body, &mut pos)?,
            }))
        }
        RESP_OK_UNIT => Ok(ExtentResponse::Unit),
        RESP_ERR => {
            let code = *body.get(pos).ok_or_else(|| ExtentError::Protocol("missing err code".into()))?;
            pos += 1;
            let epoch_hint = read_u64(body, &mut pos)?;
            let mlen = read_u32(body, &mut pos)? as usize;
            let mb = body
                .get(pos..pos + mlen)
                .ok_or_else(|| ExtentError::Protocol("truncated err msg".into()))?;
            Ok(ExtentResponse::Err {
                code,
                epoch_hint,
                msg: String::from_utf8_lossy(mb).into_owned(),
            })
        }
        _ => Err(ExtentError::Protocol(format!("unknown response op {op}"))),
    }
}

pub fn error_to_response(err: &ExtentError) -> ExtentResponse {
    let epoch_hint = match err {
        ExtentError::StaleEpoch { current_epoch, .. } => *current_epoch,
        _ => 0,
    };
    ExtentResponse::Err {
        code: error_to_code(err),
        epoch_hint,
        msg: err.to_string(),
    }
}

pub fn response_err_to_extent_error(code: u8, epoch_hint: u64, msg: String, req_epoch: u64, extent_id: ExtentId) -> ExtentError {
    match code {
        1 => ExtentError::StaleEpoch { current_epoch: epoch_hint, req_epoch },
        2 => ExtentError::Sealed(extent_id),
        3 => ExtentError::NotFound(extent_id),
        5 => ExtentError::ChecksumMismatch { extent_id, offset: 0, expected: 0, actual: 0 },
        6 => ExtentError::InvalidArg(msg),
        7 => ExtentError::Protocol(msg),
        _ => ExtentError::Io(msg),
    }
}

async fn write_vectored_all(
    sock: &mut tokio::net::TcpStream,
    parts: &[&[u8]],
) -> std::io::Result<()> {
    use std::io::IoSlice;
    use tokio::io::AsyncWriteExt;
    let mut idx = 0usize;
    let mut off = 0usize;
    while idx < parts.len() {
        while idx < parts.len() && off >= parts[idx].len() {
            idx += 1;
            off = 0;
        }
        if idx >= parts.len() {
            break;
        }
        let mut slices = [IoSlice::new(&[]); 4];
        let mut cnt = 0usize;
        for (k, p) in parts[idx..].iter().enumerate() {
            let slice = if k == 0 { &p[off..] } else { *p };
            if !slice.is_empty() && cnt < slices.len() {
                slices[cnt] = IoSlice::new(slice);
                cnt += 1;
            }
        }
        let mut n = sock.write_vectored(&slices[..cnt]).await?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "vectored write zero"));
        }
        while n > 0 && idx < parts.len() {
            let avail = parts[idx].len() - off;
            if n < avail {
                off += n;
                n = 0;
            } else {
                n -= avail;
                idx += 1;
                off = 0;
            }
        }
    }
    Ok(())
}

/// Zero-copy `IoSlice` `write_vectored` request sender (`24-3`): eliminates full-payload
/// intermediate `Vec` copies on uncompressed `Append` / `AppendAt` / `AppendBatchAt`.
pub(crate) async fn send_request_vectored(
    sock: &mut tokio::net::TcpStream,
    req_id: u64,
    req: &ExtentRequest,
    lz4: bool,
) -> ExtentResult<()> {
    use tokio::io::AsyncWriteExt;
    let map_w = |e: std::io::Error| ExtentError::Io(e.to_string());
    if !lz4 {
        match req {
            ExtentRequest::Append { extent_id, epoch, payload } => {
                let body_len = 20 + payload.len();
                if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
                    return Err(ExtentError::InvalidArg("frame exceeds wire cap".into()));
                }
                let mut hdr = [0u8; WIRE_HEADER_LEN + 20];
                hdr[0..7].copy_from_slice(&WIRE_MAGIC);
                hdr[7] = OP_APPEND;
                hdr[12..20].copy_from_slice(&req_id.to_le_bytes());
                hdr[20..24].copy_from_slice(&(body_len as u32).to_le_bytes());
                hdr[24..32].copy_from_slice(&extent_id.to_le_bytes());
                hdr[32..40].copy_from_slice(&epoch.to_le_bytes());
                hdr[40..44].copy_from_slice(&(payload.len() as u32).to_le_bytes());
                let seed = crate::kafka::record::crc32c_update(0xFFFF_FFFF, &hdr[24..44]);
                let crc = (!crate::kafka::record::crc32c_update(seed, payload)).to_le_bytes();
                return write_vectored_all(sock, &[&hdr, payload, &crc]).await.map_err(map_w);
            }
            ExtentRequest::AppendAt { extent_id, epoch, offset, crc32c, payload } => {
                let body_len = 32 + payload.len();
                if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
                    return Err(ExtentError::InvalidArg("frame exceeds wire cap".into()));
                }
                let mut hdr = [0u8; WIRE_HEADER_LEN + 32];
                hdr[0..7].copy_from_slice(&WIRE_MAGIC);
                hdr[7] = OP_APPEND_AT;
                hdr[12..20].copy_from_slice(&req_id.to_le_bytes());
                hdr[20..24].copy_from_slice(&(body_len as u32).to_le_bytes());
                hdr[24..32].copy_from_slice(&extent_id.to_le_bytes());
                hdr[32..40].copy_from_slice(&epoch.to_le_bytes());
                hdr[40..48].copy_from_slice(&offset.to_le_bytes());
                hdr[48..52].copy_from_slice(&crc32c.to_le_bytes());
                hdr[52..56].copy_from_slice(&(payload.len() as u32).to_le_bytes());
                let seed = crate::kafka::record::crc32c_update(0xFFFF_FFFF, &hdr[24..56]);
                let crc = (!crate::kafka::record::crc32c_update(seed, payload)).to_le_bytes();
                return write_vectored_all(sock, &[&hdr, payload, &crc]).await.map_err(map_w);
            }
            ExtentRequest::AppendBatchAt { extent_id, epoch, base_frame_off, chunk_count, raw_frames } => {
                let body_len = 32 + raw_frames.len();
                if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
                    return Err(ExtentError::InvalidArg("frame exceeds wire cap".into()));
                }
                let mut hdr = [0u8; WIRE_HEADER_LEN + 32];
                hdr[0..7].copy_from_slice(&WIRE_MAGIC);
                hdr[7] = OP_APPEND_BATCH_AT;
                hdr[8] = FLAG_FRAME_CRC_COVERED;
                hdr[12..20].copy_from_slice(&req_id.to_le_bytes());
                hdr[20..24].copy_from_slice(&(body_len as u32).to_le_bytes());
                hdr[24..32].copy_from_slice(&extent_id.to_le_bytes());
                hdr[32..40].copy_from_slice(&epoch.to_le_bytes());
                hdr[40..48].copy_from_slice(&base_frame_off.to_le_bytes());
                hdr[48..52].copy_from_slice(&chunk_count.to_le_bytes());
                hdr[52..56].copy_from_slice(&(raw_frames.len() as u32).to_le_bytes());
                let crc = extent_crc32c(&hdr[24..56]).to_le_bytes();
                return write_vectored_all(sock, &[&hdr, raw_frames, &crc]).await.map_err(map_w);
            }
            _ => {}
        }
    }
    let wire = encode_request(req_id, req, lz4)?;
    sock.write_all(&wire).await.map_err(map_w)
}

/// Zero-copy `IoSlice` `write_vectored` response sender (`24-3`): eliminates double-copying
/// large `ExtentResponse::Bytes` payloads on ReadRange / EC shard fetches.
pub(crate) async fn send_bytes_response_vectored(
    sock: &mut tokio::net::TcpStream, req_id: u64, data: &[u8],
) -> ExtentResult<()> {
    let body_len = 4 + data.len();
    if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
        return Err(ExtentError::InvalidArg("frame exceeds wire cap".into()));
    }
    let mut hdr = [0u8; WIRE_HEADER_LEN + 4];
    hdr[0..7].copy_from_slice(&WIRE_MAGIC);
    hdr[7] = RESP_OK_BYTES;
    hdr[12..20].copy_from_slice(&req_id.to_le_bytes());
    hdr[20..24].copy_from_slice(&(body_len as u32).to_le_bytes());
    hdr[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
    let seed = crate::kafka::record::crc32c_update(0xFFFF_FFFF, &hdr[24..28]);
    let crc = (!crate::kafka::record::crc32c_update(seed, data)).to_le_bytes();
    write_vectored_all(sock, &[&hdr, data, &crc]).await.map_err(|e| ExtentError::Io(e.to_string()))
}

pub(crate) async fn send_response_vectored(
    sock: &mut tokio::net::TcpStream, req_id: u64, resp: &ExtentResponse, lz4: bool,
) -> ExtentResult<()> {
    use tokio::io::AsyncWriteExt;
    if !lz4 {
        if let ExtentResponse::Bytes(data) = resp {
            return send_bytes_response_vectored(sock, req_id, data).await;
        }
    }
    let wire = encode_response(req_id, resp, lz4)?;
    sock.write_all(&wire).await.map_err(|e| ExtentError::Io(e.to_string()))
}
