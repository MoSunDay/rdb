//! ORkv V5/V6 native cluster wiring (`11-2`):
//! - `PeerTransportPool` + `start_leader_replicator_pooled` + LZ4 wire compression
//! - 128B-aligned lock-free `FlatLeaseTable` attached to `LeaderLease` & `EpochFence`
//! - Multi-Region uniform sharding (`1..=1024` Regions via `new_uniform_sharded_router`)
//! - Online `split_region_midpoint`, `merge_adjacent_regions`, `transfer_leader`, and live LZ4 toggle.

use std::sync::Arc;
use std::time::Duration;

use orkv_cluster::{
    fence_attach_flat_table, flat_entry_fenced, lease_attach_flat_mirror, lease_clock_mode,
    lease_revoke_term, merge_adjacent_regions, new_peer_transport_pool, new_uniform_sharded_router,
    pack_region_epoch, pool_set_compression, pool_stats, pool_stop, replicator_compression_stats,
    replicator_set_compression, replicator_set_epoch, router_list_regions, router_replace_all,
    split_region_midpoint, start_leader_replicator_pooled, transfer_leader, ControlPlane,
    EpochFence, FlatLeaseEntry, FlatLeaseTable, LeaderLease, LeaderReplicator, PeerInfo,
    PeerTransportPool, RegionEpoch as OrkvEpoch, RegionMeta, TOTAL_HASH_SLOTS,
};
use orkv_lsm::LsmEngine;
use serde::{Deserialize, Serialize};

use crate::storage_port::types::{PortError, PortResult};

use super::orkv_cluster::{map_cluster_err, to_orkv_policy, OrkvNativeCluster, DEFAULT_REGION_ID};
use super::orkv_cluster_view::region_to_route;
use super::types::{KeyRegionRoute, OrkvClusterConfig, OrkvNodeRole};

/// Snapshot of ORkv V5/V6 transport pool, LZ4 compression & flat-lease telemetry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrkvV5Telemetry {
    pub flat_lease_enabled: bool,
    pub lease_clock_mode: String,
    pub transport_lanes: usize,
    pub registered_regions: usize,
    pub frames_sent: u64,
    pub repl_raw_bytes: u64,
    pub repl_wire_bytes: u64,
    pub lz4_enabled: bool,
}

/// Build the initial region set for `open_orkv_native_cluster`:
/// - `region_count <= 1`: single full-span Region (`DEFAULT_REGION_ID = 1`, backward compatible).
/// - `region_count > 1`: uniform sharded `1..=1024` Regions via `new_uniform_sharded_router`.
pub(crate) fn build_initial_regions(
    cfg: &OrkvClusterConfig,
    voters: &[PeerInfo],
    learners: &[PeerInfo],
    init_leader: Option<u64>,
) -> PortResult<Vec<RegionMeta>> {
    let count = cfg.region_count.clamp(1, 1024);
    if count <= 1 {
        return Ok(vec![RegionMeta {
            region_id: DEFAULT_REGION_ID,
            cluster_id: cfg.cluster_id,
            tenant_id: 0,
            slot_start: 0,
            slot_end: TOTAL_HASH_SLOTS,
            start_key: Vec::new(),
            end_key: Vec::new(),
            epoch: OrkvEpoch {
                term: 1,
                conf_ver: 1,
            },
            leader_id: init_leader,
            peers: voters.to_vec(),
            learners: learners.to_vec(),
            policy: to_orkv_policy(cfg.repl_mode),
        }]);
    }
    let tmp_router = new_uniform_sharded_router(
        cfg.cluster_id,
        0,
        count,
        voters.to_vec(),
        learners.to_vec(),
        to_orkv_policy(cfg.repl_mode),
    )
    .map_err(map_cluster_err)?;
    let mut regions = router_list_regions(&tmp_router);
    for meta in &mut regions {
        meta.leader_id = init_leader;
    }
    Ok(regions)
}

/// Allocate and wire a 128B-aligned lock-free [`FlatLeaseTable`] mirroring both
/// [`LeaderLease`] deadlines and [`EpochFence`] fencing state across all `regions`.
pub(crate) fn attach_flat_lease_table(
    regions: &[RegionMeta],
    lease: &LeaderLease,
    fence: &EpochFence,
) -> Arc<FlatLeaseTable> {
    let entries: Vec<FlatLeaseEntry> = (0..regions.len().max(1))
        .map(|_| flat_entry_fenced())
        .collect();
    let table = Arc::new(FlatLeaseTable::from_entries(entries));
    let mut bindings = Vec::with_capacity(regions.len());
    for (idx, meta) in regions.iter().enumerate() {
        lease_attach_flat_mirror(lease, &table, idx, meta.epoch.term);
        let packed = pack_region_epoch(meta.epoch);
        bindings.push((meta.region_id, idx, packed));
    }
    fence_attach_flat_table(fence, &table, &bindings);
    table
}

