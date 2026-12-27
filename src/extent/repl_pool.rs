//! Persistent multi-lane `RDBEXT1` TCP peer pool & vectored RPC transport (`26-1`).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;

use super::local_store::LocalExtentStore;
use super::repl_proto::{
    decode_response_owned, response_err_to_extent_error, send_request_vectored, ExtentRequest,
    ExtentResponse,
};
use super::repl_server::{read_wire_frame, read_wire_response_owned};
use super::types::{ChunkSlice, ExtentConfig, ExtentError, ExtentId, ExtentResult};

const MAX_ADAPTIVE_LANES: usize = 16;

struct PeerPool {
    lanes: std::sync::RwLock<Vec<Arc<AsyncMutex<Option<TcpStream>>>>>,
    rr: AtomicUsize,
}

/// Persistent multi-lane TCP client pool speaking `RDBEXT1`.
pub struct ExtentClientPool {
    peers: DashMap<String, Arc<PeerPool>>,
    dead_peers: DashMap<String, std::time::Instant>,
    pub(crate) req_seq: AtomicU64,
    cfg: ExtentConfig,
}

/// Multi-node replicated Extent client combining a local store + remote peer pool.
pub struct ReplicatedExtentCluster {
    pub local_node_id: u64,
    pub local_store: Arc<LocalExtentStore>,
    pub pool: Arc<ExtentClientPool>,
    pub cfg: ExtentConfig,
}

/// Create a new persistent [`ExtentClientPool`].
pub fn new_extent_client_pool(cfg: ExtentConfig) -> Arc<ExtentClientPool> {
    Arc::new(ExtentClientPool {
        peers: DashMap::new(),
        dead_peers: DashMap::new(),
        req_seq: AtomicU64::new(1),
        cfg,
    })
}

/// Create a [`ReplicatedExtentCluster`] combining local segment storage with pooled RPCs.
pub fn new_replicated_extent_cluster(
    local_node_id: u64,
    local_store: Arc<LocalExtentStore>,
    cfg: ExtentConfig,
) -> Arc<ReplicatedExtentCluster> {
    let pool = new_extent_client_pool(cfg.clone());
    Arc::new(ReplicatedExtentCluster {
        local_node_id,
        local_store,
        pool,
        cfg,
    })
}

fn peer_pool(pool: &ExtentClientPool, addr: &str) -> Arc<PeerPool> {
    if let Some(hit) = pool.peers.get(addr) {
        return Arc::clone(hit.value());
    }
    let lane_cnt = pool.cfg.pool_lanes.max(4);
    let lanes: Vec<_> = (0..lane_cnt).map(|_| Arc::new(AsyncMutex::new(None))).collect();
    let fresh = Arc::new(PeerPool { lanes: std::sync::RwLock::new(lanes), rr: AtomicUsize::new(0) });
    let entry = pool.peers.entry(addr.to_string()).or_insert_with(|| Arc::clone(&fresh));
    Arc::clone(entry.value())
}

async fn acquire_peer_lane(pp: &PeerPool) -> tokio::sync::OwnedMutexGuard<Option<TcpStream>> {
    let (fallback, can_grow) = {
        let ls = pp.lanes.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = ls.len().max(1);
        let start = pp.rr.fetch_add(1, Ordering::Relaxed) % n;
        for i in 0..n {
            if let Ok(g) = Arc::clone(&ls[(start + i) % n]).try_lock_owned() {
                return g;
            }
        }
        (Arc::clone(&ls[start]), n < MAX_ADAPTIVE_LANES)
    };
    if can_grow {
        let new_lane = {
            let mut ls = pp.lanes.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            if ls.len() < MAX_ADAPTIVE_LANES {
                let l = Arc::new(AsyncMutex::new(None));
                ls.push(Arc::clone(&l));
                Some(l)
            } else {
                None
            }
        };
        if let Some(l) = new_lane {
            return l.lock_owned().await;
        }
    }
    fallback.lock_owned().await
}


/// In-flight prebuilt RPC handle whose request bytes are already flushed into the TCP socket (`27-1`).
pub(crate) struct PrebuiltInflight {
    addr: String,
    req_id: u64,
    guard: tokio::sync::OwnedMutexGuard<Option<TcpStream>>,
    timeout: Duration,
}

