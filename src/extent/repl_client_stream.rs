//! Replicated seal, epoch fence, failover read/stream, unlink & streaming append split from `extent::repl_client` (`29-3`).

use std::sync::Arc;

use futures::future::join_all;

use super::super::local_store::{
    local_fence_epoch, local_prepare_batch, local_prepare_prebuilt_batch_ret, local_read_range,
    local_seal, local_sync_extent, local_unlink,
};
use super::super::repl_pool::{extent_rpc, ReplicatedExtentCluster};
use super::super::repl_proto::{
    response_err_to_extent_error, ExtentRequest, ExtentResponse,
};
use super::super::types::{
    ChunkSlice, ExtentError, ExtentId, ExtentResult, ExtentStat, ReplicaTarget,
};
use super::{commit_prepared_batch_replicas, commit_prepared_batch_replicas_ret};

/// Parallel local + remote `Seal` (1x concurrent `fdatasync` across all replicas, `RPO=0`).
pub async fn replicated_seal_quorum(
    cluster: &ReplicatedExtentCluster, extent_id: ExtentId, epoch: u64,
    replicas: &[ReplicaTarget], required_acks: usize,
) -> ExtentResult<ExtentStat> {
    let st_c = Arc::clone(&cluster.local_store);
    let local_fut = tokio::task::spawn_blocking(move || local_seal(&st_c, extent_id, epoch));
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
    let (local_res, remote_res) = tokio::join!(local_fut, join_all(futs));
    let stat = local_res.map_err(|e| ExtentError::Io(e.to_string()))??;
    let mut acked = 1usize;
    let mut last_err = String::new();
    for res in remote_res {
        match res {
            Ok(()) => acked += 1,
            Err(e @ ExtentError::StaleEpoch { .. }) => return Err(e),
            Err(e) => last_err = e.to_string(),
        }
    }
    if required_acks > 0 && acked < required_acks {
        return Err(ExtentError::QuorumFailed { acked, needed: required_acks, detail: last_err });
    }
    Ok(stat)
}

/// Seal `extent_id` across local & remote replicas in parallel (makes segment immutable cluster-wide).
pub async fn replicated_seal(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    replicas: &[ReplicaTarget],
) -> ExtentResult<ExtentStat> {
    replicated_seal_quorum(cluster, extent_id, epoch, replicas, 1).await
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
    cluster: &ReplicatedExtentCluster, extent_id: ExtentId, offset: u64,
    len: usize, expected_crc: Option<u32>, replicas: &[ReplicaTarget],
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
    let has_local = replicas.iter().any(|r| r.node_id == cluster.local_node_id);
    let local_fut = async {
        if !has_local {
            return 0usize;
        }
        let st_c = Arc::clone(&cluster.local_store);
        usize::from(
            tokio::task::spawn_blocking(move || local_unlink(&st_c, extent_id, epoch))
                .await
                .is_ok_and(|r| r.is_ok()),
        )
    };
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
    let (local_rm, remote_res) = tokio::join!(local_fut, join_all(futs));
    let mut removed = local_rm;
    for res in remote_res {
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
        cluster, extent_id, epoch, prep, replicas, required_acks, sync, false,
    ).await;
    let slice_res = res.and_then(|v| {
        v.into_iter().next().ok_or_else(|| ExtentError::Io("empty stream chunk slice".into()))
    });
    (slice_res, recycled)
}
