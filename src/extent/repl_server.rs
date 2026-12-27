//! Async TCP `RDBEXT1` server handling replica Append/Seal/ReadRange/Unlink/Stat RPCs (`22-1`).

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::local_store::{
    local_append, local_append_at, local_append_batch_at, local_append_batch_at_opts,
    local_create_and_seal_batch, local_fence_epoch, local_has_extent, local_read_into_slice,
    local_read_range, local_seal, local_stat, local_sync_extent, local_unlink, LocalExtentStore,
};
use super::segment_codec::FILE_HEADER_LEN;
use super::repl_proto::{
    decode_request, error_to_response, send_bytes_response_vectored, send_response_vectored, unwrap_body_owned,
    unwrap_body_reuse, ExtentRequest,
    decode_response_owned, ExtentResponse, FLAG_LZ4, FLAG_NO_SYNC, FLAG_SEAL_AFTER, OP_APPEND_BATCH_AT, OP_READ_RANGE,
    RESP_OK_BYTES, WIRE_HEADER_LEN, WIRE_MAGIC,
};
use super::types::{ExtentConfig, ExtentError, ExtentResult, MAX_EXTENT_FRAME_BYTES};

/// Handle to a running `RDBEXT1` Extent replica server.
pub struct ExtentServerHandle {
    pub local_addr: SocketAddr,
    stop_tx: watch::Sender<bool>,
}

/// Gracefully stop the Extent server accept loop & active connections.
pub fn stop_extent_server(handle: &ExtentServerHandle) {
    let _ = handle.stop_tx.send(true);
}

/// Bind and launch an async `RDBEXT1` TCP server backed by `store`.
pub async fn start_extent_server(
    bind_addr: &str,
    store: Arc<LocalExtentStore>,
    cfg: ExtentConfig,
) -> ExtentResult<ExtentServerHandle> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| ExtentError::Io(format!("bind {bind_addr}: {e}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| ExtentError::Io(e.to_string()))?;
    let (stop_tx, mut stop_rx) = watch::channel(false);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((sock, _)) = accepted else { continue; };
                    let _ = sock.set_nodelay(true);
                    let st = Arc::clone(&store);
                    let lz4 = cfg.lz4_enabled;
                    let mut conn_stop = stop_rx.clone();
                    tokio::spawn(async move {
                        let _ = serve_conn(sock, st, lz4, &mut conn_stop).await;
                    });
                }
            }
        }
    });

    Ok(ExtentServerHandle { local_addr, stop_tx })
}

/// Zero-memmove client response reader (`24-3`): for uncompressed `RESP_OK_BYTES`, reads the 4B
/// length prefix onto the stack and streams payload directly into the final `Vec<u8>` (zero copy_within!).
pub(crate) async fn read_wire_response_owned(
    sock: &mut TcpStream,
) -> ExtentResult<(u64, ExtentResponse)> {
    let mut hdr = [0u8; WIRE_HEADER_LEN];
    sock.read_exact(&mut hdr).await.map_err(|e| ExtentError::Io(e.to_string()))?;
    if hdr[0..7] != WIRE_MAGIC {
        return Err(ExtentError::Protocol("invalid RDBEXT1 magic".into()));
    }
    let op = hdr[7];
    let flags = hdr[8];
    let req_id = u64::from_le_bytes(
        hdr[12..20].try_into().map_err(|_| ExtentError::Protocol("bad req_id".into()))?,
    );
    let body_len = u32::from_le_bytes(
        hdr[20..24].try_into().map_err(|_| ExtentError::Protocol("bad body_len".into()))?,
    ) as usize;
    if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
        return Err(ExtentError::Protocol(format!("wire frame too large: {body_len}")));
    }
    if op == RESP_OK_BYTES && flags == 0 && body_len >= 4 {
        let mut len_b = [0u8; 4];
        sock.read_exact(&mut len_b).await.map_err(|e| ExtentError::Io(e.to_string()))?;
        let data_len = u32::from_le_bytes(len_b) as usize;
        if 4 + data_len != body_len {
            return Err(ExtentError::Protocol("bytes response length mismatch".into()));
        }
        #[allow(clippy::uninit_vec)]
        let mut data = { let mut v = Vec::with_capacity(data_len); unsafe { v.set_len(data_len); } v };
        if data_len > 0 {
            sock.read_exact(&mut data).await.map_err(|e| ExtentError::Io(e.to_string()))?;
        }
        let mut crc_b = [0u8; 4];
        sock.read_exact(&mut crc_b).await.map_err(|e| ExtentError::Io(e.to_string()))?;
        let want_crc = u32::from_le_bytes(crc_b);
        let seed = crate::kafka::record::crc32c_update(0xFFFF_FFFF, &len_b);
        let actual = !crate::kafka::record::crc32c_update(seed, &data);
        if actual != want_crc {
            return Err(ExtentError::Protocol(format!(
                "wire body crc mismatch: expected={want_crc:#x} actual={actual:#x}"
            )));
        }
        return Ok((req_id, ExtentResponse::Bytes(data)));
    }
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        sock.read_exact(&mut body).await.map_err(|e| ExtentError::Io(e.to_string()))?;
    }
    let mut crc_b = [0u8; 4];
    sock.read_exact(&mut crc_b).await.map_err(|e| ExtentError::Io(e.to_string()))?;
    let crc = u32::from_le_bytes(crc_b);
    let raw = unwrap_body_owned(flags & (FLAG_LZ4 | 0x02), body, crc)?;
    Ok((req_id, decode_response_owned(op, raw)?))
}