/// Create the node-level shared TCP [`PeerTransportPool`] (1..=4 lanes/peer + optional LZ4).
pub(crate) fn create_transport_pool(cfg: &OrkvClusterConfig) -> Arc<PeerTransportPool> {
    new_peer_transport_pool(
        cfg.node_id,
        cfg.transport_lanes_per_peer.clamp(1, 4),
        cfg.repl_compression_lz4,
    )
}

/// Start a pooled [`LeaderReplicator`] multiplexed over `pool` (`PeerTransportPool` + LZ4).
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_pooled_replicator(
    region_id: u64,
    leader_id: u64,
    epoch: OrkvEpoch,
    peers: Vec<PeerInfo>,
    lsm: Arc<LsmEngine>,
    fence: Arc<EpochFence>,
    lease: Arc<LeaderLease>,
    ack_timeout: Duration,
    pool: Arc<PeerTransportPool>,
) -> PortResult<Arc<LeaderReplicator>> {
    let repl = start_leader_replicator_pooled(
        region_id,
        leader_id,
        epoch,
        peers,
        lsm,
        fence,
        lease,
        ack_timeout,
        pool,
        false,
    )
    .map_err(map_cluster_err)?;
    Ok(Arc::new(repl))
}

/// Stop the shared [`PeerTransportPool`] after replicators have unregistered.
pub(crate) fn stop_transport_pool(pool: &PeerTransportPool) {
    pool_stop(pool);
}

/// Online O(1) logical Region split at its geometric slot midpoint (`split_region_midpoint`).
pub fn orkv_cluster_split_midpoint(
    c: &OrkvNativeCluster,
    region_id: u64,
    new_region_id: u64,
) -> PortResult<(KeyRegionRoute, KeyRegionRoute)> {
    let res = split_region_midpoint(&*c.control_plane, region_id, new_region_id)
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
    Ok((
        region_to_route(c, &res.left),
        region_to_route(c, &res.right),
    ))
}

/// Online O(1) logical merge of two adjacent Regions (`merge_adjacent_regions`).
pub fn orkv_cluster_merge_regions(
    c: &OrkvNativeCluster,
    left_id: u64,
    right_id: u64,
) -> PortResult<KeyRegionRoute> {
    let res = merge_adjacent_regions(&c.control_plane, &c.lsm, left_id, right_id)
        .map_err(map_cluster_err)?;
    let regions = c.control_plane.list_regions().map_err(map_cluster_err)?;
    router_replace_all(&c.router, regions).map_err(map_cluster_err)?;
    if let Some(repl) = c
        .replicator
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        if repl.region_id == res.merged.region_id {
            replicator_set_epoch(repl, res.merged.epoch);
        }
    }
    Ok(region_to_route(c, &res.merged))
}

/// Online leadership transfer for `region_id` to `new_leader_id` (`transfer_leader`).
pub fn orkv_cluster_transfer_leader(
    c: &OrkvNativeCluster,
    region_id: u64,
    new_leader_id: u64,
) -> PortResult<KeyRegionRoute> {
    if new_leader_id == 0 {
        return Err(PortError::InvalidArgument(
            "new_leader_id must be > 0".into(),
        ));
    }
    let meta =
        transfer_leader(&*c.control_plane, region_id, new_leader_id).map_err(map_cluster_err)?;
    let regions = c.control_plane.list_regions().map_err(map_cluster_err)?;
    let still_leads_any = regions
        .iter()
        .any(|m| m.leader_id == Some(c.config.node_id));
    router_replace_all(&c.router, regions).map_err(map_cluster_err)?;
    if region_id == DEFAULT_REGION_ID && new_leader_id != c.config.node_id && !still_leads_any {
        lease_revoke_term(&c.lease, meta.epoch.term);
        *c.role
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = OrkvNodeRole::Follower;
    }
    Ok(region_to_route(c, &meta))
}

/// Dynamically toggle LZ4 WAL replication compression on both transport pool and active replicator.
pub fn orkv_cluster_set_lz4(c: &OrkvNativeCluster, enabled: bool) {
    pool_set_compression(&c.transport_pool, enabled);
    if let Some(repl) = c
        .replicator
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        replicator_set_compression(repl, enabled);
    }
    c.lz4_enabled
        .store(enabled, std::sync::atomic::Ordering::Release);
}

/// Collect live ORkv V5/V6 transport pool, compression & flat-lease telemetry.
pub fn orkv_cluster_v5_telemetry(c: &OrkvNativeCluster) -> OrkvV5Telemetry {
    let ps = pool_stats(&c.transport_pool);
    let (repl_raw, repl_wire) = c
        .replicator
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|r| replicator_compression_stats(r))
        .unwrap_or((0, 0));
    OrkvV5Telemetry {
        flat_lease_enabled: c.flat_lease.is_some(),
        lease_clock_mode: lease_clock_mode().to_string(),
        transport_lanes: ps.total_lanes,
        registered_regions: ps.registered_regions,
        frames_sent: ps.frames_sent,
        repl_raw_bytes: repl_raw.max(ps.raw_bytes_sent),
        repl_wire_bytes: repl_wire.max(ps.wire_bytes_sent),
        lz4_enabled: c.lz4_enabled.load(std::sync::atomic::Ordering::Acquire),
    }
}
