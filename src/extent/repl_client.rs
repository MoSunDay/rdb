//! Multi-node 3-replica `RDBEXT1` append/batch/seal/fence/read/unlink driver (`22-1`, `26-1`).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use futures::future::join_all;

use super::local_store::{local_create_and_seal_batch, local_has_extent,
    local_append, local_commit_prepared_batch_opts, local_prepare_batch,
    local_prepare_prebuilt_batch, local_prepare_prebuilt_batch_ret, PreparedBatchWrite,
};
use super::repl_pool::{recv_prebuilt_lane, send_prebuilt_lane};
pub use super::repl_pool::{
    extent_rpc, new_extent_client_pool, new_replicated_extent_cluster, ExtentClientPool,
    ReplicatedExtentCluster,
};
use super::repl_pool::{extent_rpc_prebuilt, unwrap_rpc_slice};
use super::segment_codec::{CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN};
use super::repl_proto::{
    frame_append_batch_in_place, maybe_compress_batch_wire, response_err_to_extent_error, ExtentRequest, ExtentResponse,
    BATCH_WIRE_PREFIX_LEN,
};
use super::types::{ChunkSlice, ExtentError, ExtentId, ExtentResult, ReplicaTarget};

pub async fn replicated_append(
    cluster: &ReplicatedExtentCluster, extent_id: ExtentId, epoch: u64,
    payload: &[u8], replicas: &[ReplicaTarget], required_acks: usize,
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

#[allow(clippy::too_many_arguments)]
async fn commit_prepared_batch_replicas_ret(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    mut prep: PreparedBatchWrite,
    replicas: &[ReplicaTarget],
    required_acks: usize,
    sync: bool,
    seal_after: bool,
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
        seal_after,
    ) {
        return (Err(e), prep.raw_frames);
    }
    let shared_wire = Arc::new(prep.raw_frames);
    let remote_addrs: Vec<String> = replicas
        .iter()
        .filter(|r| r.node_id != cluster.local_node_id)
        .map(|r| r.addr.clone())
        .collect();
    let use_lz4 = cluster.cfg.lz4_enabled && !remote_addrs.is_empty() && frames_end >= 64 * 1024;
    let pool_ref = Arc::clone(&cluster.pool);
    let wire_for_remote = Arc::clone(&shared_wire);
    let direct_spawn = !use_lz4 && remote_addrs.len() > 1 && frames_end >= 64 * 1024;
    let (local_res, remote_res) = if !sync && !seal_after && !remote_addrs.is_empty() && (64 * 1024..512 * 1024).contains(&frames_end) {
        // Zero-spawn lockstep: optional inline LZ4 (<512 KiB, ~40us) -> flush Follower sockets -> overlap Leader pwrite64 -> 28B ACKs!
        let tx_wire = if use_lz4 { maybe_compress_batch_wire(&wire_for_remote).map(Arc::new).unwrap_or(wire_for_remote) } else { wire_for_remote };
        let sent = join_all(remote_addrs.iter().map(|addr| send_prebuilt_lane(&pool_ref, addr, shared_req_id, &tx_wire))).await;
        let lr = Ok(local_commit_prepared_batch_opts(
            &cluster.local_store, extent_id, epoch, base_off, end_off,
            &shared_wire[BATCH_WIRE_PREFIX_LEN..frames_end], token, false, false,
        ));
        let recved = join_all(sent.into_iter().map(|sr| async {
            decode_unit_resp(recv_prebuilt_lane(&pool_ref, sr?, &tx_wire).await?, epoch, extent_id)
        })).await;
        (lr, recved)
    } else if direct_spawn {
        let handles: Vec<_> = remote_addrs.into_iter().map(|addr| {
            let (pool, wire_c) = (Arc::clone(&pool_ref), Arc::clone(&wire_for_remote));
            tokio::spawn(async move {
                decode_unit_resp(extent_rpc_prebuilt(&pool, &addr, shared_req_id, &wire_c).await?, epoch, extent_id)
            })
        }).collect();
        let (st_c, raw_local) = (Arc::clone(&cluster.local_store), Arc::clone(&shared_wire));
        let local_fut = tokio::task::spawn_blocking(move || local_commit_prepared_batch_opts(&st_c, extent_id, epoch, base_off, end_off, &raw_local[BATCH_WIRE_PREFIX_LEN..frames_end], token, sync, seal_after));
        let remote_join = async move {
            let mut out = Vec::with_capacity(handles.len());
            for h in handles { out.push(h.await.map_err(|e| ExtentError::Io(e.to_string())).and_then(|r| r)); }
            out
        };
        tokio::join!(local_fut, remote_join)
    } else {
        let remote_all = async move {
            let tx_wire = if use_lz4 {
                let w_c = Arc::clone(&wire_for_remote);
                match tokio::task::spawn_blocking(move || maybe_compress_batch_wire(&w_c)).await {
                    Ok(Some(comp)) => Arc::new(comp),
                    _ => wire_for_remote,
                }
            } else {
                wire_for_remote
            };
            let futs: Vec<_> = remote_addrs
                .into_iter()
                .map(|addr| {
                    let pool = Arc::clone(&pool_ref);
                    let wire_c = Arc::clone(&tx_wire);
                    async move {
                    decode_unit_resp(extent_rpc_prebuilt(&pool, &addr, shared_req_id, &wire_c).await?, epoch, extent_id)
                    }
                })
                .collect();
            join_all(futs).await
        };
        if sync || seal_after || frames_end >= 512 * 1024 {
            let st_c = Arc::clone(&cluster.local_store);
            let raw_local = Arc::clone(&shared_wire);
            let local_fut = tokio::task::spawn_blocking(move || {
                local_commit_prepared_batch_opts(
                    &st_c, extent_id, epoch, base_off, end_off,
                    &raw_local[BATCH_WIRE_PREFIX_LEN..frames_end], token, sync, seal_after,
                )
            });
            tokio::join!(local_fut, remote_all)
        } else {
        let lr = Ok(local_commit_prepared_batch_opts(
            &cluster.local_store, extent_id, epoch, base_off, end_off,
            &shared_wire[BATCH_WIRE_PREFIX_LEN..frames_end], token, false, false,
        ));
            (lr, remote_all.await)
        }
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
    cluster: &ReplicatedExtentCluster, extent_id: ExtentId, epoch: u64,
    prep: PreparedBatchWrite, replicas: &[ReplicaTarget], required_acks: usize, sync: bool,
) -> ExtentResult<Vec<ChunkSlice>> {
    commit_prepared_batch_replicas_ret(cluster, extent_id, epoch, prep, replicas, required_acks, sync, false).await.0
}

/// Parallel 3-replica multi-frame batch append (`24-1`): reserves contiguous offsets on Leader,
/// then executes local `write_all_at + fdatasync` AND remote `OP_APPEND_BATCH_AT` fan-out
/// simultaneously via `tokio::join!` (1 `fdatasync` RTT across all 3 nodes for the entire wave, `RPO=0`).
pub async fn replicated_append_batch(
    cluster: &ReplicatedExtentCluster, extent_id: ExtentId, epoch: u64,
    payloads: &[Vec<u8>], replicas: &[ReplicaTarget], required_acks: usize,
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
    cluster: &ReplicatedExtentCluster, extent_id: ExtentId, epoch: u64, raw_wire: Vec<u8>,
    payload_lens: &[u32], crcs: &[u32], replicas: &[ReplicaTarget], required_acks: usize,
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

fn decode_unit_resp(resp: ExtentResponse, epoch: u64, extent_id: ExtentId) -> ExtentResult<()> {
    match resp {
        ExtentResponse::Unit => Ok(()),
        ExtentResponse::Err { code, epoch_hint, msg } => Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id)),
        _ => Err(ExtentError::Protocol("unexpected append_batch_at response".into())),
    }
}

