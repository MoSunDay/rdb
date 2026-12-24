//! Lifecycle, failover, online Region Split, physical SST migration, and
//! 0-RTT LeaderLease / AnalyticalLearner read helpers for [`OrkvNativeCluster`] (06-2).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use orkv_cluster::{
    failover_check_and_elect, failover_mark_dead, failover_record_heartbeat, fence_advance_epoch,
    follower_drain_applied, lease_local_get, lease_renew, lease_revoke_term,
    migrate_region_physical, replicator_as_hook, replicator_renew_lease, replicator_set_epoch,
    replicator_stop, router_replace_all, split_region_by_key, ControlPlane, EngineMode, EpochFence,
    FailoverOutcome, MigrationExtras, MigrationStats, PeerInfo, PeerRole, RegionEpoch as OrkvEpoch,
    SplitResult,
};
use orkv_core::{CfId, CF_KV};
use orkv_io::new_rate_limiter;
use orkv_lsm::{lsm_get_vec, LsmEngine};

use crate::storage_port::types::{PortError, PortResult};

use super::orkv_cluster::{
    current_role, from_orkv_epoch, map_cluster_err, now_ms, to_orkv_epoch, OrkvNativeCluster,
    DEFAULT_REGION_ID,
};
use super::orkv_cluster_view::peer_specs_to_orkv;
use super::orkv_v5_wiring::start_pooled_replicator;
use super::types::{OrkvNodeRole, OrkvPeerSpec, ReadPreference, RegionEpoch};

/// Advance [`EpochFence`] on this node so any older-term Leader or stale write is rejected.
pub fn orkv_cluster_fence_epoch(
    c: &OrkvNativeCluster,
    region_id: u64,
    new_epoch: RegionEpoch,
    leader_hint: Option<String>,
) -> PortResult<()> {
    let ep = to_orkv_epoch(new_epoch);
    fence_advance_epoch(&c.fence, region_id, ep, leader_hint.clone()).map_err(map_cluster_err)?;
    let prev_leader = c
        .control_plane
        .get_region(region_id)
        .ok()
        .and_then(|m| m.leader_id);
    if let Ok(regions) = c.control_plane.list_regions() {
        for mut meta in regions {
            let co_located = meta.region_id == region_id
                || (region_id == DEFAULT_REGION_ID && meta.leader_id == prev_leader);
            if !co_located {
                continue;
            }
            if meta.region_id != region_id {
                let _ = fence_advance_epoch(&c.fence, meta.region_id, ep, leader_hint.clone());
            }
            if ep > meta.epoch {
                meta.epoch = ep;
                let _ = c.control_plane.update_region(meta);
            }
        }
    }
    Ok(())
}