/// Phase 1: Acquire a persistent peer lane and flush `wire` into the TCP socket immediately.
/// Returning before `read_wire_frame` lets the Leader overlap local `fdatasync` with follower disk I/O
/// in the exact same ZIL/fsync window (Raft-style send-before-local-sync, `RPO=0`).
pub(crate) async fn send_prebuilt_lane(
    pool: &ExtentClientPool,
    addr: &str,
    req_id: u64,
    wire: &[u8],
) -> ExtentResult<PrebuiltInflight> {
    let pp = peer_pool(pool, addr);
    let timeout = Duration::from_millis(pool.cfg.io_timeout_ms.max(200));
    let mut guard = acquire_peer_lane(&pp).await;
    for attempt in 0..2 {
        if guard.is_none() {
            let conn = tokio::time::timeout(timeout, TcpStream::connect(addr))
                .await
                .map_err(|_| ExtentError::Io(format!("connect timeout {addr}")))?
                .map_err(|e| ExtentError::Io(format!("connect {addr}: {e}")))?;
            let _ = conn.set_nodelay(true);
            *guard = Some(conn);
        }
        let Some(sock) = guard.as_mut() else {
            return Err(ExtentError::Io("missing pooled socket".into()));
        };
        match tokio::time::timeout(timeout, sock.write_all(wire)).await {
            Ok(Ok(())) => {
                return Ok(PrebuiltInflight { addr: addr.to_string(), req_id, guard, timeout });
            }
            Ok(Err(e)) => {
                *guard = None;
                if attempt == 1 { return Err(ExtentError::Io(e.to_string())); }
            }
            Err(_) => {
                *guard = None;
                if attempt == 1 { return Err(ExtentError::Io(format!("rpc write timeout {addr}"))); }
            }
        }
    }
    Err(ExtentError::Io(format!("rpc write failed {addr}")))
}

/// Phase 2: Await the `RDBEXT1` reply on an already-flushed peer lane (with 1 reconnect retry).
pub(crate) async fn recv_prebuilt_lane(
    pool: &ExtentClientPool,
    mut inflight: PrebuiltInflight,
    wire: &[u8],
) -> ExtentResult<ExtentResponse> {
    let res = if let Some(sock) = inflight.guard.as_mut() {
        tokio::time::timeout(inflight.timeout, read_wire_frame(sock)).await
    } else {
        return extent_rpc_prebuilt(pool, &inflight.addr, inflight.req_id, wire).await;
    };
    match res {
        Ok(Ok((op, resp_id, body))) if resp_id == inflight.req_id => decode_response_owned(op, body),
        Ok(Ok(_)) => {
            *inflight.guard = None;
            Err(ExtentError::Protocol("mismatched req_id".into()))
        }
        Ok(Err(_)) | Err(_) => {
            *inflight.guard = None;
            drop(inflight.guard);
            extent_rpc_prebuilt(pool, &inflight.addr, inflight.req_id, wire).await
        }
    }
}

pub(crate) async fn extent_rpc_prebuilt(
    pool: &ExtentClientPool,
    addr: &str,
    req_id: u64,
    wire: &[u8],
) -> ExtentResult<ExtentResponse> {
    let pp = peer_pool(pool, addr);
    let timeout = Duration::from_millis(pool.cfg.io_timeout_ms.max(200));

    let mut guard = acquire_peer_lane(&pp).await;
    for attempt in 0..2 {
        if guard.is_none() {
            let conn = tokio::time::timeout(timeout, TcpStream::connect(addr))
                .await
                .map_err(|_| ExtentError::Io(format!("connect timeout {addr}")))?
                .map_err(|e| ExtentError::Io(format!("connect {addr}: {e}")))?;
            let _ = conn.set_nodelay(true);
            *guard = Some(conn);
        }
        let Some(sock) = guard.as_mut() else {
            return Err(ExtentError::Io("missing pooled socket".into()));
        };
        let io_res = tokio::time::timeout(timeout, async {
            sock.write_all(wire).await.map_err(|e| ExtentError::Io(e.to_string()))?;
            read_wire_frame(sock).await
        })
        .await;
        match io_res {
            Ok(Ok((op, resp_id, body))) if resp_id == req_id => return decode_response_owned(op, body),
            Ok(Ok(_)) => {
                *guard = None;
                return Err(ExtentError::Protocol("mismatched req_id".into()));
            }
            Ok(Err(e)) => {
                *guard = None;
                if attempt == 1 {
                    return Err(e);
                }
            }
            Err(_) => {
                *guard = None;
                if attempt == 1 {
                    return Err(ExtentError::Io(format!("rpc timeout {addr}")));
                }
            }
        }
    }
    Err(ExtentError::Io(format!("rpc failed {addr}")))
}

