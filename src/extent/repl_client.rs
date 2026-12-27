//! Persistent pooled `RDBEXT1` client & 3-replica pipeline driver (`22-1`).
//!
//! Features:
//! - Multi-lane persistent TCP connection pool per peer (auto-reconnect + LZ4 wire frames);
//! - Leader -> 2 Followers parallel/pipelined 3-replica append (`AppendAt` exact-offset
//!   replication, strict `EpochFence`, quorum/full `fdatasync` ACK for `RPO=0`);
//! - Local-first zero-copy `pread` Range Read with automatic failover to healthy replicas
//!   on node failure or CRC32C bit-rot detection, plus 256 KiB chunked streaming reads.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use futures::future::join_all;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;

use super::local_store::{
    local_append, local_commit_prepared_batch_opts, local_fence_epoch, local_prepare_batch,
    local_prepare_prebuilt_batch, local_prepare_prebuilt_batch_ret, local_sync_extent, PreparedBatchWrite,
    local_read_range, local_seal, local_unlink, LocalExtentStore,
};
use super::repl_proto::{
    decode_response_owned, frame_append_batch_in_place, response_err_to_extent_error,
    send_request_vectored, ExtentRequest, ExtentResponse, BATCH_WIRE_PREFIX_LEN,
};
use super::repl_server::{read_wire_frame, read_wire_response_owned};
use super::types::{
    ChunkSlice, ExtentConfig, ExtentError, ExtentId, ExtentResult, ExtentStat, ReplicaTarget,
};

const MAX_ADAPTIVE_LANES: usize = 16;

struct PeerPool {
    lanes: std::sync::RwLock<Vec<Arc<AsyncMutex<Option<TcpStream>>>>>,
    rr: AtomicUsize,
}

/// Persistent multi-lane TCP client pool speaking `RDBEXT1`.
pub struct ExtentClientPool {
    peers: DashMap<String, Arc<PeerPool>>,
    dead_peers: DashMap<String, std::time::Instant>,
    req_seq: AtomicU64,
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

async fn extent_rpc_prebuilt(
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

fn unwrap_rpc_slice(resp: ExtentResponse, req_epoch: u64, extent_id: ExtentId) -> ExtentResult<ChunkSlice> {
    match resp {
        ExtentResponse::Slice(s) => Ok(s),
        ExtentResponse::Err { code, epoch_hint, msg } => {
            Err(response_err_to_extent_error(code, epoch_hint, msg, req_epoch, extent_id))
        }
        _ => Err(ExtentError::Protocol("unexpected rpc response for append".into())),
    }
}

/// 3-replica parallel/pipelined append (`RPO=0` + `EpochFence`):
/// writes locally first to assign exact `(offset, crc32c)`, fans out `AppendAt` in parallel
/// to remote replicas, and returns `Ok(ChunkSlice)` only once `acked >= required_acks`.
pub async fn replicated_append(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    payload: &[u8],
    replicas: &[ReplicaTarget],
    required_acks: usize,
) -> ExtentResult<ChunkSlice> {
    if replicas.is_empty() || required_acks == 0 || required_acks > replicas.len() {
        return Err(ExtentError::InvalidArg("invalid replica set or required_acks".into()));
    }
    let has_local = replicas.iter().any(|r| r.node_id == cluster.local_node_id);
    if !has_local {
        return Err(ExtentError::InvalidArg("leader must belong to replica set".into()));
    }
    // 1. Local leader append (`fdatasync` `RPO=0` + assigns canonical `offset` & `crc32c`).
    let st_c = Arc::clone(&cluster.local_store);
    let pl_c = payload.to_vec();
    let slice = tokio::task::spawn_blocking(move || local_append(&st_c, extent_id, epoch, &pl_c))
        .await
        .map_err(|e| ExtentError::Io(e.to_string()))??;

    let mut acked = 1usize;
    if acked >= required_acks && replicas.len() == 1 {
        return Ok(slice);
    }

    // 2. Parallel `AppendAt` fan-out to remote followers over pooled TCP lanes.
    let req = ExtentRequest::AppendAt {
        extent_id,
        epoch,
        offset: slice.offset,
        crc32c: slice.crc32c,
        payload: payload.to_vec(),
    };
    let futs: Vec<_> = replicas
        .iter()
        .filter(|r| r.node_id != cluster.local_node_id)
        .map(|r| {
            let pool = Arc::clone(&cluster.pool);
            let addr = r.addr.clone();
            let req_c = req.clone();
            async move {
                let res = extent_rpc(&pool, &addr, &req_c).await?;
                unwrap_rpc_slice(res, epoch, extent_id)
            }
        })
        .collect();
    let outcomes = join_all(futs).await;
    let mut last_err = String::new();
    for oc in outcomes {
        match oc {
            Ok(_) => acked += 1,
            Err(e @ ExtentError::StaleEpoch { .. }) => return Err(e),
            Err(e) => last_err = e.to_string(),
        }
    }
    if acked >= required_acks {
        Ok(slice)
    } else {
        Err(ExtentError::QuorumFailed {
            acked,
            needed: required_acks,
            detail: last_err,
        })
    }
}

async fn commit_prepared_batch_replicas_ret(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    mut prep: PreparedBatchWrite,
    replicas: &[ReplicaTarget],
    required_acks: usize,
    sync: bool,
) -> (ExtentResult<Vec<ChunkSlice>>, Vec<u8>) {
    let base_off = prep.base_frame_off;
    let end_off = prep.end_off;
    let frames_end = prep.raw_frames.len();
    let token = prep.token;
    let shared_req_id = cluster.pool.req_seq.fetch_add(1, Ordering::Relaxed);
    if let Err(e) = frame_append_batch_in_place(
        &mut prep.raw_frames,
        shared_req_id,
        extent_id,
        epoch,
        base_off,
        prep.chunk_count,
        sync,
    ) {
        return (Err(e), prep.raw_frames);
    }
    let shared_wire = Arc::new(prep.raw_frames);

    let remote_futs: Vec<_> = replicas
        .iter()
        .filter(|r| r.node_id != cluster.local_node_id)
        .map(|r| {
            let pool = Arc::clone(&cluster.pool);
            let addr = r.addr.clone();
            let wire_c = Arc::clone(&shared_wire);
            async move {
                match extent_rpc_prebuilt(&pool, &addr, shared_req_id, &wire_c).await? {
                    ExtentResponse::Unit => Ok(()),
                    ExtentResponse::Err { code, epoch_hint, msg } => {
                        Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id))
                    }
                    _ => Err(ExtentError::Protocol("unexpected append_batch_at response".into())),
                }
            }
        })
        .collect();

