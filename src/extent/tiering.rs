//! Cold sealed-segment EC tiering & parallel degraded Range Read (`22-5`, `24-3`).
//!
//! Converts cold `ExtentState::Sealed` 3-replica extents (`3.0x`) to pure-Rust
//! `RS(4,2)` / `RS(6,3)` (`1.50x`) or `RS(6,2)` (`1.33x`) with strict crash-safe ordering:
//! 1. Stream source extent -> encode all stripes -> fan out ALL `k+m` shard batch appends
//!    and `seal` barriers in parallel via `join_all` (`RPO=0`);
//! 2. Verify every EC shard CRC32C;
//! 3. Atomically switch `ExtentMeta.ec_stripe` in ORkv Meta Plane;
//! 4. Only after step 3 commits, `unlink` old 3-replica copies.

use std::sync::Arc;

use futures::future::join_all;
use futures::stream::{self, StreamExt};

use super::erasure::{rs_encode_stripe, EcScheme, EcEncodedStripe};
use super::local_store::{
    local_append_batch_at_opts, local_create_and_seal_batch, local_read_range,
};
use super::log_codec::stat_extent_any_replica;
use super::meta_coalesce::cas_attach_ec_stripe;
use super::meta_plane::{
    alloc_extent_id, enqueue_gc, get_extent_meta, list_extent_metas, now_ms, ExtentMetaPlane,
};
use super::meta_schema::{EcStripeRef, ExtentMeta, GcQueueEntry};
use super::placement::{list_storage_nodes, select_replicas, PlacementRegistry};
use super::repl_client::{replicated_read_stream, replicated_unlink, ReplicatedExtentCluster};
use super::repl_pool::{alloc_req_id, extent_rpc_prebuilt};
use super::repl_proto::{
    frame_append_batch_in_place, response_err_to_extent_error, ExtentResponse,
    BATCH_WIRE_PREFIX_LEN,
};
use super::segment_codec::{
    pack_chunk_frames_with_prefix, CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN,
};
use super::types::{
    ExtentError, ExtentId, ExtentResult, ExtentState, ReplicaTarget, MAX_EXTENT_FRAME_BYTES,
};

/// Default stripe payload unit for cold EC transcoding (1 MiB).
pub const DEFAULT_EC_STRIPE_BYTES: u32 = 1024 * 1024;
const MAX_SHARD_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Policy controlling cold sealed-segment background EC tiering.
#[derive(Debug, Clone, Copy)]
pub struct TieringPolicy {
    pub scheme: EcScheme,
    pub min_cold_bytes: u64,
    pub stripe_bytes: u32,
}

impl Default for TieringPolicy {
    fn default() -> Self {
        Self {
            scheme: EcScheme::Rs4_2,
            min_cold_bytes: 16 * 1024 * 1024,
            stripe_bytes: DEFAULT_EC_STRIPE_BYTES,
        }
    }
}

/// Summary metrics emitted after a cold EC tiering pass.
#[derive(Debug, Default, Clone)]
pub struct TieringReport {
    pub converted_extents: usize,
    pub unlinked_old_replicas: usize,
    pub logical_bytes: u64,
    pub physical_bytes_before: u64,
    pub physical_bytes_after: u64,
}

impl TieringReport {
    pub fn storage_ratio_after(&self) -> f64 {
        if self.logical_bytes == 0 { 0.0 } else { self.physical_bytes_after as f64 / self.logical_bytes as f64 }
    }
}

