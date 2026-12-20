//! Slot-free cluster runtime boundary (`ClusterRuntimePort`, 02-3).
//!
//! Protocol frontends (SQL/MySQL, RESP, ES, Kafka, AMQP, Hrana, PGWire) depend
//! ONLY on this module — never on legacy Redis 16,384-slot routing (`router.rs`,
//! `topology.rs`, `hash.rs`) or concrete Raft internals.

pub mod legacy_guard;
pub mod region_ops;
pub mod types;

use std::sync::{Arc, RwLock};

use crate::storage_port::types::{PortError, PortResult};

pub use region_ops::{advance_region_epoch, split_region_route, validate_region_ranges};
pub use types::{
    ClusterMode, ClusterRuntimePort, ClusterTopologySnapshot, HealthReadiness, KeyRegionRoute,
    NativeRegionState, ReadPreference, RegionEpoch, StandaloneRuntime, WriteFenceResult,
};

const STANDALONE_EPOCH: RegionEpoch = RegionEpoch {
    conf_ver: 1,
    term: 1,
};

pub fn standalone_runtime(node_id: u64, advertise_addr: impl Into<String>) -> ClusterRuntimePort {
    ClusterRuntimePort::Standalone(StandaloneRuntime {
        node_id,
        advertise_addr: advertise_addr.into(),
    })
}

pub fn native_cluster_runtime(
    local_node_id: u64,
    local_addr: impl Into<String>,
    mut regions: Vec<KeyRegionRoute>,
) -> PortResult<ClusterRuntimePort> {
    regions.sort_by(|a, b| a.start_key.cmp(&b.start_key));
    validate_region_ranges(&regions)?;
    Ok(ClusterRuntimePort::NativeCluster(Arc::new(RwLock::new(
        NativeRegionState {
            local_node_id,
            local_addr: local_addr.into(),
            regions,
            ready: true,
        },
    ))))
}

pub fn mode(port: &ClusterRuntimePort) -> ClusterMode {
    match port {
        ClusterRuntimePort::Standalone(_) => ClusterMode::Standalone,
        ClusterRuntimePort::NativeCluster(_) => ClusterMode::NativeCluster,
    }
}

pub fn is_standalone(port: &ClusterRuntimePort) -> bool {
    matches!(port, ClusterRuntimePort::Standalone(_))
}

fn key_in_route(route: &KeyRegionRoute, key: &[u8]) -> bool {
    key >= route.start_key.as_slice()
        && (route.end_key.is_empty() || key < route.end_key.as_slice())
}

fn standalone_route(rt: &StandaloneRuntime) -> KeyRegionRoute {
    KeyRegionRoute {
        region_id: 1,
        epoch: STANDALONE_EPOCH,
        leader_node_id: rt.node_id,
        leader_addr: rt.advertise_addr.clone(),
        is_local_leader: true,
        start_key: Vec::new(),
        end_key: Vec::new(),
    }
}

/// Route a read for `key` under `pref`. Zero locks and zero network I/O in `Standalone`.
pub fn route_read(
    port: &ClusterRuntimePort,
    key: &[u8],
    _pref: ReadPreference,
) -> PortResult<KeyRegionRoute> {
    match port {
        ClusterRuntimePort::Standalone(rt) => Ok(standalone_route(rt)),
        ClusterRuntimePort::NativeCluster(state) => state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .regions
            .iter()
            .find(|r| key_in_route(r, key))
            .cloned()
            .ok_or(PortError::NotFound),
    }
}

/// Check local write leadership for `key` (zero-lock fast path in `Standalone`).
pub fn is_writable_leader(port: &ClusterRuntimePort, key: &[u8]) -> PortResult<RegionEpoch> {
    match check_write_fence(port, key, None) {
        WriteFenceResult::Allowed { epoch, .. } => Ok(epoch),
        WriteFenceResult::StaleEpoch {
            expected,
            leader_hint,
            ..
        } => Err(PortError::EpochStale {
            current_epoch: expected.term,
            leader_hint,
        }),
        WriteFenceResult::NotLeader { leader_hint, .. } => Err(PortError::EpochStale {
            current_epoch: current_epoch(port).term,
            leader_hint,
        }),
    }
}

