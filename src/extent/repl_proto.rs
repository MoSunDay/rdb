//! Binary wire protocol `RDBEXT1` for Multi-Node Extent replication & streaming Range Read (`22-1`).
//!
//! Envelope (24 bytes):
//! `magic[7]="RDBEXT1" | op(1B) | flags(1B) | rsv(3B) | req_id(8B) | body_len(4B)`
//! followed by `body[body_len]` and trailing `body_crc32c(4B)`.
//! Optional LZ4 compression (`flags & 1 != 0`) uses pure-Rust `lz4_flex::compress_prepend_size`.

use super::types::{
    error_to_code, extent_crc32c, ChunkSlice, ExtentError, ExtentId, ExtentResult, ExtentStat,
    ExtentState, MAX_EXTENT_FRAME_BYTES,
};

pub(crate) const WIRE_MAGIC: [u8; 7] = *b"RDBEXT1";
pub(crate) const WIRE_HEADER_LEN: usize = 24;
pub(crate) const FLAG_LZ4: u8 = 0x01;
const LZ4_MIN_BYTES: usize = 512;

pub(crate) const OP_APPEND: u8 = 1;
pub(crate) const OP_APPEND_AT: u8 = 2;
pub(crate) const OP_SEAL: u8 = 3;
pub(crate) const OP_READ_RANGE: u8 = 4;
pub(crate) const OP_UNLINK: u8 = 5;
pub(crate) const OP_STAT: u8 = 6;
pub(crate) const OP_FENCE: u8 = 7;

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

pub(crate) fn unwrap_body(flags: u8, wire_body: &[u8], crc: u32) -> ExtentResult<Vec<u8>> {
    let actual = extent_crc32c(wire_body);
    if actual != crc {
        return Err(ExtentError::Protocol(format!(
            "wire body crc mismatch: expected={crc:#x} actual={actual:#x}"
        )));
    }
    if flags & FLAG_LZ4 != 0 {
        lz4_flex::decompress_size_prepended(wire_body)
            .map_err(|e| ExtentError::Protocol(format!("lz4 decompress: {e}")))
    } else {
        Ok(wire_body.to_vec())
    }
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
