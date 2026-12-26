//! Async TCP `RDBEXT1` server handling replica Append/Seal/ReadRange/Unlink/Stat RPCs (`22-1`).

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::local_store::{
    local_append, local_append_at, local_fence_epoch, local_read_range, local_seal, local_stat,
    local_unlink, LocalExtentStore,
};
use super::repl_proto::{
    decode_request, encode_response, error_to_response, unwrap_body, ExtentRequest, ExtentResponse,
    WIRE_HEADER_LEN, WIRE_MAGIC,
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

pub(crate) async fn read_wire_frame(sock: &mut TcpStream) -> ExtentResult<(u8, u64, Vec<u8>)> {
    let mut hdr = [0u8; WIRE_HEADER_LEN];
    sock.read_exact(&mut hdr)
        .await
        .map_err(|e| ExtentError::Io(e.to_string()))?;
    if hdr[0..7] != WIRE_MAGIC {
        return Err(ExtentError::Protocol("invalid RDBEXT1 magic".into()));
    }
    let op = hdr[7];
    let flags = hdr[8];
    let req_id = u64::from_le_bytes(
        hdr[12..20]
            .try_into()
            .map_err(|_| ExtentError::Protocol("bad req_id".into()))?,
    );
    let body_len = u32::from_le_bytes(
        hdr[20..24]
            .try_into()
            .map_err(|_| ExtentError::Protocol("bad body_len".into()))?,
    ) as usize;
    if body_len > MAX_EXTENT_FRAME_BYTES + 1024 {
        return Err(ExtentError::Protocol(format!("wire frame too large: {body_len}")));
    }
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        sock.read_exact(&mut body)
            .await
            .map_err(|e| ExtentError::Io(e.to_string()))?;
    }
    let mut crc_b = [0u8; 4];
    sock.read_exact(&mut crc_b)
        .await
        .map_err(|e| ExtentError::Io(e.to_string()))?;
    let crc = u32::from_le_bytes(crc_b);
    let raw = unwrap_body(flags, &body, crc)?;
    Ok((op, req_id, raw))
}

async fn serve_conn(
    mut sock: TcpStream,
    store: Arc<LocalExtentStore>,
    lz4: bool,
    stop_rx: &mut watch::Receiver<bool>,
) -> ExtentResult<()> {
    loop {
        let frame = tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    return Ok(());
                }
                continue;
            }
            r = read_wire_frame(&mut sock) => match r {
                Ok(v) => v,
                Err(_) => return Ok(()),
            }
        };
        let (op, req_id, body) = frame;
        let resp = match decode_request(op, &body) {
            Ok(req) => dispatch_request(Arc::clone(&store), req).await,
            Err(e) => error_to_response(&e),
        };
        let wire = encode_response(req_id, &resp, lz4)?;
        if sock.write_all(&wire).await.is_err() {
            return Ok(());
        }
    }
}

async fn dispatch_request(store: Arc<LocalExtentStore>, req: ExtentRequest) -> ExtentResponse {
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
    })
    .await;
    match res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => error_to_response(&e),
        Err(e) => error_to_response(&ExtentError::Io(e.to_string())),
    }
}
