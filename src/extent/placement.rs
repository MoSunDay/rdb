//! Stateless rack/node-aware 3-replica placement selector & hot Open Segment router (`22-2`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use dashmap::DashMap;

use super::meta_plane::{alloc_extent_id, get_extent_meta, put_extent_meta, ExtentMetaPlane};
use super::meta_schema::ExtentMeta;
use super::types::{ExtentError, ExtentId, ExtentResult, ExtentState, ReplicaTarget};

/// Health & capacity snapshot for one storage node participating in Extent placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageNodeInfo {
    pub node_id: u64,
    pub addr: String,
    pub rack: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub healthy: bool,
    pub last_heartbeat_ms: u64,
}

/// Live cluster node inventory & active Open Segment router per workload tag.
#[derive(Default)]
pub struct PlacementRegistry {
    nodes: DashMap<u64, StorageNodeInfo>,
    hot_open: DashMap<String, ExtentId>,
    alloc_mu: Mutex<()>,
}

pub fn new_placement_registry() -> Arc<PlacementRegistry> {
    Arc::new(PlacementRegistry::default())
}

pub fn upsert_storage_node(reg: &PlacementRegistry, info: StorageNodeInfo) {
    reg.nodes.insert(info.node_id, info);
}

pub fn mark_node_health(reg: &PlacementRegistry, node_id: u64, healthy: bool) {
    if let Some(mut e) = reg.nodes.get_mut(&node_id) {
        e.healthy = healthy;
    }
}

pub fn list_storage_nodes(reg: &PlacementRegistry) -> Vec<StorageNodeInfo> {
    reg.nodes.iter().map(|e| e.value().clone()).collect()
}

/// Pure rack-aware, capacity-balanced replica selector.
///
/// 1. Filters out unhealthy nodes (`!n.healthy`).
/// 2. Sorts candidates by `free_bytes` descending (deterministic tie-break by rotated `node_id`).
/// 3. Pass 1 picks nodes from distinct racks for failure-domain isolation;
///    Pass 2 fills any remaining slots from distinct remaining healthy nodes.
pub fn select_replicas(
    nodes: &[StorageNodeInfo],
    rf: usize,
    seed: u64,
) -> ExtentResult<Vec<ReplicaTarget>> {
    if rf == 0 {
        return Err(ExtentError::InvalidArg("replication factor must be >= 1".into()));
    }
    let mut healthy: Vec<&StorageNodeInfo> = nodes.iter().filter(|n| n.healthy).collect();
    if healthy.len() < rf {
        return Err(ExtentError::QuorumFailed {
            acked: healthy.len(),
            needed: rf,
            detail: "insufficient healthy storage nodes for placement".into(),
        });
    }
    healthy.sort_by(|a, b| {
        b.free_bytes
            .cmp(&a.free_bytes)
            .then_with(|| (a.node_id.wrapping_add(seed)).cmp(&(b.node_id.wrapping_add(seed))))
    });

    let mut chosen: Vec<ReplicaTarget> = Vec::with_capacity(rf);
    let mut used_racks: HashSet<&str> = HashSet::with_capacity(rf);
    let mut used_nodes: HashSet<u64> = HashSet::with_capacity(rf);

    // Pass 1: maximize rack diversity
    for n in &healthy {
        if chosen.len() == rf {
            break;
        }
        if used_racks.insert(n.rack.as_str()) {
            used_nodes.insert(n.node_id);
            chosen.push(ReplicaTarget { node_id: n.node_id, addr: n.addr.clone() });
        }
    }
    // Pass 2: fill remaining replicas if cluster has fewer than `rf` racks
    for n in &healthy {
        if chosen.len() == rf {
            break;
        }
        if used_nodes.insert(n.node_id) {
            chosen.push(ReplicaTarget { node_id: n.node_id, addr: n.addr.clone() });
        }
    }
    Ok(chosen)
}

/// Select a replica set with `preferred_leader_id` placed first if healthy.
pub fn select_replicas_with_leader(
    nodes: &[StorageNodeInfo],
    rf: usize,
    preferred_leader_id: u64,
    seed: u64,
) -> ExtentResult<Vec<ReplicaTarget>> {
    let mut reps = select_replicas(nodes, rf, seed)?;
    if let Some(pos) = reps.iter().position(|r| r.node_id == preferred_leader_id) {
        reps.swap(0, pos);
    } else if let Some(leader_node) = nodes.iter().find(|n| n.node_id == preferred_leader_id && n.healthy) {
        if !reps.is_empty() {
            reps.pop();
        }
        reps.insert(0, ReplicaTarget { node_id: leader_node.node_id, addr: leader_node.addr.clone() });
    }
    Ok(reps)
}

/// Reserve a monotonic `ExtentId` + rack-aware replica set in memory without premature ORkv WAL sync.
/// Callers committing atomically at seal time (e.g. `ExtentSnapshotStore`) avoid a redundant fsync (`27-1`).
pub fn plan_new_extent(
    mp: &ExtentMetaPlane,
    reg: &PlacementRegistry,
    rf: usize,
    preferred_leader_id: u64,
    epoch: u64,
) -> ExtentResult<ExtentMeta> {
    let eid = alloc_extent_id(mp);
    let nodes = list_storage_nodes(reg);
    let replicas = select_replicas_with_leader(&nodes, rf, preferred_leader_id, eid)?;
    Ok(ExtentMeta {
        extent_id: eid,
        state: ExtentState::Open,
        epoch,
        size: 0,
        live_bytes: 0,
        dead_bytes: 0,
        refcount: 0,
        replicas,
        ec_stripe: None,
    })
}

/// Allocate a brand-new Open Extent segment in ORkv Meta Plane with rack-aware placement.
pub fn allocate_open_extent(
    mp: &ExtentMetaPlane,
    reg: &PlacementRegistry,
    rf: usize,
    preferred_leader_id: u64,
    epoch: u64,
) -> ExtentResult<ExtentMeta> {
    let em = plan_new_extent(mp, reg, rf, preferred_leader_id, epoch)?;
    put_extent_meta(mp, &em)?;
    Ok(em)
}

/// Route `tag` (e.g. `"s3:bucket"` or `"kafka:topic:0"`) to its active Open segment,
/// rotating automatically when full or sealed.
pub fn route_or_allocate_open_extent(
    mp: &ExtentMetaPlane,
    reg: &PlacementRegistry,
    tag: &str,
    rf: usize,
    preferred_leader_id: u64,
    epoch: u64,
    max_seg_bytes: u64,
) -> ExtentResult<ExtentMeta> {
    if let Some(cur_id) = reg.hot_open.get(tag).map(|e| *e.value()) {
        if let Some(em) = get_extent_meta(mp, cur_id)? {
            if em.state == ExtentState::Open && em.size < max_seg_bytes && em.epoch <= epoch {
                return Ok(em);
            }
        }
    }
    let _g = reg.alloc_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cur_id) = reg.hot_open.get(tag).map(|e| *e.value()) {
        if let Some(em) = get_extent_meta(mp, cur_id)? {
            if em.state == ExtentState::Open && em.size < max_seg_bytes && em.epoch <= epoch {
                return Ok(em);
            }
        }
    }
    let fresh = allocate_open_extent(mp, reg, rf, preferred_leader_id, epoch)?;
    reg.hot_open.insert(tag.to_string(), fresh.extent_id);
    Ok(fresh)
}

/// Evict `tag`'s cached hot Open segment (e.g. after explicit `seal()`).
pub fn clear_hot_open_extent(reg: &PlacementRegistry, tag: &str) {
    reg.hot_open.remove(tag);
}