pub(crate) async fn read_wire_frame(sock: &mut TcpStream) -> ExtentResult<(u8, u64, Vec<u8>)> {
    // Every RDBEXT1 frame is >= 28 bytes (24B header + body_len + 4B CRC32C); read 28B in ONE syscall!
    let mut head28 = [0u8; WIRE_HEADER_LEN + 4];
    sock.read_exact(&mut head28).await.map_err(|e| ExtentError::Io(e.to_string()))?;
    if head28[0..7] != WIRE_MAGIC {
        return Err(ExtentError::Protocol("invalid RDBEXT1 magic".into()));
    }
    let (op, flags) = (head28[7], head28[8]);
    let req_id = u64::from_le_bytes([head28[12], head28[13], head28[14], head28[15], head28[16], head28[17], head28[18], head28[19]]);
    let body_len = u32::from_le_bytes([head28[20], head28[21], head28[22], head28[23]]) as usize;
    if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
        return Err(ExtentError::Protocol(format!("wire frame too large: {body_len}")));
    }
    if body_len == 0 {
        let crc = u32::from_le_bytes([head28[24], head28[25], head28[26], head28[27]]);
        let raw = unwrap_body_owned(flags, Vec::new(), crc)?;
        return Ok((op, req_id, raw));
    }
    #[allow(clippy::uninit_vec)]
    let mut buf = { let mut v = Vec::with_capacity(body_len + 4); unsafe { v.set_len(body_len + 4); } v };
    buf[..4].copy_from_slice(&head28[24..28]);
    sock.read_exact(&mut buf[4..]).await.map_err(|e| ExtentError::Io(e.to_string()))?;
    let crc = u32::from_le_bytes([buf[body_len], buf[body_len + 1], buf[body_len + 2], buf[body_len + 3]]);
    buf.truncate(body_len);
    let raw = unwrap_body_owned(flags, buf, crc)?;
    Ok((op, req_id, raw))
}

async fn read_wire_frame_reuse(
    sock: &mut TcpStream,
    scratch: &mut Vec<u8>,
    decomp_scratch: &mut Vec<u8>,
) -> ExtentResult<(u8, u8, u64, Vec<u8>, bool)> {
    let mut head28 = [0u8; WIRE_HEADER_LEN + 4];
    sock.read_exact(&mut head28).await.map_err(|e| ExtentError::Io(e.to_string()))?;
    if head28[0..7] != WIRE_MAGIC {
        return Err(ExtentError::Protocol("invalid RDBEXT1 magic".into()));
    }
    let (op, flags) = (head28[7], head28[8]);
    let req_id = u64::from_le_bytes([head28[12], head28[13], head28[14], head28[15], head28[16], head28[17], head28[18], head28[19]]);
    let body_len = u32::from_le_bytes([head28[20], head28[21], head28[22], head28[23]]) as usize;
    if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
        return Err(ExtentError::Protocol(format!("wire frame too large: {body_len}")));
    }
    let crc = if body_len == 0 {
        scratch.clear();
        u32::from_le_bytes([head28[24], head28[25], head28[26], head28[27]])
    } else {
        let need = body_len + 4;
        if scratch.len() < need {
            scratch.reserve(need - scratch.len());
            #[allow(clippy::uninit_vec)]
            unsafe { scratch.set_len(need); }
        } else {
            scratch.truncate(need);
        }
        scratch[..4].copy_from_slice(&head28[24..28]);
        sock.read_exact(&mut scratch[4..need]).await.map_err(|e| ExtentError::Io(e.to_string()))?;
        let c = u32::from_le_bytes([scratch[body_len], scratch[body_len + 1], scratch[body_len + 2], scratch[body_len + 3]]);
        scratch.truncate(body_len);
        c
    };
    let body = std::mem::take(scratch);
    let (raw, maybe_wire) = unwrap_body_reuse(flags, body, crc, decomp_scratch)?;
    let from_decomp = if let Some(w) = maybe_wire { *scratch = w; true } else { false };
    Ok((op, flags, req_id, raw, from_decomp))
}