/// Enforce epoch-fenced write admission (`orkv_cluster::fence_check_write`).
pub fn check_write_fence(
    port: &ClusterRuntimePort,
    key: &[u8],
    expected_epoch: Option<RegionEpoch>,
) -> WriteFenceResult {
    match port {
        ClusterRuntimePort::Standalone(_) => {
            if let Some(exp) = expected_epoch {
                if exp != STANDALONE_EPOCH {
                    return WriteFenceResult::StaleEpoch {
                        region_id: 1,
                        expected: STANDALONE_EPOCH,
                        actual: exp,
                        leader_hint: None,
                    };
                }
            }
            WriteFenceResult::Allowed {
                region_id: 1,
                epoch: STANDALONE_EPOCH,
            }
        }
        ClusterRuntimePort::NativeCluster(state) => {
            let guard = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(route) = guard.regions.iter().find(|r| key_in_route(r, key)) else {
                return WriteFenceResult::NotLeader {
                    region_id: 0,
                    leader_hint: None,
                };
            };
            if !route.is_local_leader {
                return WriteFenceResult::NotLeader {
                    region_id: route.region_id,
                    leader_hint: Some(route.leader_addr.clone()),
                };
            }
            if let Some(actual) = expected_epoch {
                if actual.term < route.epoch.term || actual.conf_ver < route.epoch.conf_ver {
                    return WriteFenceResult::StaleEpoch {
                        region_id: route.region_id,
                        expected: route.epoch,
                        actual,
                        leader_hint: Some(route.leader_addr.clone()),
                    };
                }
            }
            WriteFenceResult::Allowed {
                region_id: route.region_id,
                epoch: route.epoch,
            }
        }
    }
}

pub fn current_epoch(port: &ClusterRuntimePort) -> RegionEpoch {
    match port {
        ClusterRuntimePort::Standalone(_) => STANDALONE_EPOCH,
        ClusterRuntimePort::NativeCluster(state) => state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .regions
            .iter()
            .map(|r| r.epoch)
            .max()
            .unwrap_or_default(),
    }
}

pub fn set_native_ready(port: &ClusterRuntimePort, ready: bool) {
    if let ClusterRuntimePort::NativeCluster(state) = port {
        state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ready = ready;
    }
}

pub fn cluster_topology_snapshot(port: &ClusterRuntimePort) -> ClusterTopologySnapshot {
    match port {
        ClusterRuntimePort::Standalone(rt) => ClusterTopologySnapshot {
            mode: ClusterMode::Standalone,
            local_node_id: rt.node_id,
            local_addr: rt.advertise_addr.clone(),
            epoch: STANDALONE_EPOCH,
            regions: vec![standalone_route(rt)],
            peer_addrs: vec![rt.advertise_addr.clone()],
        },
        ClusterRuntimePort::NativeCluster(state) => {
            let guard = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut peers: Vec<String> = guard
                .regions
                .iter()
                .map(|r| r.leader_addr.clone())
                .collect();
            peers.push(guard.local_addr.clone());
            peers.sort();
            peers.dedup();
            let epoch = guard
                .regions
                .iter()
                .map(|r| r.epoch)
                .max()
                .unwrap_or_default();
            ClusterTopologySnapshot {
                mode: ClusterMode::NativeCluster,
                local_node_id: guard.local_node_id,
                local_addr: guard.local_addr.clone(),
                epoch,
                regions: guard.regions.clone(),
                peer_addrs: peers,
            }
        }
    }
}

pub fn health_and_readiness(port: &ClusterRuntimePort) -> HealthReadiness {
    match port {
        ClusterRuntimePort::Standalone(_) => HealthReadiness {
            alive: true,
            ready: true,
            mode: ClusterMode::Standalone,
            epoch: STANDALONE_EPOCH,
            reason: "standalone local bypass ready".into(),
        },
        ClusterRuntimePort::NativeCluster(state) => {
            let guard = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let epoch = guard
                .regions
                .iter()
                .map(|r| r.epoch)
                .max()
                .unwrap_or_default();
            let ready = guard.ready && !guard.regions.is_empty();
            HealthReadiness {
                alive: true,
                ready,
                mode: ClusterMode::NativeCluster,
                epoch,
                reason: if ready {
                    format!("native cluster ready ({} regions)", guard.regions.len())
                } else {
                    "native cluster warming up".into()
                },
            }
        }
    }
}
