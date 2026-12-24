//! Read-only routing, EpochFence query, topology snapshot, status, and
//! Prometheus metrics helpers for [`OrkvNativeCluster`] (06-2).

use std::sync::atomic::Ordering;

use orkv_cluster::{
    fence_check_write, fence_current, follower_stats, learner_stats, lease_is_valid, lease_stats,
    region_leader_addr, replicator_stats, router_list_regions, router_route_key, ControlPlane,
    PeerInfo, PeerRole, RegionMeta,
};
use orkv_columnar::{ColDef, ColType, TableSchema};
use orkv_core::OrkvError;

use crate::storage_port::types::{PortError, PortResult};

use super::orkv_cluster::{
    current_role, from_orkv_epoch, to_orkv_epoch, OrkvNativeCluster, DEFAULT_REGION_ID,
};
use super::orkv_v5_wiring::orkv_cluster_v5_telemetry;
use super::types::{
    ClusterMode, ClusterTopologySnapshot, HealthReadiness, KeyRegionRoute, OrkvClusterStatus,
    OrkvNodeRole, OrkvPeerSpec, ReadPreference, RegionEpoch, WriteFenceResult,
};

pub(crate) fn primary_leader_hint(c: &OrkvNativeCluster) -> Option<String> {
    c.control_plane
        .get_region(DEFAULT_REGION_ID)
        .ok()
        .map(|m| resolve_client_addr(c, &m))
}

pub(crate) fn region_to_route(c: &OrkvNativeCluster, m: &RegionMeta) -> KeyRegionRoute {
    let leader_node_id = m.leader_id.unwrap_or(c.config.node_id);
    let is_local_leader = leader_node_id == c.config.node_id
        && matches!(
            current_role(c),
            OrkvNodeRole::Leader | OrkvNodeRole::Standalone
        );
    KeyRegionRoute {
        region_id: m.region_id,
        epoch: from_orkv_epoch(m.epoch),
        leader_node_id,
        leader_addr: resolve_client_addr(c, m),
        is_local_leader,
        start_key: m.start_key.clone(),
        end_key: m.end_key.clone(),
    }
}

pub fn orkv_cluster_route_read(
    c: &OrkvNativeCluster,
    key: &[u8],
    _pref: ReadPreference,
) -> PortResult<KeyRegionRoute> {
    let meta = router_route_key(&c.router, key)
        .or_else(|| c.control_plane.get_region(DEFAULT_REGION_ID).ok())
        .ok_or(PortError::NotFound)?;
    Ok(region_to_route(c, &meta))
}

pub fn orkv_cluster_check_write_fence(
    c: &OrkvNativeCluster,
    key: &[u8],
    expected_epoch: Option<RegionEpoch>,
) -> WriteFenceResult {
    let meta = match router_route_key(&c.router, key)
        .or_else(|| c.control_plane.get_region(DEFAULT_REGION_ID).ok())
    {
        Some(m) => m,
        None => {
            return WriteFenceResult::NotLeader {
                region_id: 0,
                leader_hint: None,
            };
        }
    };
    let role = current_role(c);
    if !matches!(role, OrkvNodeRole::Leader | OrkvNodeRole::Standalone)
        || (role == OrkvNodeRole::Leader && meta.leader_id != Some(c.config.node_id))
    {
        return WriteFenceResult::NotLeader {
            region_id: meta.region_id,
            leader_hint: Some(resolve_client_addr(c, &meta)),
        };
    }
    let req_ep = expected_epoch.map_or(meta.epoch, to_orkv_epoch);
    match fence_check_write(&c.fence, meta.region_id, req_ep) {
        Ok(()) => WriteFenceResult::Allowed {
            region_id: meta.region_id,
            epoch: from_orkv_epoch(meta.epoch),
        },
        Err(OrkvError::StaleEpoch { leader_hint, .. }) => {
            let (cur, f_hint) = fence_current(&c.fence, meta.region_id);
            WriteFenceResult::StaleEpoch {
                region_id: meta.region_id,
                expected: from_orkv_epoch(cur),
                actual: from_orkv_epoch(req_ep),
                leader_hint: leader_hint
                    .or(f_hint)
                    .or_else(|| Some(resolve_client_addr(c, &meta))),
            }
        }
        Err(_) => WriteFenceResult::NotLeader {
            region_id: meta.region_id,
            leader_hint: Some(resolve_client_addr(c, &meta)),
        },
    }
}

