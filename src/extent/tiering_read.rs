//! Parallel EC-striped & degraded RS reconstruction Range Read split from `extent::tiering` (`29-3`).

use std::sync::Arc;

use dashmap::DashSet;
use futures::stream::{FuturesUnordered, StreamExt};

use super::super::erasure::rs_reconstruct_stripe_into_slice;
use super::super::meta_schema::{EcStripeRef, ExtentMeta};
use super::super::par_pool::{run_par_mut_lanes, MAX_EC_PAR_LANES};
use super::super::repl_client::{replicated_read_range, ReplicatedExtentCluster};
use super::super::repl_pool::is_peer_dead;
use super::super::types::{extent_crc32c, ExtentError, ExtentResult};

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