/// Persist all stripe chunks belonging to ONE shard extent in batched `OP_APPEND_BATCH_AT` waves
/// Fused batch-append + `FLAG_SEAL_AFTER` in ONE RPC & ONE `fdatasync` per shard (`30-1`, `RPO=0`).
async fn append_and_seal_shard_chunks(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    chunks: &[&[u8]],
    expected_crcs: &[u32],
    target: &ReplicaTarget,
) -> ExtentResult<Vec<u64>> {
    let mut offsets = Vec::with_capacity(chunks.len());
    let mut cur_frame_off = FILE_HEADER_LEN;
    let mut idx = 0usize;
    while idx < chunks.len() {
        let start = idx;
        let mut acc = 0usize;
        while idx < chunks.len() {
            let fsz = CHUNK_HEADER_LEN + chunks[idx].len() + CHUNK_TRAILER_LEN;
            if idx > start && acc + fsz > MAX_SHARD_BATCH_BYTES {
                break;
            }
            acc += fsz;
            idx += 1;
        }
        let is_last = idx == chunks.len();
        let batch_slices = &chunks[start..idx];
        let chunk_count = batch_slices.len() as u32;
        let base_off = cur_frame_off;
        if target.node_id == cluster.local_node_id {
            let (raw_frames, crcs) = pack_chunk_frames_with_prefix(epoch, batch_slices, 0, 0)?;
            for (i, &got_crc) in crcs.iter().enumerate() {
                let want = expected_crcs[start + i];
                if got_crc != want {
                    return Err(ExtentError::ChecksumMismatch {
                        extent_id, offset: cur_frame_off, expected: want, actual: got_crc,
                    });
                }
            }
            let st_c = Arc::clone(&cluster.local_store);
            let single_shot = start == 0 && is_last;
            tokio::task::spawn_blocking(move || {
                if single_shot {
                    local_create_and_seal_batch(&st_c, extent_id, epoch, chunk_count, &raw_frames, true)
                } else {
                    local_append_batch_at_opts(&st_c, extent_id, epoch, base_off, chunk_count, &raw_frames, is_last, is_last)
                }
            })
            .await
            .map_err(|e| ExtentError::Io(e.to_string()))??;
        } else {
            let (mut wire, crcs) =
                pack_chunk_frames_with_prefix(epoch, batch_slices, BATCH_WIRE_PREFIX_LEN, 0)?;
            for (i, &got_crc) in crcs.iter().enumerate() {
                let want = expected_crcs[start + i];
                if got_crc != want {
                    return Err(ExtentError::ChecksumMismatch {
                        extent_id, offset: cur_frame_off, expected: want, actual: got_crc,
                    });
                }
            }
            let req_id = alloc_req_id(&cluster.pool);
            frame_append_batch_in_place(
                &mut wire, req_id, extent_id, epoch, base_off, chunk_count, is_last, is_last,
            )?;
            match extent_rpc_prebuilt(&cluster.pool, &target.addr, req_id, &wire).await? {
                ExtentResponse::Unit => {}
                ExtentResponse::Err { code, epoch_hint, msg } => {
                    return Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id));
                }
                _ => return Err(ExtentError::Protocol("unexpected EC shard fused append+seal response".into())),
            }
        }
        for s in batch_slices {
            offsets.push(cur_frame_off + CHUNK_HEADER_LEN as u64);
            cur_frame_off += (CHUNK_HEADER_LEN + s.len() + CHUNK_TRAILER_LEN) as u64;
        }
    }
    Ok(offsets)
}

fn encode_stripes_parallel(full_bytes: &[u8], k: u8, m: u8, step: usize) -> ExtentResult<Vec<EcEncodedStripe>> {
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos < full_bytes.len() || ranges.is_empty() {
        let end = (pos + step).min(full_bytes.len());
        ranges.push((pos, end));
        pos = end;
        if pos >= full_bytes.len() {
            break;
        }
    }
    if ranges.len() <= 1 {
        let (s, e) = ranges[0];
        return Ok(vec![rs_encode_stripe(k, m, &full_bytes[s..e])?]);
    }
    let workers = ranges.len().min(4);
    let chunk_sz = ranges.len().div_ceil(workers);
    let mut out: Vec<Option<EcEncodedStripe>> = (0..ranges.len()).map(|_| None).collect();
    let err: std::sync::Mutex<Option<ExtentError>> = std::sync::Mutex::new(None);
    std::thread::scope(|sc| {
        let mut rem_out = out.as_mut_slice();
        let mut base = 0usize;
        while base < ranges.len() {
            let take = chunk_sz.min(ranges.len() - base);
            let (slot_chunk, rest) = rem_out.split_at_mut(take);
            rem_out = rest;
            let r_slice = &ranges[base..base + take];
            let err_ref = &err;
            sc.spawn(move || {
                for (dst, &(s, e)) in slot_chunk.iter_mut().zip(r_slice.iter()) {
                    match rs_encode_stripe(k, m, &full_bytes[s..e]) {
                        Ok(es) => *dst = Some(es),
                        Err(er) => {
                            let mut g = err_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            if g.is_none() { *g = Some(er); }
                            return;
                        }
                    }
                }
            });
            base += take;
        }
    });
    if let Some(er) = err.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return Err(er);
    }
    out.into_iter()
        .map(|o| o.ok_or_else(|| ExtentError::Io("parallel RS encode missing stripe".into())))
        .collect()
}