pub fn orkv_cluster_current_epoch(c: &OrkvNativeCluster) -> RegionEpoch {
    let from_router = router_list_regions(&c.router)
        .into_iter()
        .map(|m| from_orkv_epoch(m.epoch))
        .max()
        .unwrap_or_default();
    let (f_ep, _) = fence_current(&c.fence, DEFAULT_REGION_ID);
    from_router.max(from_orkv_epoch(f_ep))
}

pub fn orkv_cluster_topology_snapshot(c: &OrkvNativeCluster) -> ClusterTopologySnapshot {
    let regions: Vec<KeyRegionRoute> = router_list_regions(&c.router)
        .iter()
        .map(|m| region_to_route(c, m))
        .collect();
    let mut peers: Vec<String> = c
        .client_addrs
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    peers.sort();
    peers.dedup();
    ClusterTopologySnapshot {
        mode: if current_role(c) == OrkvNodeRole::Standalone {
            ClusterMode::Standalone
        } else {
            ClusterMode::NativeCluster
        },
        local_node_id: c.config.node_id,
        local_addr: c.config.advertise_addr.clone(),
        epoch: orkv_cluster_current_epoch(c),
        regions,
        peer_addrs: peers,
    }
}

pub fn orkv_cluster_health_readiness(c: &OrkvNativeCluster) -> HealthReadiness {
    let ready = c.ready.load(Ordering::Acquire);
    let role = current_role(c);
    let ep = orkv_cluster_current_epoch(c);
    let count = router_list_regions(&c.router).len();
    HealthReadiness {
        alive: true,
        ready,
        mode: if role == OrkvNodeRole::Standalone {
            ClusterMode::Standalone
        } else {
            ClusterMode::NativeCluster
        },
        epoch: ep,
        reason: format!("orkv_native_cluster role={} regions={count}", role.as_str()),
    }
}

pub fn orkv_cluster_status(c: &OrkvNativeCluster) -> OrkvClusterStatus {
    let role = current_role(c);
    let ep = orkv_cluster_current_epoch(c);
    let mut applied_lsn = 0u64;
    let mut mem_lsn = 0u64;
    let mut disk_lsn = 0u64;
    let mut fenced_rejects = c.dispatch_metrics.fenced_rejects.load(Ordering::Relaxed);
    if let Some(srv) = c
        .follower
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        let st = follower_stats(srv);
        applied_lsn = st.applied_lsn;
        mem_lsn = st.mem_lsn;
        disk_lsn = st.disk_lsn;
        fenced_rejects = fenced_rejects.saturating_add(st.fenced_rejects);
    } else if let Some(al) = c
        .learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        let (st, _) = learner_stats(al);
        applied_lsn = st.applied_lsn;
        mem_lsn = st.mem_lsn;
        disk_lsn = st.disk_lsn;
        fenced_rejects = fenced_rejects.saturating_add(st.fenced_rejects);
    }
    let max_peer_lag = c
        .replicator
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|r| replicator_stats(r).max_voter_lag_lsn)
        .unwrap_or_else(|| mem_lsn.saturating_sub(applied_lsn));
    let v5 = orkv_cluster_v5_telemetry(c);
    OrkvClusterStatus {
        node_id: c.config.node_id,
        role,
        repl_mode: c.config.repl_mode,
        repl_addr: c
            .repl_addr
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
        advertise_addr: c.config.advertise_addr.clone(),
        epoch: ep,
        leader_hint: primary_leader_hint(c),
        lease_valid: lease_is_valid(&c.lease, ep.term),
        region_count: router_list_regions(&c.router).len(),
        applied_lsn,
        mem_lsn,
        disk_lsn,
        max_peer_lag,
        fenced_rejects,
        flat_lease_enabled: v5.flat_lease_enabled,
        lease_clock_mode: v5.lease_clock_mode,
        transport_lanes: v5.transport_lanes,
        repl_raw_bytes: v5.repl_raw_bytes,
        repl_wire_bytes: v5.repl_wire_bytes,
        lz4_enabled: v5.lz4_enabled,
    }
}

