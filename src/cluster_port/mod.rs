//! Slot-free cluster runtime boundary (`ClusterRuntimePort`, 02-3 / 06-2).
//!
//! Protocol frontends (SQL/MySQL, RESP, ES, Kafka, AMQP, Hrana, PGWire) depend
//! ONLY on this module — never on legacy Redis 16,384-slot routing (`router.rs`,
//! `topology.rs`, `hash.rs`) or concrete Raft internals.

#[cfg(all(feature = "full", feature = "backend-orkv"))]
pub mod http_admin;
#[cfg(feature = "backend-orkv")]
pub mod learner_route;
#[cfg(feature = "full")]
pub mod legacy_guard;
#[cfg(feature = "backend-orkv")]
pub mod orkv_cluster;
#[cfg(feature = "backend-orkv")]
pub mod orkv_cluster_ops;
#[cfg(feature = "backend-orkv")]
pub mod orkv_cluster_view;
#[cfg(feature = "backend-orkv")]
pub mod orkv_v5_wiring;
pub mod region_ops;
pub mod types;
#[cfg(feature = "backend-orkv")]
pub mod write_coalesce;

use std::sync::{Arc, RwLock};

use crate::storage_port::types::{PortError, PortResult};

#[cfg(feature = "backend-orkv")]
pub use learner_route::{
    orkv_cluster_attach_learner, orkv_cluster_learner_aggregate, orkv_cluster_learner_drain,
    orkv_cluster_learner_htap_stats, orkv_cluster_learner_ingest_segment,
    orkv_cluster_learner_peer_info, orkv_cluster_learner_project, orkv_cluster_register_learner,
    orkv_cluster_route_analytical_read,
};
pub use orkv_cluster::{
    open_orkv_native_cluster, orkv_cluster_close, orkv_cluster_dispatch_write,
    orkv_cluster_lookup_sql_rpc, orkv_cluster_make_store_dispatcher, orkv_cluster_register_sql_rpc,
    OrkvNativeCluster,
};
#[cfg(feature = "backend-orkv")]
pub use orkv_cluster_ops::{
    orkv_cluster_drain_follower, orkv_cluster_failover_elect, orkv_cluster_fence_epoch,
    orkv_cluster_migrate_region, orkv_cluster_promote_leader, orkv_cluster_read_local,
    orkv_cluster_renew_lease, orkv_cluster_split_region, orkv_cluster_step_down,
};
#[cfg(feature = "backend-orkv")]
pub use orkv_v5_wiring::{
    orkv_cluster_merge_regions, orkv_cluster_set_lz4, orkv_cluster_split_midpoint,
    orkv_cluster_transfer_leader, orkv_cluster_v5_telemetry, OrkvV5Telemetry,
};

#[cfg(feature = "backend-orkv")]
pub use orkv_cluster_view::{
    orkv_cluster_prometheus_metrics, orkv_cluster_route_read, orkv_cluster_status,
    orkv_cluster_topology_snapshot,
};
pub use region_ops::{advance_region_epoch, split_region_route, validate_region_ranges};
#[cfg(feature = "backend-orkv")]
pub use write_coalesce::{coalescer_stats, orkv_cluster_dispatch_write_coalesced};
pub use types::{
    ClusterMode, ClusterRuntimePort, ClusterTopologySnapshot, HealthReadiness, KeyRegionRoute,
    NativeRegionState, OrkvClusterConfig, OrkvClusterStatus, OrkvNodeRole, OrkvPeerSpec,
    ReadPreference, RegionEpoch, ReplMode, StandaloneRuntime, WriteFenceResult,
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

#[cfg(feature = "backend-orkv")]
pub fn orkv_cluster_runtime(cluster: Arc<OrkvNativeCluster>) -> ClusterRuntimePort {
    ClusterRuntimePort::OrkvNativeCluster(cluster)
}

pub fn mode(port: &ClusterRuntimePort) -> ClusterMode {
    match port {
        ClusterRuntimePort::Standalone(_) => ClusterMode::Standalone,
        ClusterRuntimePort::NativeCluster(_) => ClusterMode::NativeCluster,
        #[cfg(feature = "backend-orkv")]
        ClusterRuntimePort::OrkvNativeCluster(c) => {
            if orkv_cluster_view::orkv_cluster_status(c).role == OrkvNodeRole::Standalone {
                ClusterMode::Standalone
            } else {
                ClusterMode::NativeCluster
            }
        }
    }
}

pub fn is_standalone(port: &ClusterRuntimePort) -> bool {
    mode(port) == ClusterMode::Standalone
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
    pref: ReadPreference,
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
        #[cfg(feature = "backend-orkv")]
        ClusterRuntimePort::OrkvNativeCluster(c) => {
            orkv_cluster_view::orkv_cluster_route_read(c, key, pref)
        }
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
        #[cfg(feature = "backend-orkv")]
        ClusterRuntimePort::OrkvNativeCluster(c) => {
            orkv_cluster_view::orkv_cluster_check_write_fence(c, key, expected_epoch)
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
        #[cfg(feature = "backend-orkv")]
        ClusterRuntimePort::OrkvNativeCluster(c) => {
            orkv_cluster_view::orkv_cluster_current_epoch(c)
        }
    }
}

pub fn set_native_ready(port: &ClusterRuntimePort, ready: bool) {
    match port {
        ClusterRuntimePort::NativeCluster(state) => {
            state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ready = ready;
        }
        #[cfg(feature = "backend-orkv")]
        ClusterRuntimePort::OrkvNativeCluster(c) => {
            c.ready.store(ready, std::sync::atomic::Ordering::Release);
        }
        ClusterRuntimePort::Standalone(_) => {}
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
        #[cfg(feature = "backend-orkv")]
        ClusterRuntimePort::OrkvNativeCluster(c) => {
            orkv_cluster_view::orkv_cluster_topology_snapshot(c)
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
        #[cfg(feature = "backend-orkv")]
        ClusterRuntimePort::OrkvNativeCluster(c) => {
            orkv_cluster_view::orkv_cluster_health_readiness(c)
        }
    }
}
