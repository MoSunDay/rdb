//! Bounded persistent pre-authenticated `sql_rpc` TCP connection pool (`21-1`).
//!
//! Eliminates per-RPC TCP handshake + `Req::Auth` RTT + `shutdown()` overhead by
//! pooling pre-authenticated binary `RDB2PC1` connections keyed by
//! `(sql_rpc_addr, token_hash)`. Stale idle connections transparently reconnect once.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

use super::client::REQUEST_TIMEOUT;
use super::proto::{self, Req, Resp};

const MAX_IDLE_PER_PEER: usize = 64;
const IDLE_TTL: Duration = Duration::from_secs(50);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolKey {
    addr: String,
    token_hash: u128,
    token_len: usize,
}

struct PooledConn {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    last_used: Instant,
}

type PeerQueue = Arc<Mutex<Vec<PooledConn>>>;

static POOL: OnceLock<DashMap<PoolKey, PeerQueue>> = OnceLock::new();
static POOL_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_MISSES: AtomicU64 = AtomicU64::new(0);

fn pool_map() -> &'static DashMap<PoolKey, PeerQueue> {
    POOL.get_or_init(DashMap::new)
}

#[inline]
fn token_fingerprint(token: &str) -> u128 {
    // FNV-1a 128-bit digest so plaintext tokens are never stored in pool keys.
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for &b in token.as_bytes() {
        h ^= b as u128;
        h = h.wrapping_mul(PRIME);
    }
    h
}

fn make_key(addr: &str, token: &str) -> PoolKey {
    PoolKey {
        addr: addr.to_string(),
        token_hash: token_fingerprint(token),
        token_len: token.len(),
    }
}

fn peer_queue(key: &PoolKey) -> PeerQueue {
    if let Some(q) = pool_map().get(key) {
        return Arc::clone(&q);
    }
    pool_map()
        .entry(key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(Vec::with_capacity(16))))
        .clone()
}

fn pop_idle(queue: &PeerQueue) -> Option<PooledConn> {
    let now = Instant::now();
    let mut guard = queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while let Some(conn) = guard.pop() {
        if now.duration_since(conn.last_used) <= IDLE_TTL {
            return Some(conn);
        }
    }
    None
}

fn return_idle(queue: &PeerQueue, mut conn: PooledConn) {
    conn.last_used = Instant::now();
    let mut guard = queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() < MAX_IDLE_PER_PEER {
        guard.push(conn);
    }
}

async fn connect_and_auth(addr: &str, token: &str) -> Result<PooledConn, String> {
    let stream = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream.set_nodelay(true).ok();
    let (mut reader, mut writer) = stream.into_split();
    if !token.is_empty() {
        let auth = Req::Auth {
            token: token.to_string(),
        };
        proto::send_bin_req(&mut writer, &auth)
            .await
            .map_err(|e| e.to_string())?;
        match proto::recv_resp_auto(&mut reader)
            .await
            .map_err(|e| e.to_string())?
        {
            Resp::Ack => {}
            other => return Err(format!("sql rpc auth failed: {other:?}")),
        }
    }
    Ok(PooledConn {
        reader,
        writer,
        last_used: Instant::now(),
    })
}

async fn exchange(conn: &mut PooledConn, req: &Req) -> Result<Resp, String> {
    proto::send_bin_req(&mut conn.writer, req)
        .await
        .map_err(|e| e.to_string())?;
    proto::recv_resp_auto(&mut conn.reader)
        .await
        .map_err(|e| e.to_string())
}

/// Execute one SQL RPC request using a persistent pre-authenticated binary
/// `RDB2PC1` connection from the pool. Transparently reconnects once if a
/// pooled idle socket was closed by the remote server.
pub async fn request_pooled(sql_rpc_addr: &str, token: &str, req: &Req) -> Result<Resp, String> {
    let key = make_key(sql_rpc_addr, token);
    let queue = peer_queue(&key);
    let work = async {
        if let Some(mut conn) = pop_idle(&queue) {
            POOL_HITS.fetch_add(1, Ordering::Relaxed);
            if let Ok(resp) = exchange(&mut conn, req).await {
                return_idle(&queue, conn);
                return Ok(resp);
            }
        }
        POOL_MISSES.fetch_add(1, Ordering::Relaxed);
        let mut conn = connect_and_auth(sql_rpc_addr, token).await?;
        let resp = exchange(&mut conn, req).await?;
        return_idle(&queue, conn);
        Ok(resp)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, work)
        .await
        .map_err(|_| format!("request to {sql_rpc_addr} timed out"))?
}

/// Cumulative `(pool_hits, pool_misses)` telemetry counters.
pub fn pool_stats() -> (u64, u64) {
    (
        POOL_HITS.load(Ordering::Relaxed),
        POOL_MISSES.load(Ordering::Relaxed),
    )
}

/// Drop all cached idle connections (used by tests when restarting servers on the same port).
pub fn clear_pool() {
    pool_map().clear();
}

#[cfg(test)]
#[path = "bin_pool_tests.rs"]
mod tests;