/// Promote this node to Leader for `region_id` at `new_epoch`, advancing `EpochFence`,
/// starting `LeaderReplicator` toward surviving peers, and renewing `LeaderLease`.
pub fn orkv_cluster_promote_leader(
    c: &OrkvNativeCluster,
    region_id: u64,
    new_epoch: RegionEpoch,
    peer_override: Option<Vec<OrkvPeerSpec>>,
) -> PortResult<RegionEpoch> {
    if let Some(old_repl) = c
        .replicator
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        replicator_stop(&old_repl);
    }
    let mut meta = c
        .control_plane
        .get_region(region_id)
        .map_err(map_cluster_err)?;
    let ep = OrkvEpoch {
        term: new_epoch.term.max(meta.epoch.term + 1),
        conf_ver: new_epoch.conf_ver.max(meta.epoch.conf_ver),
    };
    if let Some(specs) = peer_override {
        let mut map = c
            .client_addrs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for p in &specs {
            map.insert(p.node_id, p.client_addr.clone());
        }
        let (voters, learners) = peer_specs_to_orkv(&specs);
        meta.peers = voters;
        meta.learners = learners;
    }
    let prev_leader = meta.leader_id;
    meta.epoch = ep;
    meta.leader_id = Some(c.config.node_id);
    c.control_plane
        .update_region(meta.clone())
        .map_err(map_cluster_err)?;
    let _ = fence_advance_epoch(
        &c.fence,
        region_id,
        ep,
        Some(c.config.advertise_addr.clone()),
    );
    if region_id == DEFAULT_REGION_ID {
        if let Ok(all) = c.control_plane.list_regions() {
            for mut sib in all {
                if sib.region_id != region_id && sib.leader_id == prev_leader {
                    sib.epoch = ep;
                    sib.leader_id = Some(c.config.node_id);
                    let _ = c.control_plane.update_region(sib.clone());
                    let _ = fence_advance_epoch(
                        &c.fence,
                        sib.region_id,
                        ep,
                        Some(c.config.advertise_addr.clone()),
                    );
                }
            }
        }
    }
    if let Ok(updated) = c.control_plane.list_regions() {
        let _ = router_replace_all(&c.router, updated);
    }

    let mut repl_peers = meta.peers.clone();
    repl_peers.extend(meta.learners.clone());
    let repl = start_pooled_replicator(
        region_id,
        c.config.node_id,
        ep,
        repl_peers,
        Arc::clone(&c.lsm),
        Arc::clone(&c.fence),
        Arc::clone(&c.lease),
        Duration::from_millis(c.config.ack_timeout_ms.max(250)),
        Arc::clone(&c.transport_pool),
    )?;
    lease_renew(&c.lease, ep.term, None);
    let hook = replicator_as_hook(Arc::clone(&repl));
    *c.replicator
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(repl);
    *c.engine_mode
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(EngineMode::Clustered {
        router: Arc::clone(&c.router),
        fence: Arc::clone(&c.fence),
        hook,
    });
    *c.role
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = OrkvNodeRole::Leader;
    Ok(from_orkv_epoch(ep))
}

/// Step down from Leader, revoking `LeaderLease` and fencing stale writes.
pub fn orkv_cluster_step_down(
    c: &OrkvNativeCluster,
    region_id: u64,
    new_epoch: RegionEpoch,
    new_leader_id: Option<u64>,
    leader_hint: Option<String>,
) -> PortResult<()> {
    lease_revoke_term(&c.lease, new_epoch.term);
    if let Some(old_repl) = c
        .replicator
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        replicator_stop(&old_repl);
    }
    *c.engine_mode
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(EngineMode::Standalone);
    *c.role
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = OrkvNodeRole::Follower;
    let ep = to_orkv_epoch(new_epoch);
    fence_advance_epoch(&c.fence, region_id, ep, leader_hint).map_err(map_cluster_err)?;
    if let Ok(mut meta) = c.control_plane.get_region(region_id) {
        if ep > meta.epoch {
            meta.epoch = ep;
        }
        if new_leader_id.is_some() {
            meta.leader_id = new_leader_id;
        }
        let _ = c.control_plane.update_region(meta);
    }
    Ok(())
}

/// Mark `dead_node_id` dead and run `FailoverCoordinator` election over surviving fences.
pub fn orkv_cluster_failover_elect(
    c: &OrkvNativeCluster,
    region_id: u64,
    dead_node_id: u64,
    leader_lsn: u64,
    surviving_heartbeats: &[(u64, u64, u64)],
    surviving_fences: &[&EpochFence],
) -> PortResult<Option<FailoverOutcome>> {
    let t = now_ms();
    failover_mark_dead(&c.failover, dead_node_id);
    for &(nid, mem_lsn, disk_lsn) in surviving_heartbeats {
        failover_record_heartbeat(&c.failover, nid, mem_lsn, disk_lsn, t);
    }
    failover_check_and_elect(
        &c.failover,
        &*c.control_plane,
        region_id,
        leader_lsn,
        t,
        surviving_fences,
    )
    .map_err(map_cluster_err)
}