fn select_ec_targets(registry: &PlacementRegistry, total_shards: usize, seed: u64) -> ExtentResult<Vec<ReplicaTarget>> {
    let nodes = list_storage_nodes(registry);
    let healthy_cnt = nodes.iter().filter(|n| n.healthy).count();
    if healthy_cnt == 0 {
        return Err(ExtentError::QuorumFailed {
            acked: 0, needed: total_shards, detail: "no healthy nodes for EC placement".into(),
        });
    }
    let pick_n = healthy_cnt.min(total_shards);
    let base = select_replicas(&nodes, pick_n, seed)?;
    Ok((0..total_shards).map(|i| base[i % base.len()].clone()).collect())
}


/// Best-effort parallel unlink + GC queue fallback for partially written EC shards on abort (`26-1`).
async fn cleanup_failed_ec_shards(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    epoch: u64,
    shard_extents: &[(ExtentId, ReplicaTarget)],
) {
    let futs: Vec<_> = shard_extents
        .iter()
        .map(|(sh_eid, target)| async move {
            let res = replicated_unlink(cluster, *sh_eid, epoch, std::slice::from_ref(target)).await;
            (*sh_eid, target.clone(), res)
        })
        .collect();
    for (sh_eid, target, res) in join_all(futs).await {
        if !matches!(res, Ok(n) if n > 0) {
            let _ = enqueue_gc(
                meta,
                &GcQueueEntry {
                    extent_id: sh_eid,
                    epoch,
                    replicas: vec![target],
                    enqueued_ms: now_ms(),
                    reason: "ec_transcode_abort_orphan".into(),
                },
            );
        }
    }
}

/// Transcode one `Sealed` 3-replica extent into an EC-striped extent with full-parallel
/// `join_all` shard persistence, `seal`, and atomic CAS meta attach (`24-3`/`29-1`, strict `RPO=0`).
pub async fn transcode_sealed_extent_to_ec(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    registry: &PlacementRegistry,
    extent_id: ExtentId,
    policy: TieringPolicy,
    abort_before_meta_switch: bool,
) -> ExtentResult<(ExtentMeta, usize)> {
    transcode_sealed_extent_to_ec_inner(cluster, meta, registry, extent_id, policy, abort_before_meta_switch, None).await
}

