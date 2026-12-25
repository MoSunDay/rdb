//! Raft RPC server for rcache: accepts connections on the node's
//! RaftTCPAddress, optionally authenticates via `raft_token`, reads
//! length-prefixed JSON frames and dispatches them to openraft.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::rcache::transport::{
    apply_tcp_keepalive, read_frame, write_frame, InMsg, OutMsg, AUTH_FRAME_PREFIX,
};
use crate::rcache::RdbRaft;
use crate::utils;

/// How long an accepted connection may sit with no inbound frame before
/// it is closed.
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const AUTH_READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNS: usize = 256;

/// Bind `addr` and serve raft RPCs forever (unauthenticated; test compat).
pub async fn serve(addr: String, raft: Arc<RdbRaft>) -> io::Result<()> {
    serve_with_auth(addr, raft, String::new(), Vec::new()).await
}

/// Bind `addr` and serve raft RPCs with token authentication and IP filtering.
pub async fn serve_with_auth(
    addr: String,
    raft: Arc<RdbRaft>,
    token: String,
    allow_ips: Vec<String>,
) -> io::Result<()> {
    let listener = TcpListener::bind(&addr).await?;
    serve_on_with_auth(listener, raft, token, allow_ips).await
}

/// Serve on an already bound listener (unauthenticated; test compat).
pub async fn serve_on(listener: TcpListener, raft: Arc<RdbRaft>) -> io::Result<()> {
    serve_on_with_auth(listener, raft, String::new(), Vec::new()).await
}

/// Serve on an already bound listener with optional token auth and IP filter.
pub async fn serve_on_with_auth(
    listener: TcpListener,
    raft: Arc<RdbRaft>,
    token: String,
    allow_ips: Vec<String>,
) -> io::Result<()> {
    let sem = Arc::new(Semaphore::new(MAX_CONNS));
    let token = Arc::new(token);
    let allow_ips = Arc::new(allow_ips);
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                if !utils::ip_allowed(&allow_ips, peer) {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                    eprintln!("rcache raft rpc: connection limit ({MAX_CONNS}) reached");
                    continue;
                };
                let raft = raft.clone();
                let token = token.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle_conn(stream, raft, &token).await {
                        if e.kind() != io::ErrorKind::UnexpectedEof
                            && e.kind() != io::ErrorKind::TimedOut
                        {
                            eprintln!("rcache raft rpc: connection {peer} failed: {e}");
                        }
                    }
                });
            }
            Err(e) => {
                eprintln!("rcache raft rpc: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

async fn handle_conn(mut stream: TcpStream, raft: Arc<RdbRaft>, token: &str) -> io::Result<()> {
    apply_tcp_keepalive(&stream);
    if !token.is_empty() {
        let auth_frame = match timeout(AUTH_READ_TIMEOUT, read_frame(&mut stream)).await {
            Ok(res) => res?,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "raft rpc auth timeout",
                ))
            }
        };
        let Some(got) = auth_frame.strip_prefix(AUTH_FRAME_PREFIX) else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "raft rpc missing auth frame",
            ));
        };
        if !utils::ct_eq(got, token.as_bytes()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "raft rpc invalid token",
            ));
        }
    }
    loop {
        let frame = match timeout(IDLE_READ_TIMEOUT, read_frame(&mut stream)).await {
            Ok(res) => res?,
            Err(_elapsed) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no frame for {IDLE_READ_TIMEOUT:?}; closing"),
                ));
            }
        };
        let msg: InMsg = serde_json::from_slice(&frame).map_err(|e| {
            eprintln!("rcache raft rpc: dropping malformed frame: {e}");
            io::Error::new(io::ErrorKind::InvalidData, e)
        })?;
        let out = dispatch(msg, &raft).await;
        let payload =
            serde_json::to_vec(&out).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        timeout(WRITE_TIMEOUT, write_frame(&mut stream, &payload))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "raft rpc write timeout"))??;
    }
}

async fn dispatch(msg: InMsg, raft: &RdbRaft) -> OutMsg {
    match msg {
        InMsg::AppendEntries(req) => OutMsg::AppendEntries(raft.append_entries(req).await),
        InMsg::Vote(req) => OutMsg::Vote(raft.vote(req).await),
        InMsg::InstallSnapshot(req) => OutMsg::InstallSnapshot(raft.install_snapshot(req).await),
    }
}