/// Serve a local read respecting [`ReadPreference`]:
/// - `Leader`: 0-RTT linearizable `lease_local_get` when LeaderLease is valid;
/// - `FollowerOk` / `AnalyticalLearner`: direct local LSM read without Leader RTT.
pub fn orkv_cluster_read_local(
    c: &OrkvNativeCluster,
    cf_id: CfId,
    key: &[u8],
    pref: ReadPreference,
) -> PortResult<Option<Vec<u8>>> {
    match pref {
        ReadPreference::Leader => match current_role(c) {
            OrkvNodeRole::Standalone => lsm_get_vec(&c.lsm, cf_id, key).map_err(map_cluster_err),
            OrkvNodeRole::Leader => {
                let term = c
                    .control_plane
                    .get_region(DEFAULT_REGION_ID)
                    .map(|m| m.epoch.term)
                    .unwrap_or(1);
                lease_local_get(&c.lease, term, &c.lsm, cf_id, key)
                    .map(|opt| opt.map(|b| b.to_vec()))
                    .map_err(map_cluster_err)
            }
            OrkvNodeRole::Follower | OrkvNodeRole::Learner => Err(PortError::EpochStale {
                current_epoch: c
                    .control_plane
                    .get_region(DEFAULT_REGION_ID)
                    .map(|m| m.epoch.term)
                    .unwrap_or(0),
                leader_hint: super::orkv_cluster_view::primary_leader_hint(c),
            }),
        },
        ReadPreference::FollowerOk | ReadPreference::AnalyticalLearner => {
            lsm_get_vec(&c.lsm, cf_id, key).map_err(map_cluster_err)
        }
    }
}

/// Online O(1) logical Region split by key (`orkv_cluster::split_region_by_key`).
pub fn orkv_cluster_split_region(
    c: &OrkvNativeCluster,
    region_id: u64,
    split_key: &[u8],
    new_region_id: u64,
) -> PortResult<SplitResult> {
    let res = split_region_by_key(&*c.control_plane, region_id, split_key, new_region_id)
        .map_err(map_cluster_err)?;
    let regions = c.control_plane.list_regions().map_err(map_cluster_err)?;
    router_replace_all(&c.router, regions).map_err(map_cluster_err)?;
    if let Some(repl) = c
        .replicator
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        if repl.region_id == res.left.region_id {
            replicator_set_epoch(repl, res.left.epoch);
        }
    }
    Ok(res)
}

/// Online physical SST migration (`orkv_cluster::migrate_region_physical`) honoring `io_rate_limit_mbps`.
pub fn orkv_cluster_migrate_region(
    c: &OrkvNativeCluster,
    region_id: u64,
    dst_lsm: &LsmEngine,
    dst_node_id: u64,
    dst_repl_addr: &str,
    staging_root: &Path,
    dst_fence: Option<&EpochFence>,
) -> PortResult<MigrationStats> {
    let limiter = (c.config.io_rate_limit_mbps > 0)
        .then(|| new_rate_limiter(c.config.io_rate_limit_mbps.saturating_mul(1024 * 1024)));
    let target = PeerInfo {
        node_id: dst_node_id,
        addr: dst_repl_addr.to_string(),
        role: PeerRole::Voter,
    };
    let cfs: [CfId; 1] = [CF_KV];
    let extras = MigrationExtras {
        src_fence: Some(&c.fence),
        dst_fence,
        ..MigrationExtras::default()
    };
    let (_meta, stats) = migrate_region_physical(
        &*c.control_plane,
        region_id,
        &c.lsm,
        dst_lsm,
        target,
        &cfs,
        &[],
        staging_root,
        limiter.as_ref(),
        extras,
    )
    .map_err(map_cluster_err)?;
    let regions = c.control_plane.list_regions().map_err(map_cluster_err)?;
    router_replace_all(&c.router, regions).map_err(map_cluster_err)?;
    Ok(stats)
}

/// Wait until all WAL frames already received by local Follower/Learner are applied.
pub fn orkv_cluster_drain_follower(c: &OrkvNativeCluster, timeout: Duration) -> bool {
    if let Some(srv) = c
        .follower
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        return follower_drain_applied(srv, timeout);
    }
    if let Some(al) = c
        .learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        return follower_drain_applied(&al.follower, timeout);
    }
    true
}

/// Proactively renew LeaderLease via quorum heartbeat.
pub fn orkv_cluster_renew_lease(c: &OrkvNativeCluster) -> PortResult<bool> {
    let repl = c
        .replicator
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    match repl {
        Some(r) => replicator_renew_lease(&r, c.config.lease_ms.min(u32::MAX as u64) as u32)
            .map_err(map_cluster_err),
        None => Ok(false),
    }
}
