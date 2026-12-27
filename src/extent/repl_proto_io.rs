//! `RDBEXT1` error mapping and zero-copy vectored socket I/O (`32-3` split from `repl_proto.rs`).

use super::super::types::{error_to_code, extent_crc32c, ExtentError, ExtentId};
use super::*;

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