    let (local_res, remote_res) = if sync {
        let st_c = Arc::clone(&cluster.local_store);
        let raw_local = Arc::clone(&shared_wire);
        let local_fut = tokio::task::spawn_blocking(move || {
            local_commit_prepared_batch_opts(
                &st_c, extent_id, base_off, end_off,
                &raw_local[BATCH_WIRE_PREFIX_LEN..frames_end], token, true,
            )
        });
        tokio::join!(local_fut, join_all(remote_futs))
    } else {
        // !sync only executes a ~20us page-cache pwrite64 (no fdatasync): run directly to skip spawn_blocking hop!
        let lr = Ok(local_commit_prepared_batch_opts(
            &cluster.local_store, extent_id, base_off, end_off,
            &shared_wire[BATCH_WIRE_PREFIX_LEN..frames_end], token, false,
        ));
        (lr, join_all(remote_futs).await)
    };
    let mut acked = 0usize;
    let mut last_err = String::new();
    let recycled = Arc::try_unwrap(shared_wire).unwrap_or_default();
    match local_res {
        Ok(Ok(())) => acked += 1,
        Ok(Err(e @ ExtentError::StaleEpoch { .. })) => return (Err(e), recycled),
        Ok(Err(e)) => last_err = e.to_string(),
        Err(e) => last_err = e.to_string(),
    }
    for oc in remote_res {
        match oc {
            Ok(()) => acked += 1,
            Err(e @ ExtentError::StaleEpoch { .. }) => return (Err(e), recycled),
            Err(e) => last_err = e.to_string(),
        }
    }
    let out = if acked >= required_acks {
        Ok(prep.slices)
    } else {
        Err(ExtentError::QuorumFailed { acked, needed: required_acks, detail: last_err })
    };
    (out, recycled)
}