const MAX_RETAINED_WIRE_BUF: usize = 8 * 1024 * 1024;

async fn serve_conn(
    mut sock: TcpStream,
    store: Arc<LocalExtentStore>,
    lz4: bool,
    stop_rx: &mut watch::Receiver<bool>,
) -> ExtentResult<()> {
    let mut scratch = Vec::new();
    let mut decomp_scratch = Vec::new();
    let mut read_scratch: Vec<u8> = Vec::new();
    loop {
        let frame = tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() { return Ok(()); }
                continue;
            }
            r = read_wire_frame_reuse(&mut sock, &mut scratch, &mut decomp_scratch) => match r {
                Ok(v) => v,
                Err(_) => return Ok(()),
            }
        };
        let (op, flags, req_id, body, from_decomp) = frame;
        if op == OP_READ_RANGE && !lz4 {
            let dec = decode_request(op, &body);
            if body.capacity() <= MAX_RETAINED_WIRE_BUF {
                if from_decomp { decomp_scratch = body; } else { scratch = body; }
            }
            if let Ok(ExtentRequest::ReadRange { extent_id, offset, len, expected_crc }) = dec {
                let want = len as usize;
                if want <= 1024 * 1024 {
                    if read_scratch.len() < want {
                        read_scratch.reserve(want - read_scratch.len());
                        #[allow(clippy::uninit_vec)]
                        unsafe { read_scratch.set_len(want); }
                    }
                    match local_read_into_slice(&store, extent_id, offset, &mut read_scratch[..want], expected_crc) {
                        Ok(()) => {
                            if send_bytes_response_vectored(&mut sock, req_id, &read_scratch[..want]).await.is_err() {
                                return Ok(());
                            }
                            continue;
                        }
                        Err(e) => {
                            let er = error_to_response(&e);
                            if send_response_vectored(&mut sock, req_id, &er, false).await.is_err() { return Ok(()); }
                            continue;
                        }
                    }
                }
                let r = dispatch_request(Arc::clone(&store), ExtentRequest::ReadRange { extent_id, offset, len, expected_crc }).await;
                if send_response_vectored(&mut sock, req_id, &r, false).await.is_err() { return Ok(()); }
                continue;
            }
            let r = match dec {
                Ok(req) => dispatch_request(Arc::clone(&store), req).await,
                Err(e) => error_to_response(&e),
            };
            if send_response_vectored(&mut sock, req_id, &r, false).await.is_err() { return Ok(()); }
            continue;
        }
        let (resp, returned) = if op == OP_APPEND_BATCH_AT {
            dispatch_append_batch_zero_copy(Arc::clone(&store), body, (flags & FLAG_NO_SYNC) == 0, (flags & FLAG_SEAL_AFTER) != 0).await
        } else {
            let r = match decode_request(op, &body) {
                Ok(req) => dispatch_request(Arc::clone(&store), req).await,
                Err(e) => error_to_response(&e),
            };
            (r, body)
        };
        if returned.capacity() <= MAX_RETAINED_WIRE_BUF {
            if from_decomp { decomp_scratch = returned; } else { scratch = returned; }
        }
        if send_response_vectored(&mut sock, req_id, &resp, lz4).await.is_err() {
            return Ok(());
        }
    }
}

