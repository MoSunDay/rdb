//! Cold sealed-segment EC tiering & transparent degraded Range Read (`22-5`).
//!
//! Converts cold `ExtentState::Sealed` 3-replica extents (`3.0x`) to pure-Rust
//! `RS(4,2)` / `RS(6,3)` (`1.50x`) or `RS(6,2)` (`1.33x`) with strict crash-safe
//! ordering:
//! 1. Stream source extent -> encode stripes -> persist & `fdatasync` + `seal` all EC shards;
//! 2. Verify every EC shard CRC32C;
//! 3. Atomically switch `ExtentMeta.ec_stripe` in ORkv Meta Plane;
//! 4. Only after step 3 commits, `unlink` old 3-replica copies (`RPO=0` across crashes).

use super::erasure::{rs_encode_stripe, rs_reconstruct_stripe, EcScheme};
use super::meta_plane::{
    alloc_extent_id, get_extent_meta, list_extent_metas, put_extent_meta, ExtentMetaPlane,
};
use super::meta_schema::{EcStripeRef, ExtentMeta};
use super::placement::{list_storage_nodes, select_replicas, PlacementRegistry};
use std::sync::Arc;

use super::local_store::{local_append, local_seal};
use super::log_codec::stat_extent_any_replica;
use super::repl_client::{
    extent_rpc, replicated_read_range, replicated_read_stream, replicated_unlink,
    ReplicatedExtentCluster,
};
use super::repl_proto::{response_err_to_extent_error, ExtentRequest, ExtentResponse};
use super::types::{
    extent_crc32c, ChunkSlice, ExtentError, ExtentId, ExtentResult, ExtentState, ReplicaTarget,
};

/// Default stripe payload unit for cold EC transcoding (1 MiB).
pub const DEFAULT_EC_STRIPE_BYTES: u32 = 1024 * 1024;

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
        if self.logical_bytes == 0 {
            0.0
        } else {
            self.physical_bytes_after as f64 / self.logical_bytes as f64
        }
    }
}

async fn append_single_target(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    epoch: u64,
    payload: &[u8],
    target: &ReplicaTarget,
) -> ExtentResult<ChunkSlice> {
    if target.node_id == cluster.local_node_id {
        let st_c = Arc::clone(&cluster.local_store);
        let pl = payload.to_vec();
        return tokio::task::spawn_blocking(move || local_append(&st_c, extent_id, epoch, &pl))
            .await
            .map_err(|e| ExtentError::Io(e.to_string()))?;
    }
    let req = ExtentRequest::Append { extent_id, epoch, payload: payload.to_vec() };
    match extent_rpc(&cluster.pool, &target.addr, &req).await? {
        ExtentResponse::Slice(s) => Ok(s),
        ExtentResponse::Err { code, epoch_hint, msg } => {
            Err(response_err_to_extent_error(code, epoch_hint, msg, epoch, extent_id))
        }
        _ => Err(ExtentError::Protocol("unexpected EC shard append response".into())),
    }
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
            acked: 0,
            needed: total_shards,
            detail: "no healthy nodes for EC placement".into(),
        });
    }
    let pick_n = healthy_cnt.min(total_shards);
    let base = select_replicas(&nodes, pick_n, seed)?;
    let mut out = Vec::with_capacity(total_shards);
    for i in 0..total_shards {
        out.push(base[i % base.len()].clone());
    }
    Ok(out)
}

