//! SQL 2PC & scatter-gather RPC client (`21-1` pooled binary `RDB2PC1` fast path).

use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use super::conn_pool;
use super::proto::{self, Req, Resp};

/// Connect+request+reply budget (loopback LANs need far less; a hung
/// participant must not stall the coordinator's commit path).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Send `req` to the participant at `sql_rpc_addr`, return its reply.
pub async fn request(sql_rpc_addr: &str, req: &Req) -> Result<Resp, String> {
    request_authed(sql_rpc_addr, "", req).await
}

/// Authenticated SQL RPC request routed through the persistent pre-authenticated
/// binary `RDB2PC1` connection pool.
pub async fn request_authed(sql_rpc_addr: &str, token: &str, req: &Req) -> Result<Resp, String> {
    conn_pool::request_pooled(sql_rpc_addr, token, req).await
}

/// Legacy single-shot JSON SQL RPC request (retained for wire compatibility tests).
pub async fn request_authed_json(
    sql_rpc_addr: &str,
    token: &str,
    req: &Req,
) -> Result<Resp, String> {
    let work = async {
        let stream = TcpStream::connect(sql_rpc_addr)
            .await
            .map_err(|e| format!("connect {sql_rpc_addr}: {e}"))?;
        stream.set_nodelay(true).ok();
        let (mut r, mut w) = stream.into_split();
        if !token.is_empty() {
            let auth = Req::Auth {
                token: token.to_string(),
            };
            proto::send(&mut w, &auth)
                .await
                .map_err(|e| e.to_string())?;
            match proto::recv::<_, Resp>(&mut r)
                .await
                .map_err(|e| e.to_string())?
            {
                Resp::Ack => {}
                other => return Err(format!("sql rpc auth failed: {other:?}")),
            }
        }
        proto::send(&mut w, req).await.map_err(|e| e.to_string())?;
        w.shutdown().await.map_err(|e| e.to_string())?;
        proto::recv::<_, Resp>(&mut r)
            .await
            .map_err(|e| e.to_string())
    };
    tokio::time::timeout(REQUEST_TIMEOUT, work)
        .await
        .map_err(|_| format!("request to {sql_rpc_addr} timed out"))?
}