async fn dispatch_request(store: Arc<LocalExtentStore>, req: ExtentRequest) -> ExtentResponse {
    if let ExtentRequest::ReadRange { extent_id, offset, len, expected_crc } = req {
        if len <= 1024 * 1024 {
            return match local_read_range(&store, extent_id, offset, len as usize, expected_crc) {
                Ok(b) => ExtentResponse::Bytes(b),
                Err(e) => error_to_response(&e),
            };
        }
    }
    let res = tokio::task::spawn_blocking(move || match req {
        ExtentRequest::Append { extent_id, epoch, payload } => {
            local_append(&store, extent_id, epoch, &payload).map(ExtentResponse::Slice)
        }
        ExtentRequest::AppendAt { extent_id, epoch, offset, crc32c, payload } => {
            local_append_at(&store, extent_id, epoch, offset, &payload, crc32c)
                .map(ExtentResponse::Slice)
        }
        ExtentRequest::Seal { extent_id, epoch } => {
            local_seal(&store, extent_id, epoch).map(ExtentResponse::Stat)
        }
        ExtentRequest::ReadRange { extent_id, offset, len, expected_crc } => {
            local_read_range(&store, extent_id, offset, len as usize, expected_crc)
                .map(ExtentResponse::Bytes)
        }
        ExtentRequest::Unlink { extent_id, epoch } => {
            local_unlink(&store, extent_id, epoch).map(|()| ExtentResponse::Unit)
        }
        ExtentRequest::Stat { extent_id } => {
            local_stat(&store, extent_id).map(ExtentResponse::Stat)
        }
        ExtentRequest::FenceEpoch { extent_id, epoch } => {
            local_fence_epoch(&store, extent_id, epoch).map(|_| ExtentResponse::Unit)
        }
        ExtentRequest::AppendBatchAt { extent_id, epoch, base_frame_off, chunk_count, raw_frames } => {
            local_append_batch_at(&store, extent_id, epoch, base_frame_off, chunk_count, &raw_frames)
                .map(|()| ExtentResponse::Unit)
        }
        ExtentRequest::Sync { extent_id, epoch } => {
            local_sync_extent(&store, extent_id, epoch).map(|()| ExtentResponse::Unit)
        }
    })
    .await;
    match res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => error_to_response(&e),
        Err(e) => error_to_response(&ExtentError::Io(e.to_string())),
    }
}

/// Zero-copy fast dispatch for `OP_APPEND_BATCH_AT`: moves `body` directly to the disk thread
/// without cloning the multi-MiB `raw_frames` payload (`24-1`).
async fn dispatch_append_batch_zero_copy(
    store: Arc<LocalExtentStore>,
    body: Vec<u8>,
    sync: bool,
    seal_after: bool,
) -> (ExtentResponse, Vec<u8>) {
    if body.len() < 32 {
        return (error_to_response(&ExtentError::Protocol("short append_batch_at body".into())), body);
    }
    let extent_id = u64::from_le_bytes([body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7]]);
    let epoch = u64::from_le_bytes([body[8], body[9], body[10], body[11], body[12], body[13], body[14], body[15]]);
    let base_frame_off = u64::from_le_bytes([body[16], body[17], body[18], body[19], body[20], body[21], body[22], body[23]]);
    let chunk_count = u32::from_le_bytes([body[24], body[25], body[26], body[27]]);
    let len = u32::from_le_bytes([body[28], body[29], body[30], body[31]]) as usize;
    if 32 + len > body.len() {
        return (error_to_response(&ExtentError::Protocol("truncated append_batch_at frames".into())), body);
    }
    if !sync && !seal_after && len < 256 * 1024 {
        let resp = match local_append_batch_at_opts(&store, extent_id, epoch, base_frame_off, chunk_count, &body[32..32 + len], false, false) {
            Ok(()) => ExtentResponse::Unit,
            Err(e) => error_to_response(&e),
        };
        return (resp, body);
    }
    let res = tokio::task::spawn_blocking(move || {
        let frames = &body[32..32 + len];
        let out = if seal_after && base_frame_off == FILE_HEADER_LEN && !local_has_extent(&store, extent_id) {
            local_create_and_seal_batch(&store, extent_id, epoch, chunk_count, frames, sync)
                .map(|()| ExtentResponse::Unit)
        } else {
            local_append_batch_at_opts(&store, extent_id, epoch, base_frame_off, chunk_count, frames, sync, seal_after)
                .map(|()| ExtentResponse::Unit)
        };
        (out, body)
    })
    .await;
    match res {
        Ok((Ok(r), b)) => (r, b),
        Ok((Err(e), b)) => (error_to_response(&e), b),
        Err(e) => (error_to_response(&ExtentError::Io(e.to_string())), Vec::new()),
    }
}
