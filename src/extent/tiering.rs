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

use dashmap::DashSet;
use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};

use super::par_pool::{run_par_mut_lanes, MAX_EC_PAR_LANES};
use super::repl_pool::is_peer_dead;
use super::erasure::{rs_encode_stripe, rs_reconstruct_stripe_into_slice, EcScheme};
use super::local_store::{local_append_batch_at, local_seal};
use super::log_codec::stat_extent_any_replica;
use super::meta_coalesce::cas_attach_ec_stripe;
use super::meta_plane::{
    alloc_extent_id, enqueue_gc, get_extent_meta, list_extent_metas, now_ms, ExtentMetaPlane,
};
use super::meta_schema::{EcStripeRef, ExtentMeta, GcQueueEntry};
use super::placement::{list_storage_nodes, select_replicas, PlacementRegistry};
use super::repl_client::{
    extent_rpc, replicated_read_range, replicated_read_stream, replicated_unlink,
    ReplicatedExtentCluster,
};
use super::repl_proto::{response_err_to_extent_error, ExtentRequest, ExtentResponse};
use super::segment_codec::{
    pack_chunk_frames_with_prefix, CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN,
};
use super::types::{
    extent_crc32c, ExtentError, ExtentId, ExtentResult, ExtentState, ReplicaTarget,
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
/// (1 `fdatasync` per <=16 MiB wave) and verify exact CRC32C match (`24-3`).
async fn append_shard_chunks_batched(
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
        let batch_slices = &chunks[start..idx];
        let (raw_frames, crcs) = pack_chunk_frames_with_prefix(epoch, batch_slices, 0, 0)?;
        for (i, &got_crc) in crcs.iter().enumerate() {
            let want = expected_crcs[start + i];
            if got_crc != want {
                return Err(ExtentError::ChecksumMismatch {
                    extent_id, offset: cur_frame_off, expected: want, actual: got_crc,
                });
            }
        }
        let chunk_count = batch_slices.len() as u32;
        let base_off = cur_frame_off;
        if target.node_id == cluster.local_node_id {
            let st_c = Arc::clone(&cluster.local_store);
            tokio::task::spawn_blocking(move || {
                local_append_batch_at(&st_c, extent_id, epoch, base_off, chunk_count, &raw_frames)
            })
            .await
            .map_err(|e| ExtentError::Io(e.to_string()))??;
        } else {
            let req = ExtentRequest::AppendBatchAt {
                extent_id, epoch, base_frame_off: base_off, chunk_count, raw_frames,
            };
            match extent_rpc(&cluster.pool, &target.addr, &req).await? {
                ExtentResponse::Unit => {}
                ExtentResponse::Err { code, epoch_hint, msg } => {
                    return Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id));
                }
                _ => return Err(ExtentError::Protocol("unexpected EC shard batch append response".into())),
            }
        }
        for s in batch_slices {
            offsets.push(cur_frame_off + CHUNK_HEADER_LEN as u64);
            cur_frame_off += (CHUNK_HEADER_LEN + s.len() + CHUNK_TRAILER_LEN) as u64;
        }
    }
    Ok(offsets)
}