/// Transcode one `Sealed` 3-replica extent into an EC-striped extent (`RPO=0` crash-safe).
/// If `abort_before_meta_switch` is `true` (chaos testing), returns after writing EC shards
/// without switching Meta or deleting the original 3-replica copies.
pub async fn transcode_sealed_extent_to_ec(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    registry: &PlacementRegistry,
    extent_id: ExtentId,
    policy: TieringPolicy,
    abort_before_meta_switch: bool,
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
    let mut stripe_orig_lens = Vec::new();
    let mut shard_offsets = Vec::new();
    let mut shard_crcs = Vec::new();

    let mut pos = 0usize;
    while pos < full_bytes.len() || stripe_orig_lens.is_empty() {
        let end = (pos + step).min(full_bytes.len());
        let encoded = rs_encode_stripe(k, m, &full_bytes[pos..end])?;
        let mut offsets_row = Vec::with_capacity(total_shards);
        for (idx, (sh_eid, target)) in shard_extents.iter().enumerate() {
            let slice = append_single_target(cluster, *sh_eid, em.epoch, &encoded.shards[idx], target).await?;
            if slice.crc32c != encoded.shard_crcs[idx] {
                return Err(ExtentError::ChecksumMismatch {
                    extent_id: *sh_eid,
                    offset: slice.offset,
                    expected: encoded.shard_crcs[idx],
                    actual: slice.crc32c,
                });
            }
            offsets_row.push(slice.offset);
        }
        stripe_orig_lens.push(encoded.orig_len as u32);
        shard_offsets.push(offsets_row);
        shard_crcs.push(encoded.shard_crcs);
        pos = end;
        if pos >= full_bytes.len() {
            break;
        }
    }

    for (sh_eid, target) in &shard_extents {
        seal_single_target(cluster, *sh_eid, em.epoch, target).await?;
    }

    if abort_before_meta_switch {
        return Err(ExtentError::Io("injected crash before atomic EC meta switch".into()));
    }

    let old_replicas = em.replicas.clone();
    em.ec_stripe = Some(EcStripeRef {
        data_shards: k,
        parity_shards: m,
        stripe_bytes,
        shard_extents,
        orig_bytes: full_bytes.len() as u64,
        stripe_orig_lens,
        shard_offsets,
        shard_crcs,
    });
    put_extent_meta(meta, &em)?;

    let unlinked = replicated_unlink(cluster, extent_id, em.epoch, &old_replicas).await?;
    Ok((em, unlinked))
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

/// Transparent EC Range Read: fast-path reads only needed data shards; on any missing/corrupted
/// shard (up to `parity_shards` failures), fetches surviving shards and reconstructs online!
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
            extent_id: em.extent_id,
            offset,
            len: len as u64,
            avail: ec.orig_bytes,
        });
    }
    if len == 0 {
        return Ok(Vec::new());
    }

    let stripe_step = u64::from(ec.stripe_bytes.max(1));
    let first_stripe = (offset / stripe_step) as usize;
    let last_stripe = ((offset + len as u64 - 1) / stripe_step) as usize;
    let k = usize::from(ec.data_shards);
    let total = k + usize::from(ec.parity_shards);

    let mut out = Vec::with_capacity(len);
    for s_idx in first_stripe..=last_stripe {
        let orig_len = *ec
            .stripe_orig_lens
            .get(s_idx)
            .ok_or_else(|| ExtentError::Protocol("missing EC stripe_orig_len".into()))?
            as usize;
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
        let mut fast_buf = Vec::with_capacity(rel_end - rel_start);
        let mut fast_ok = true;
        let mut fetched_slots: Vec<Option<Vec<u8>>> = vec![None; total];
        for d in first_d..=last_d {
            let (sh_eid, ref target) = ec.shard_extents[d];
            match replicated_read_range(
                cluster,
                sh_eid,
                offsets_row[d],
                shard_len,
                Some(crcs_row[d]),
                std::slice::from_ref(target),
            )
            .await
            {
                Ok(data) if extent_crc32c(&data) == crcs_row[d] => {
                    let s0 = rel_start.saturating_sub(d * shard_len);
                    let s1 = (rel_end - d * shard_len).min(shard_len);
                    fast_buf.extend_from_slice(&data[s0..s1]);
                    fetched_slots[d] = Some(data);
                }
                _ => {
                    fast_ok = false;
                    break;
                }
            }
        }
        if fast_ok {
            out.extend_from_slice(&fast_buf);
            continue;
        }

        let mut valid_cnt = fetched_slots.iter().filter(|s| s.is_some()).count();
        for idx in 0..total {
            if valid_cnt >= k {
                break;
            }
            if fetched_slots[idx].is_some() {
                continue;
            }
            let (sh_eid, ref target) = ec.shard_extents[idx];
            if let Ok(data) = replicated_read_range(
                cluster,
                sh_eid,
                offsets_row[idx],
                shard_len,
                Some(crcs_row[idx]),
                std::slice::from_ref(target),
            )
            .await
            {
                if data.len() == shard_len && extent_crc32c(&data) == crcs_row[idx] {
                    fetched_slots[idx] = Some(data);
                    valid_cnt += 1;
                }
            }
        }
        let stripe_bytes_decoded =
            rs_reconstruct_stripe(ec.data_shards, ec.parity_shards, orig_len, &mut fetched_slots, Some(crcs_row))?;
        out.extend_from_slice(&stripe_bytes_decoded[rel_start..rel_end]);
    }
    Ok(out)
}