pub(crate) async fn transcode_sealed_extent_to_ec_inner(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    registry: &PlacementRegistry,
    extent_id: ExtentId,
    policy: TieringPolicy,
    abort_before_meta_switch: bool,
    before_cas_hook: Option<Box<dyn FnOnce() + Send>>,
) -> ExtentResult<(ExtentMeta, usize)> {
    let mut em = get_extent_meta(meta, extent_id)?.ok_or(ExtentError::NotFound(extent_id))?;
    if em.state != ExtentState::Sealed {
        return Err(ExtentError::InvalidArg("only Sealed extents may be EC-tiered".into()));
    }
    if em.ec_stripe.is_some() {
        return Ok((em, 0));
    }

    let stat = stat_extent_any_replica(cluster, extent_id, &em.replicas).await?;
    let phys_len = stat.len;
    em.size = phys_len;
    let has_local = em.replicas.iter().any(|r| r.node_id == cluster.local_node_id);
    let full_bytes = if has_local && (phys_len as usize) <= MAX_EXTENT_FRAME_BYTES {
        match local_read_range(&cluster.local_store, extent_id, 0, phys_len as usize, None) {
            Ok(b) => b,
            Err(_) => {
                let mut fb = Vec::with_capacity(phys_len as usize);
                replicated_read_stream(cluster, extent_id, 0, phys_len, &em.replicas, |chunk| {
                    fb.extend_from_slice(chunk);
                    Ok(())
                })
                .await?;
                fb
            }
        }
    } else {
        let mut fb = Vec::with_capacity(phys_len as usize);
        replicated_read_stream(cluster, extent_id, 0, phys_len, &em.replicas, |chunk| {
            fb.extend_from_slice(chunk);
            Ok(())
        })
        .await?;
        fb
    };

    let (k, m) = policy.scheme.params();
    let total_shards = usize::from(k) + usize::from(m);
    let targets = select_ec_targets(registry, total_shards, extent_id)?;
    let shard_extents: Vec<(ExtentId, ReplicaTarget)> = targets
        .into_iter()
        .map(|t| (alloc_extent_id(meta), t))
        .collect();

    let stripe_bytes = policy.stripe_bytes.max(4096);
    let encoded_stripes = encode_stripes_parallel(&full_bytes, k, m, stripe_bytes as usize)?;
    let n_stripes = encoded_stripes.len();

    // 1. Single-wave fused fan-out: write + `FLAG_SEAL_AFTER` + `1x fdatasync` across ALL k+m shards concurrently!
    let write_futs: Vec<_> = (0..total_shards)
        .map(|sh_idx| {
            let (sh_eid, target) = &shard_extents[sh_idx];
            let chunks: Vec<&[u8]> = encoded_stripes.iter().map(|es| es.shards[sh_idx].as_slice()).collect();
            let crcs: Vec<u32> = encoded_stripes.iter().map(|es| es.shard_crcs[sh_idx]).collect();
            let epoch = em.epoch;
            async move {
                append_and_seal_shard_chunks(cluster, *sh_eid, epoch, &chunks, &crcs, target).await
            }
        })
        .collect();
    let per_shard_offsets: Vec<Vec<u64>> = match join_all(write_futs).await.into_iter().collect::<ExtentResult<Vec<_>>>() {
        Ok(v) => v,
        Err(e) => {
            cleanup_failed_ec_shards(cluster, meta, em.epoch, &shard_extents).await;
            return Err(e);
        }
    };

    if abort_before_meta_switch {
        cleanup_failed_ec_shards(cluster, meta, em.epoch, &shard_extents).await;
        return Err(ExtentError::Io("injected crash before atomic EC meta switch".into()));
    }

    let stripe_orig_lens: Vec<u32> = encoded_stripes.iter().map(|es| es.orig_len as u32).collect();
    let shard_crcs: Vec<Vec<u32>> = encoded_stripes.into_iter().map(|es| es.shard_crcs).collect();
    let mut shard_offsets = vec![vec![0u64; total_shards]; n_stripes];
    for (sh_idx, offs) in per_shard_offsets.into_iter().enumerate() {
        for (s_idx, off) in offs.into_iter().enumerate() {
            shard_offsets[s_idx][sh_idx] = off;
        }
    }

    let shard_backup = shard_extents.clone();
    let ec_stripe = EcStripeRef {
        data_shards: k,
        parity_shards: m,
        stripe_bytes,
        shard_extents,
        orig_bytes: full_bytes.len() as u64,
        stripe_orig_lens,
        shard_offsets,
        shard_crcs,
    };
    if let Some(hook) = before_cas_hook {
        hook();
    }
    let (updated_em, old_replicas) = match cas_attach_ec_stripe(meta, extent_id, em.epoch, ec_stripe) {
        Ok(pair) => pair,
        Err(e) => {
            cleanup_failed_ec_shards(cluster, meta, em.epoch, &shard_backup).await;
            return Err(e);
        }
    };

    let unlinked = replicated_unlink(cluster, extent_id, updated_em.epoch, &old_replicas).await?;
    Ok((updated_em, unlinked))
}

/// Background scanner: convert all eligible cold `Sealed` extents (`size >= min_cold_bytes`)
/// to EC with bounded concurrency (`4` in-flight extents, strict `RPO=0`, `30-1`).
pub async fn tier_cold_sealed_extents(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    registry: &PlacementRegistry,
    policy: TieringPolicy,
) -> ExtentResult<TieringReport> {
    let eligible: Vec<(ExtentId, u64)> = list_extent_metas(meta)?
        .into_iter()
        .filter(|em| em.state == ExtentState::Sealed && em.ec_stripe.is_none() && em.size >= policy.min_cold_bytes)
        .map(|em| (em.extent_id, em.replicas.len().max(1) as u64))
        .collect();
    let mut report = TieringReport::default();
    let (k, m) = policy.scheme.params();
    let mut futs = stream::iter(eligible.into_iter().map(|(eid, old_copies)| async move {
        let res = transcode_sealed_extent_to_ec(cluster, meta, registry, eid, policy, false).await;
        res.map(|(updated, unlinked)| (old_copies, updated, unlinked))
    }))
    .buffer_unordered(4);
    while let Some(item) = futs.next().await {
        let (old_copies, updated, unlinked) = item?;
        let logical = updated.size;
        let ec_phys = updated.ec_stripe.as_ref().map_or(logical * old_copies, |ec| {
            ec.stripe_orig_lens
                .iter()
                .map(|&l| (u64::from(l).div_ceil(u64::from(k)).max(1)) * (u64::from(k) + u64::from(m)))
                .sum()
        });
        report.converted_extents += 1;
        report.unlinked_old_replicas += unlinked;
        report.logical_bytes += logical;
        report.physical_bytes_before += logical * old_copies;
        report.physical_bytes_after += ec_phys;
    }
    Ok(report)
}

#[path = "tiering_read.rs"]
mod tiering_read;
pub use self::tiering_read::ec_read_range;
