//! Key-range region validation, monotonic epoch advancement, and split helpers (02-3).
//!
//! Mirrors `orkv_cluster::{fence_advance_epoch, split_region_by_key}` with pure
//! functions and zero 16,384-slot coupling.

use crate::storage_port::types::{PortError, PortResult};

use super::types::{ClusterRuntimePort, KeyRegionRoute, RegionEpoch};

/// Verify regions are sorted, contiguous (`left.end_key == right.start_key`),
/// and end with an open-ended empty `end_key`.
pub fn validate_region_ranges(regions: &[KeyRegionRoute]) -> PortResult<()> {
    if regions.is_empty() {
        return Err(PortError::InvalidArgument(
            "native cluster requires at least one key-range region".into(),
        ));
    }
    for pair in regions.windows(2) {
        let (left, right) = (&pair[0], &pair[1]);
        if left.end_key.is_empty() || left.end_key != right.start_key {
            return Err(PortError::InvalidArgument(format!(
                "non-contiguous region bounds between {} and {}",
                left.region_id, right.region_id
            )));
        }
    }
    if !regions
        .last()
        .map(|r| r.end_key.is_empty())
        .unwrap_or(false)
    {
        return Err(PortError::InvalidArgument(
            "last key-range region must have open-ended empty end_key".into(),
        ));
    }
    Ok(())
}

/// Advance region leadership/epoch monotonically (`orkv_cluster::fence_advance_epoch`).
pub fn advance_region_epoch(
    port: &ClusterRuntimePort,
    region_id: u64,
    next: RegionEpoch,
    new_leader: Option<(u64, String)>,
) -> PortResult<()> {
    let ClusterRuntimePort::NativeCluster(state) = port else {
        return Err(PortError::InvalidArgument(
            "standalone mode has immutable epoch".into(),
        ));
    };
    let mut guard = state
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let local_id = guard.local_node_id;
    let route = guard
        .regions
        .iter_mut()
        .find(|r| r.region_id == region_id)
        .ok_or(PortError::NotFound)?;
    if next < route.epoch {
        return Err(PortError::EpochStale {
            current_epoch: route.epoch.term,
            leader_hint: Some(route.leader_addr.clone()),
        });
    }
    route.epoch = next;
    if let Some((lid, laddr)) = new_leader {
        route.leader_node_id = lid;
        route.leader_addr = laddr;
        route.is_local_leader = lid == local_id;
    }
    Ok(())
}

/// Split a key-range region at `split_key` (`orkv_cluster::split_region_by_key`),
/// bumping `conf_ver` on both resulting contiguous regions.
pub fn split_region_route(
    port: &ClusterRuntimePort,
    region_id: u64,
    split_key: Vec<u8>,
    new_region_id: u64,
) -> PortResult<(KeyRegionRoute, KeyRegionRoute)> {
    let ClusterRuntimePort::NativeCluster(state) = port else {
        return Err(PortError::InvalidArgument(
            "cannot split region in standalone mode".into(),
        ));
    };
    let mut guard = state
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let idx = guard
        .regions
        .iter()
        .position(|r| r.region_id == region_id)
        .ok_or(PortError::NotFound)?;
    let orig = guard.regions[idx].clone();
    if split_key <= orig.start_key || (!orig.end_key.is_empty() && split_key >= orig.end_key) {
        return Err(PortError::InvalidArgument(
            "split_key must fall strictly inside region bounds".into(),
        ));
    }
    let next_epoch = RegionEpoch {
        conf_ver: orig.epoch.conf_ver + 1,
        term: orig.epoch.term,
    };
    let left = KeyRegionRoute {
        end_key: split_key.clone(),
        epoch: next_epoch,
        ..orig.clone()
    };
    let right = KeyRegionRoute {
        region_id: new_region_id,
        start_key: split_key,
        epoch: next_epoch,
        ..orig
    };
    guard.regions[idx] = left.clone();
    guard.regions.insert(idx + 1, right.clone());
    Ok((left, right))
}