async fn seal_single_target(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    target: &ReplicaTarget,
) -> ExtentResult<()> {
    if target.node_id == cluster.local_node_id {
        let st_c = Arc::clone(&cluster.local_store);
        let _ = tokio::task::spawn_blocking(move || local_seal(&st_c, extent_id, epoch))
            .await
            .map_err(|e| ExtentError::Io(e.to_string()))??;
        return Ok(());
    }
    let req = ExtentRequest::Seal { extent_id, epoch };
    match extent_rpc(&cluster.pool, &target.addr, &req).await? {
        ExtentResponse::Stat(_) => Ok(()),
        ExtentResponse::Err { code, epoch_hint, msg } => {
            Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id))
        }
        _ => Err(ExtentError::Protocol("unexpected EC shard seal response".into())),
    }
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
    let mut full_bytes = Vec::with_capacity(phys_len as usize);
    replicated_read_stream(cluster, extent_id, 0, phys_len, &em.replicas, |chunk| {
        full_bytes.extend_from_slice(chunk);
        Ok(())
    })
    .await?;

    let (k, m) = policy.scheme.params();
    let total_shards = usize::from(k) + usize::from(m);
    let targets = select_ec_targets(registry, total_shards, extent_id)?;
    let shard_extents: Vec<(ExtentId, ReplicaTarget)> = targets
        .into_iter()
        .map(|t| (alloc_extent_id(meta), t))
        .collect();

    let stripe_bytes = policy.stripe_bytes.max(4096);
    let step = stripe_bytes as usize;
    let mut encoded_stripes = Vec::new();
    let mut pos = 0usize;
    while pos < full_bytes.len() || encoded_stripes.is_empty() {
        let end = (pos + step).min(full_bytes.len());
        encoded_stripes.push(rs_encode_stripe(k, m, &full_bytes[pos..end])?);
        pos = end;
        if pos >= full_bytes.len() {
            break;
        }
    }
    let n_stripes = encoded_stripes.len();

    // 1. Full-parallel fan-out: write ALL k+m shards concurrently via batched OP_APPEND_BATCH_AT.
    let write_futs: Vec<_> = (0..total_shards)
        .map(|sh_idx| {
            let (sh_eid, target) = &shard_extents[sh_idx];
            let chunks: Vec<&[u8]> = encoded_stripes.iter().map(|es| es.shards[sh_idx].as_slice()).collect();
            let crcs: Vec<u32> = encoded_stripes.iter().map(|es| es.shard_crcs[sh_idx]).collect();
            let epoch = em.epoch;
            async move {
                append_shard_chunks_batched(cluster, *sh_eid, epoch, &chunks, &crcs, target).await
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

    // 2. Full-parallel fan-out: seal ALL k+m shard extents concurrently (`fdatasync` barrier).
    let seal_futs: Vec<_> = shard_extents
        .iter()
        .map(|(sh_eid, target)| seal_single_target(cluster, *sh_eid, em.epoch, target))
        .collect();
    for r in join_all(seal_futs).await {
        if let Err(e) = r {
            cleanup_failed_ec_shards(cluster, meta, em.epoch, &shard_extents).await;
            return Err(e);
        }
    }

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

/// Background scanner: convert all eligible cold `Sealed` extents (`size >= min_cold_bytes`) to EC.
pub async fn tier_cold_sealed_extents(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    registry: &PlacementRegistry,
    policy: TieringPolicy,
) -> ExtentResult<TieringReport> {
    let all = list_extent_metas(meta)?;
    let mut report = TieringReport::default();
    let (k, m) = policy.scheme.params();
    for em in all {
        if em.state != ExtentState::Sealed || em.ec_stripe.is_some() || em.size < policy.min_cold_bytes {
            continue;
        }
        let old_copies = em.replicas.len().max(1) as u64;
        let (updated, unlinked) =
            transcode_sealed_extent_to_ec(cluster, meta, registry, em.extent_id, policy, false).await?;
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

enum FetchedStripe {
    Fast(Vec<u8>),
    Degraded {
        orig_len: usize,
        rel_start: usize,
        rel_end: usize,
        slots: Vec<Option<Vec<u8>>>,
        crcs_row: Vec<u32>,
    },
}

async fn fetch_one_ec_stripe(
    cluster: &ReplicatedExtentCluster,
    ec: &EcStripeRef,
    s_idx: usize,
    offset: u64,
    len: usize,
    dead_nodes: &DashSet<u64>,
) -> ExtentResult<FetchedStripe> {
    let k = usize::from(ec.data_shards);
    let total = k + usize::from(ec.parity_shards);
    let stripe_step = u64::from(ec.stripe_bytes.max(1));
    let orig_len = *ec
        .stripe_orig_lens
        .get(s_idx)
        .ok_or_else(|| ExtentError::Protocol("missing EC stripe_orig_len".into()))? as usize;
    let offsets_row = ec
        .shard_offsets
        .get(s_idx)
        .ok_or_else(|| ExtentError::Protocol("missing EC shard_offsets".into()))?;
    let crcs_row = ec
        .shard_crcs
        .get(s_idx)
        .ok_or_else(|| ExtentError::Protocol("missing EC shard_crcs".into()))?;
    let shard_len = orig_len.div_ceil(k).max(1);

    let stripe_base = s_idx as u64 * stripe_step;
    let rel_start = offset.saturating_sub(stripe_base) as usize;
    let rel_end = ((offset + len as u64).min(stripe_base + orig_len as u64) - stripe_base) as usize;
    let first_d = rel_start / shard_len;
    let last_d = (rel_end - 1) / shard_len;

    let mut fetched_slots: Vec<Option<Vec<u8>>> = vec![None; total];
    let mut launched = vec![false; total];
    let mut inflight = FuturesUnordered::new();
    for (_, tgt) in ec.shard_extents.iter().take(total) {
        if is_peer_dead(&cluster.pool, &tgt.addr) {
            dead_nodes.insert(tgt.node_id);
        }
    }
    let mut degraded = (first_d..=last_d).any(|d| dead_nodes.contains(&ec.shard_extents[d].1.node_id));

    let push_shard = |inflight: &mut FuturesUnordered<_>, launched: &mut [bool], idx: usize| {
        if launched[idx] { return; }
        launched[idx] = true;
        let (sh_eid, ref target) = ec.shard_extents[idx];
        let off = offsets_row[idx];
        let want_crc = crcs_row[idx];
        inflight.push(async move {
            let res = replicated_read_range(
                cluster, sh_eid, off, shard_len, None, std::slice::from_ref(target),
            ).await;
            (idx, target.node_id, want_crc, res)
        });
    };

    if degraded {
        let mut live_launched = 0usize;
        for (idx, (_, tgt)) in ec.shard_extents.iter().enumerate().take(total) {
            if !dead_nodes.contains(&tgt.node_id) {
                push_shard(&mut inflight, &mut launched, idx);
                live_launched += 1;
            }
        }
        if live_launched < k {
            for idx in 0..total {
                push_shard(&mut inflight, &mut launched, idx);
            }
        }
    } else {
        for d in first_d..=last_d {
            push_shard(&mut inflight, &mut launched, d);
        }
    }

    let need_fast = last_d - first_d + 1;
    let mut valid_data_in_range = 0usize;
    let mut valid_total = 0usize;
    while let Some((idx, nid, want_crc, res)) = inflight.next().await {
        match res {
            Ok(data) if data.len() == shard_len && extent_crc32c(&data) == want_crc => {
                fetched_slots[idx] = Some(data);
                valid_total += 1;
                if idx >= first_d && idx <= last_d {
                    valid_data_in_range += 1;
                    if !degraded && valid_data_in_range == need_fast {
                        let mut fast_buf = Vec::with_capacity(rel_end - rel_start);
                        for (d, slot) in fetched_slots.iter().enumerate().take(last_d + 1).skip(first_d) {
                            if let Some(dbytes) = slot {
                                let s0 = rel_start.saturating_sub(d * shard_len);
                                let s1 = (rel_end - d * shard_len).min(shard_len);
                                fast_buf.extend_from_slice(&dbytes[s0..s1]);
                            }
                        }
                        return Ok(FetchedStripe::Fast(fast_buf));
                    }
                }
                if degraded && valid_total >= k {
                    break;
                }
            }
            other => {
                if matches!(other, Err(ExtentError::Io(_))) {
                    dead_nodes.insert(nid);
                }
                if !degraded {
                    degraded = true;
                    for (cand, (_, tgt)) in ec.shard_extents.iter().enumerate().take(total) {
                        if !dead_nodes.contains(&tgt.node_id) {
                            push_shard(&mut inflight, &mut launched, cand);
                        }
                    }
                    for cand in 0..total {
                        push_shard(&mut inflight, &mut launched, cand);
                    }
                }
            }
        }
    }

    Ok(FetchedStripe::Degraded {
        orig_len,
        rel_start,
        rel_end,
        slots: fetched_slots,
        crcs_row: crcs_row.clone(),
    })
}

/// Transparent parallel EC Range Read (`24-3`): fans out all stripe & shard reads via `join_all`
/// and early-quorum `FuturesUnordered`, then executes multi-stripe RS reconstruction in parallel
/// across CPU cores directly into the output buffer (auto-healing node outages & silent bit-rot).
pub async fn ec_read_range(
    cluster: &ReplicatedExtentCluster,
    em: &ExtentMeta,
    offset: u64,
    len: usize,
) -> ExtentResult<Vec<u8>> {
    let Some(ref ec) = em.ec_stripe else {
        return replicated_read_range(cluster, em.extent_id, offset, len, None, &em.replicas).await;
    };
    if offset.saturating_add(len as u64) > ec.orig_bytes {
        return Err(ExtentError::OutOfRange {
            extent_id: em.extent_id, offset, len: len as u64, avail: ec.orig_bytes,
        });
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    let stripe_step = u64::from(ec.stripe_bytes.max(1));
    let first_stripe = (offset / stripe_step) as usize;
    let last_stripe = ((offset + len as u64 - 1) / stripe_step) as usize;
    let dead_nodes = Arc::new(DashSet::new());

    let fetched: Vec<FetchedStripe> = if last_stripe > first_stripe {
        let ec_arc = Arc::new(ec.clone());
        let handles: Vec<_> = (first_stripe..=last_stripe)
            .map(|s_idx| {
                let cl = ReplicatedExtentCluster {
                    local_node_id: cluster.local_node_id,
                    local_store: Arc::clone(&cluster.local_store),
                    pool: Arc::clone(&cluster.pool),
                    cfg: cluster.cfg.clone(),
                };
                let (ec_c, dn) = (Arc::clone(&ec_arc), Arc::clone(&dead_nodes));
                tokio::spawn(async move { fetch_one_ec_stripe(&cl, &ec_c, s_idx, offset, len, &dn).await })
            })
            .collect();
        let mut out = Vec::with_capacity(handles.len());
        for h in handles {
            out.push(h.await.map_err(|e| ExtentError::Io(e.to_string()))??);
        }
        out
    } else {
        vec![fetch_one_ec_stripe(cluster, ec, first_stripe, offset, len, &dead_nodes).await?]
    };

    let data_shards = ec.data_shards;
    let parity_shards = ec.parity_shards;
    let degraded_cnt = fetched.iter().filter(|f| matches!(f, FetchedStripe::Degraded { .. })).count();
    if degraded_cnt == 0 {
        if fetched.len() == 1 {
            return Ok(match fetched.into_iter().next() {
                Some(FetchedStripe::Fast(b)) => b,
                _ => Vec::new(),
            });
        }
        let mut out = Vec::with_capacity(len);
        for f in fetched {
            if let FetchedStripe::Fast(b) = f {
                out.extend_from_slice(&b);
            }
        }
        return Ok(out);
    }

    // Reconstruct directly into `out` (zero memset + zero-spawn persistent multi-core stripe pool, `27-3`).
    #[allow(clippy::uninit_vec)]
    let mut out = {
        let mut v = Vec::with_capacity(len);
        unsafe { v.set_len(len); }
        v
    };
    let mut pos = 0usize;
    if degraded_cnt > 1 && len >= 256 * 1024 {
        let mut jobs: Vec<(Option<FetchedStripe>, &mut [u8])> = Vec::with_capacity(fetched.len());
        let mut rem = out.as_mut_slice();
        for f in fetched {
            let slen = match &f {
                FetchedStripe::Fast(b) => b.len(),
                FetchedStripe::Degraded { rel_start, rel_end, .. } => rel_end - rel_start,
            };
            let (head, tail) = rem.split_at_mut(slen);
            jobs.push((Some(f), head));
            rem = tail;
        }
        let results = run_par_mut_lanes(&mut jobs, MAX_EC_PAR_LANES, |(item_opt, dst)| {
            match item_opt.take() {
                Some(FetchedStripe::Fast(b)) => { dst.copy_from_slice(&b); Ok(()) }
                Some(FetchedStripe::Degraded { orig_len, rel_start, rel_end, mut slots, crcs_row }) => {
                    rs_reconstruct_stripe_into_slice(
                        data_shards, parity_shards, orig_len, rel_start, rel_end,
                        &mut slots, Some(&crcs_row), true, dst,
                    )
                }
                None => Ok(()),
            }
        });
        for r in results { r?; }
    } else {
        for item in fetched {
            match item {
                FetchedStripe::Fast(b) => {
                    out[pos..pos + b.len()].copy_from_slice(&b);
                    pos += b.len();
                }
                FetchedStripe::Degraded { orig_len, rel_start, rel_end, mut slots, crcs_row } => {
                    let slen = rel_end - rel_start;
                    rs_reconstruct_stripe_into_slice(
                        data_shards, parity_shards, orig_len, rel_start, rel_end,
                        &mut slots, Some(&crcs_row), true, &mut out[pos..pos + slen],
                    )?;
                    pos += slen;
                }
            }
        }
    }
    Ok(out)
}