async fn commit_prepared_batch_replicas(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    prep: PreparedBatchWrite,
    replicas: &[ReplicaTarget],
    required_acks: usize,
    sync: bool,
) -> ExtentResult<Vec<ChunkSlice>> {
    commit_prepared_batch_replicas_ret(cluster, extent_id, epoch, prep, replicas, required_acks, sync).await.0
}

/// Parallel 3-replica multi-frame batch append (`24-1`): reserves contiguous offsets on Leader,
/// then executes local `write_all_at + fdatasync` AND remote `OP_APPEND_BATCH_AT` fan-out
/// simultaneously via `tokio::join!` (1 `fdatasync` RTT across all 3 nodes for the entire wave, `RPO=0`).
pub async fn replicated_append_batch(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    payloads: &[Vec<u8>],
    replicas: &[ReplicaTarget],
    required_acks: usize,
) -> ExtentResult<Vec<ChunkSlice>> {
    if required_acks == 0 || required_acks > replicas.len() {
        return Err(ExtentError::InvalidArg("invalid required_acks".into()));
    }
    if !replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        return Err(ExtentError::InvalidArg("leader must belong to replica set".into()));
    }
    let refs: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
    let prep = local_prepare_batch(&cluster.local_store, extent_id, epoch, &refs)?;
    commit_prepared_batch_replicas(cluster, extent_id, epoch, prep, replicas, required_acks, true).await
}

/// Single-pass zero-copy 3-replica batch append for pre-packed `[56B prefix | XCHK frames]` (`24-1`).
#[allow(clippy::too_many_arguments)]
pub async fn replicated_append_prebuilt_batch(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    raw_wire: Vec<u8>,
    payload_lens: &[u32],
    crcs: &[u32],
    replicas: &[ReplicaTarget],
    required_acks: usize,
) -> ExtentResult<Vec<ChunkSlice>> {
    if required_acks == 0 || required_acks > replicas.len() {
        return Err(ExtentError::InvalidArg("invalid required_acks".into()));
    }
    if !replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        return Err(ExtentError::InvalidArg("leader must belong to replica set".into()));
    }
    let prep = local_prepare_prebuilt_batch(
        &cluster.local_store, extent_id, epoch, raw_wire, payload_lens, crcs,
    )?;
    commit_prepared_batch_replicas(cluster, extent_id, epoch, prep, replicas, required_acks, true).await
}

/// Seal `extent_id` across local & remote replicas (makes segment immutable cluster-wide).
pub async fn replicated_seal(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    replicas: &[ReplicaTarget],
) -> ExtentResult<ExtentStat> {
    let st_c = Arc::clone(&cluster.local_store);
    let stat = tokio::task::spawn_blocking(move || local_seal(&st_c, extent_id, epoch))
        .await
        .map_err(|e| ExtentError::Io(e.to_string()))??;
    let req = ExtentRequest::Seal { extent_id, epoch };
    let futs: Vec<_> = replicas
        .iter()
        .filter(|r| r.node_id != cluster.local_node_id)
        .map(|r| {
            let pool = Arc::clone(&cluster.pool);
            let addr = r.addr.clone();
            let req_c = req.clone();
            async move {
                match extent_rpc(&pool, &addr, &req_c).await? {
                    ExtentResponse::Stat(_) => Ok(()),
                    ExtentResponse::Err { code, epoch_hint, msg } => {
                        Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id))
                    }
                    _ => Err(ExtentError::Protocol("unexpected seal response".into())),
                }
            }
        })
        .collect();
    for res in join_all(futs).await {
        if let Err(e @ ExtentError::StaleEpoch { .. }) = res {
            return Err(e);
        }
    }
    Ok(stat)
}