/// Zero-copy 3-replica prebuilt batch append with explicit `sync` flag & recyclable wire buffer (`27-1`).
#[allow(clippy::too_many_arguments)]
pub async fn replicated_append_prebuilt_batch_ret(
    cluster: &ReplicatedExtentCluster, extent_id: ExtentId, epoch: u64, mut raw_wire: Vec<u8>,
    payload_lens: &[u32], crcs: &[u32], replicas: &[ReplicaTarget], required_acks: usize, sync: bool, seal_after: bool,
) -> (ExtentResult<Vec<ChunkSlice>>, Vec<u8>) {
    if required_acks == 0 || required_acks > replicas.len() {
        return (Err(ExtentError::InvalidArg("invalid required_acks".into())), raw_wire);
    }
    if !replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        return (Err(ExtentError::InvalidArg("leader must belong to replica set".into())), raw_wire);
    }
    // Brand-new single-wave seal fast path: defer leader O_CREAT until AFTER remote TCP flush
    // so Leader & Followers execute open+pwrite+fdatasync+dir_sync in lockstep (1 ZIL commit!).
    if seal_after && sync && !payload_lens.is_empty() && payload_lens.len() == crcs.len()
        && raw_wire.len() > BATCH_WIRE_PREFIX_LEN && raw_wire.len() < 256 * 1024
        && !local_has_extent(&cluster.local_store, extent_id)
    {
        let frames_end = raw_wire.len();
        let req_id = cluster.pool.req_seq.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = frame_append_batch_in_place(
            &mut raw_wire, req_id, extent_id, epoch, FILE_HEADER_LEN, payload_lens.len() as u32, true, true,
        ) {
            return (Err(e), raw_wire);
        }
        let shared = Arc::new(raw_wire);
        let remotes: Vec<String> = replicas.iter().filter(|r| r.node_id != cluster.local_node_id).map(|r| r.addr.clone()).collect();
        let send_hs: Vec<_> = remotes.into_iter().map(|a| {
            let (pool, wire_c) = (Arc::clone(&cluster.pool), Arc::clone(&shared));
            tokio::spawn(async move { send_prebuilt_lane(&pool, &a, req_id, &wire_c).await })
        }).collect();
        let mut inflights = Vec::with_capacity(send_hs.len());
        for h in send_hs {
            inflights.push(h.await.map_err(|e| ExtentError::Io(e.to_string())).and_then(|r| r));
        }
        let st_c = Arc::clone(&cluster.local_store);
        let raw_l = Arc::clone(&shared);
        let n_chunks = payload_lens.len() as u32;
        let local_fut = tokio::task::spawn_blocking(move || {
            local_create_and_seal_batch(&st_c, extent_id, epoch, n_chunks, &raw_l[BATCH_WIRE_PREFIX_LEN..frames_end], true)
        });
        let recv_futs: Vec<_> = inflights.into_iter().map(|ir| {
            let (pool, wire_c) = (Arc::clone(&cluster.pool), Arc::clone(&shared));
            async move { decode_unit_resp(recv_prebuilt_lane(&pool, ir?, &wire_c).await?, epoch, extent_id) }
        }).collect();
        let (lres, rres) = tokio::join!(local_fut, join_all(recv_futs));
        let rec = Arc::try_unwrap(shared).unwrap_or_default();
        let (mut acked, mut last_err) = (0usize, String::new());
        match lres {
            Ok(Ok(())) => acked += 1,
            Ok(Err(e @ ExtentError::StaleEpoch { .. })) => return (Err(e), rec),
            Ok(Err(e)) => last_err = e.to_string(),
            Err(e) => last_err = e.to_string(),
        }
        for oc in rres {
            match oc {
                Ok(()) => acked += 1,
                Err(e @ ExtentError::StaleEpoch { .. }) => return (Err(e), rec),
                Err(e) => last_err = e.to_string(),
            }
        }
        if acked < required_acks {
            return (Err(ExtentError::QuorumFailed { acked, needed: required_acks, detail: last_err }), rec);
        }
        let mut slices = Vec::with_capacity(payload_lens.len());
        let mut off = FILE_HEADER_LEN;
        for (&plen, &crc) in payload_lens.iter().zip(crcs.iter()) {
            slices.push(ChunkSlice { extent_id, offset: off + CHUNK_HEADER_LEN as u64, len: plen, crc32c: crc });
            off += (CHUNK_HEADER_LEN + plen as usize + CHUNK_TRAILER_LEN) as u64;
        }
        return (Ok(slices), rec);
    }
    let prep = match local_prepare_prebuilt_batch_ret(&cluster.local_store, extent_id, epoch, raw_wire, payload_lens, crcs) {
        Ok(p) => p,
        Err((e, buf)) => return (Err(e), buf),
    };
    commit_prepared_batch_replicas_ret(cluster, extent_id, epoch, prep, replicas, required_acks, sync, seal_after).await
}

#[path = "repl_client_stream.rs"]
mod repl_client_stream;
pub use self::repl_client_stream::*;