/// Fast non-blocking check whether `addr` is within the 200 ms dead-peer cooldown window (`27-3`).
#[inline]
pub(crate) fn alloc_req_id(pool: &ExtentClientPool) -> u64 {
    pool.req_seq.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn is_peer_dead(pool: &ExtentClientPool, addr: &str) -> bool {
    pool.dead_peers.get(addr).is_some_and(|ts| ts.elapsed() < Duration::from_millis(200))
}

/// Execute one `RDBEXT1` RPC against `addr` over a persistent pooled lane (1 reconnect retry).
pub async fn extent_rpc(
    pool: &ExtentClientPool,
    addr: &str,
    req: &ExtentRequest,
) -> ExtentResult<ExtentResponse> {
    if let Some(ts) = pool.dead_peers.get(addr) {
        if ts.elapsed() < Duration::from_millis(200) {
            return Err(ExtentError::Io(format!("peer recently unreachable {addr}")));
        }
    }
    let pp = peer_pool(pool, addr);
    let req_id = pool.req_seq.fetch_add(1, Ordering::Relaxed);
    let timeout = Duration::from_millis(pool.cfg.io_timeout_ms.max(200));

    let mut guard = acquire_peer_lane(&pp).await;
    for attempt in 0..2 {
        if guard.is_none() {
            let conn = match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
                Ok(Ok(c)) => {
                    pool.dead_peers.remove(addr);
                    c
                }
                Ok(Err(e)) => {
                    pool.dead_peers.insert(addr.to_string(), std::time::Instant::now());
                    return Err(ExtentError::Io(format!("connect {addr}: {e}")));
                }
                Err(_) => {
                    pool.dead_peers.insert(addr.to_string(), std::time::Instant::now());
                    return Err(ExtentError::Io(format!("connect timeout {addr}")));
                }
            };
            let _ = conn.set_nodelay(true);
            *guard = Some(conn);
        }
        let Some(sock) = guard.as_mut() else {
            return Err(ExtentError::Io("missing pooled socket".into()));
        };
        let io_res = tokio::time::timeout(timeout, async {
            send_request_vectored(sock, req_id, req, pool.cfg.lz4_enabled).await?;
            read_wire_response_owned(sock).await
        })
        .await;
        match io_res {
            Ok(Ok((resp_id, resp))) if resp_id == req_id => return Ok(resp),
            Ok(Ok(_)) => {
                *guard = None;
                return Err(ExtentError::Protocol("mismatched req_id".into()));
            }
            Ok(Err(e)) => {
                *guard = None;
                if attempt == 1 {
                    return Err(e);
                }
            }
            Err(_) => {
                *guard = None;
                if attempt == 1 {
                    return Err(ExtentError::Io(format!("rpc timeout {addr}")));
                }
            }
        }
    }
    Err(ExtentError::Io(format!("rpc exhausted retries for {addr}")))
}

pub(crate) fn unwrap_rpc_slice(resp: ExtentResponse, req_epoch: u64, extent_id: ExtentId) -> ExtentResult<ChunkSlice> {
    match resp {
        ExtentResponse::Slice(s) => Ok(s),
        ExtentResponse::Err { code, epoch_hint, msg } => {
            Err(response_err_to_extent_error(code, epoch_hint, msg, req_epoch, extent_id))
        }
        _ => Err(ExtentError::Protocol("unexpected rpc response for append".into())),
    }
}