/// Advance `EpochFence` across all reachable replicas (fences split-brain old leaders).
pub async fn replicated_fence_epoch(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    new_epoch: u64,
    replicas: &[ReplicaTarget],
) -> ExtentResult<usize> {
    let mut fenced = 0usize;
    if replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        let st_c = Arc::clone(&cluster.local_store);
        if tokio::task::spawn_blocking(move || local_fence_epoch(&st_c, extent_id, new_epoch))
            .await
            .is_ok_and(|r| r.is_ok())
        {
            fenced += 1;
        }
    }
    let req = ExtentRequest::FenceEpoch { extent_id, epoch: new_epoch };
    let futs: Vec<_> = replicas
        .iter()
        .filter(|r| r.node_id != cluster.local_node_id)
        .map(|r| {
            let pool = Arc::clone(&cluster.pool);
            let addr = r.addr.clone();
            let req_c = req.clone();
            async move { extent_rpc(&pool, &addr, &req_c).await }
        })
        .collect();
    for res in join_all(futs).await {
        if matches!(res, Ok(ExtentResponse::Unit)) {
            fenced += 1;
        }
    }
    Ok(fenced)
}

/// Local-first Range Read with automatic failover across healthy replicas (and CRC32C verification).
pub async fn replicated_read_range(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    offset: u64,
    len: usize,
    expected_crc: Option<u32>,
    replicas: &[ReplicaTarget],
) -> ExtentResult<Vec<u8>> {
    let mut last_err = ExtentError::NotFound(extent_id);
    if replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        let local_res = if len <= 1024 * 1024 {
            local_read_range(&cluster.local_store, extent_id, offset, len, expected_crc)
        } else {
            let st_c = Arc::clone(&cluster.local_store);
            tokio::task::spawn_blocking(move || {
                local_read_range(&st_c, extent_id, offset, len, expected_crc)
            })
            .await
            .map_err(|e| ExtentError::Io(e.to_string()))
            .and_then(|r| r)
        };
        match local_res {
            Ok(bytes) => return Ok(bytes),
            Err(e) => last_err = e,
        }
    }
    let req = ExtentRequest::ReadRange {
        extent_id,
        offset,
        len: len as u32,
        expected_crc,
    };
    for r in replicas.iter().filter(|r| r.node_id != cluster.local_node_id) {
        match extent_rpc(&cluster.pool, &r.addr, &req).await {
            Ok(ExtentResponse::Bytes(data)) => return Ok(data),
            Ok(ExtentResponse::Err { code, epoch_hint, msg }) => {
                last_err = response_err_to_extent_error(code, epoch_hint, msg, 0, extent_id);
            }
            Ok(_) => last_err = ExtentError::Protocol("unexpected read_range response".into()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Stream `[offset..offset+total_len)` in `cfg.stream_chunk_bytes` (256 KiB) chunks with per-chunk failover.
pub async fn replicated_read_stream<F>(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    offset: u64,
    total_len: u64,
    replicas: &[ReplicaTarget],
    mut on_chunk: F,
) -> ExtentResult<u64>
where
    F: FnMut(&[u8]) -> ExtentResult<()>,
{
    let step = cluster.cfg.stream_chunk_bytes.max(4096) as u64;
    let mut pos = 0u64;
    while pos < total_len {
        let take = (total_len - pos).min(step) as usize;
        let chunk =
            replicated_read_range(cluster, extent_id, offset + pos, take, None, replicas).await?;
        on_chunk(&chunk)?;
        pos += chunk.len() as u64;
    }
    Ok(pos)
}

/// Unlink `extent_id` across local & remote replicas (`O(1)` segment reclamation).
pub async fn replicated_unlink(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    replicas: &[ReplicaTarget],
) -> ExtentResult<usize> {
    let mut removed = 0usize;
    if replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        let st_c = Arc::clone(&cluster.local_store);
        if tokio::task::spawn_blocking(move || local_unlink(&st_c, extent_id, epoch))
            .await
            .is_ok_and(|r| r.is_ok())
        {
            removed += 1;
        }
    }
    let req = ExtentRequest::Unlink { extent_id, epoch };
    let futs: Vec<_> = replicas
        .iter()
        .filter(|r| r.node_id != cluster.local_node_id)
        .map(|r| {
            let pool = Arc::clone(&cluster.pool);
            let addr = r.addr.clone();
            let req_c = req.clone();
            async move { extent_rpc(&pool, &addr, &req_c).await }
        })
        .collect();
    for res in join_all(futs).await {
        if matches!(res, Ok(ExtentResponse::Unit)) {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Streaming 3-replica parallel single-chunk append (`24-2`): executes Leader + Followers in
/// parallel via `OP_APPEND_BATCH_AT` (`sync = false` for intermediate chunks, `sync = true`
/// on the final chunk to flush all prior chunks in ONE coalesced `fdatasync`, `RPO=0`).
pub async fn replicated_append_stream_chunk(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    payload: &[u8],
    replicas: &[ReplicaTarget],
    required_acks: usize,
    sync: bool,
) -> ExtentResult<ChunkSlice> {
    if required_acks == 0 || required_acks > replicas.len() {
        return Err(ExtentError::InvalidArg("invalid required_acks".into()));
    }
    if !replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        return Err(ExtentError::InvalidArg("leader must belong to replica set".into()));
    }
    let refs = [payload];
    let prep = local_prepare_batch(&cluster.local_store, extent_id, epoch, &refs)?;
    let slices = commit_prepared_batch_replicas(
        cluster, extent_id, epoch, prep, replicas, required_acks, sync,
    ).await?;
    slices.into_iter().next().ok_or_else(|| ExtentError::Io("empty stream chunk slice".into()))
}

/// Parallel `fdatasync` barrier across all replicas of `extent_id` (`OP_SYNC`, `RPO=0`).
pub async fn replicated_sync(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    replicas: &[ReplicaTarget],
    required_acks: usize,
) -> ExtentResult<()> {
    let st_c = Arc::clone(&cluster.local_store);
    let local_fut = tokio::task::spawn_blocking(move || local_sync_extent(&st_c, extent_id, epoch));
    let req = ExtentRequest::Sync { extent_id, epoch };
    let remote_futs: Vec<_> = replicas
        .iter()
        .filter(|r| r.node_id != cluster.local_node_id)
        .map(|r| {
            let pool = Arc::clone(&cluster.pool);
            let addr = r.addr.clone();
            let req_c = req.clone();
            async move {
                match extent_rpc(&pool, &addr, &req_c).await? {
                    ExtentResponse::Unit => Ok(()),
                    ExtentResponse::Err { code, epoch_hint, msg } => {
                        Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id))
                    }
                    _ => Err(ExtentError::Protocol("unexpected sync response".into())),
                }
            }
        })
        .collect();
    let (lr, rrs) = tokio::join!(local_fut, join_all(remote_futs));
    let mut acked = usize::from(matches!(lr, Ok(Ok(()))));
    let mut last_err = String::new();
    for oc in rrs {
        match oc {
            Ok(()) => acked += 1,
            Err(e @ ExtentError::StaleEpoch { .. }) => return Err(e),
            Err(e) => last_err = e.to_string(),
        }
    }
    if acked >= required_acks {
        Ok(())
    } else {
        Err(ExtentError::QuorumFailed { acked, needed: required_acks, detail: last_err })
    }
}

/// Zero-copy, zero-`mmap` streaming single-chunk append (`24-2`): consumes a pre-framed
/// `[56B prefix | 24B XCHK hdr | payload | 4B XCHK hcrc]` buffer and returns it for reuse.
#[allow(clippy::too_many_arguments)]
pub async fn replicated_append_framed_stream_chunk(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    framed_buf: Vec<u8>,
    payload_len: u32,
    payload_crc: u32,
    replicas: &[ReplicaTarget],
    required_acks: usize,
    sync: bool,
) -> (ExtentResult<ChunkSlice>, Vec<u8>) {
    if required_acks == 0 || required_acks > replicas.len() {
        return (Err(ExtentError::InvalidArg("invalid required_acks".into())), framed_buf);
    }
    if !replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        return (Err(ExtentError::InvalidArg("leader must belong to replica set".into())), framed_buf);
    }
    let lens = [payload_len];
    let crcs = [payload_crc];
    let prep = match local_prepare_prebuilt_batch_ret(
        &cluster.local_store, extent_id, epoch, framed_buf, &lens, &crcs,
    ) {
        Ok(p) => p,
        Err((e, buf)) => return (Err(e), buf),
    };
    let (res, recycled) = commit_prepared_batch_replicas_ret(
        cluster, extent_id, epoch, prep, replicas, required_acks, sync,
    ).await;
    let slice_res = res.and_then(|v| {
        v.into_iter().next().ok_or_else(|| ExtentError::Io("empty stream chunk slice".into()))
    });
    (slice_res, recycled)
}