/// Render Prometheus exposition lines (`rdb_repl_lag_seqs`, `rdb_repl_epoch`, `rdb_repl_role`).
pub fn orkv_cluster_prometheus_metrics(c: &OrkvNativeCluster) -> String {
    let st = orkv_cluster_status(c);
    let ls = lease_stats(&c.lease);
    format!(
        "# HELP rdb_repl_lag_seqs ORkv native cluster replication lag in WAL sequences\n\
         # TYPE rdb_repl_lag_seqs gauge\n\
         rdb_repl_lag_seqs {}\n\
         # HELP rdb_repl_epoch ORkv native cluster current region epoch term\n\
         # TYPE rdb_repl_epoch gauge\n\
         rdb_repl_epoch {}\n\
         # HELP rdb_repl_role ORkv native cluster node role (0=standalone 1=leader 2=follower 3=learner)\n\
         # TYPE rdb_repl_role gauge\n\
         rdb_repl_role{{role=\"{}\"}} {}\n\
         # HELP rdb_repl_fenced_rejects Total stale-epoch writes blocked by EpochFence\n\
         # TYPE rdb_repl_fenced_rejects counter\n\
         rdb_repl_fenced_rejects {}\n\
         # HELP rdb_repl_lease_valid Whether LeaderLease is valid for local 0-RTT reads\n\
         # TYPE rdb_repl_lease_valid gauge\n\
         rdb_repl_lease_valid {}\n\
         # HELP rdb_repl_lease_hits Total 0-RTT LeaderLease read hits\n\
         # TYPE rdb_repl_lease_hits counter\n\
         rdb_repl_lease_hits {}\n\
         # HELP rdb_repl_region_count Active ORkv key-range Region count\n\
         # TYPE rdb_repl_region_count gauge\n\
         rdb_repl_region_count {}\n\
         # HELP rdb_repl_flat_lease_enabled Whether 128B lock-free FlatLeaseTable is active\n\
         # TYPE rdb_repl_flat_lease_enabled gauge\n\
         rdb_repl_flat_lease_enabled{{clock_mode=\"{}\"}} {}\n\
         # HELP rdb_repl_transport_lanes Active PeerTransportPool TCP lanes\n\
         # TYPE rdb_repl_transport_lanes gauge\n\
         rdb_repl_transport_lanes {}\n\
         # HELP rdb_repl_lz4_enabled Whether LZ4 WAL wire compression is enabled\n\
         # TYPE rdb_repl_lz4_enabled gauge\n\
         rdb_repl_lz4_enabled {}\n\
         # HELP rdb_repl_raw_bytes Total uncompressed WAL replication bytes sent\n\
         # TYPE rdb_repl_raw_bytes counter\n\
         rdb_repl_raw_bytes {}\n\
         # HELP rdb_repl_wire_bytes Total wire WAL replication bytes sent\n\
         # TYPE rdb_repl_wire_bytes counter\n\
         rdb_repl_wire_bytes {}\n",
        st.max_peer_lag,
        st.epoch.term,
        st.role.as_str(),
        st.role.metric_code(),
        st.fenced_rejects,
        if st.lease_valid { 1 } else { 0 },
        ls.lease_hits,
        st.region_count,
        st.lease_clock_mode,
        if st.flat_lease_enabled { 1 } else { 0 },
        st.transport_lanes,
        if st.lz4_enabled { 1 } else { 0 },
        st.repl_raw_bytes,
        st.repl_wire_bytes,
    )
}

pub(crate) fn peer_specs_to_orkv(specs: &[OrkvPeerSpec]) -> (Vec<PeerInfo>, Vec<PeerInfo>) {
    let mut voters = Vec::new();
    let mut learners = Vec::new();
    for p in specs {
        let info = PeerInfo {
            node_id: p.node_id,
            addr: p.repl_addr.clone(),
            role: if p.is_learner {
                PeerRole::Learner
            } else {
                PeerRole::Voter
            },
        };
        if p.is_learner {
            learners.push(info);
        } else {
            voters.push(info);
        }
    }
    (voters, learners)
}

pub(crate) fn resolve_client_addr(c: &OrkvNativeCluster, meta: &RegionMeta) -> String {
    let map = c
        .client_addrs
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(lid) = meta.leader_id {
        if let Some(addr) = map.get(&lid) {
            return addr.clone();
        }
    }
    region_leader_addr(meta).unwrap_or_else(|| c.config.advertise_addr.clone())
}

pub(crate) fn default_learner_schema() -> TableSchema {
    TableSchema {
        table_id: 1,
        pk_col_idx: 0,
        columns: vec![
            ColDef {
                name: "id".to_string(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: true,
            },
            ColDef {
                name: "val".to_string(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: false,
            },
        ],
    }
}
