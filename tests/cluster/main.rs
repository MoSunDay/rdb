//! Control-plane / HA / process-lifecycle / migration e2e tests,
//! aggregated into one crate (tests-reorg 2026-11-10). ha_failover
//! and raft_cluster_e2e stay separate targets: they set
//! RAFT_BOOTSTRAP process-wide.

#[path = "../common/mod.rs"]
mod common;

#[cfg(feature = "legacy-raft")]
#[path = "../backup_surface_common/mod.rs"]
mod backup_surface_common;

#[cfg(feature = "legacy-raft")]
mod asking_restore_e2e;
#[cfg(feature = "legacy-raft")]
mod backup_failover_e2e;
#[cfg(feature = "legacy-raft")]
mod backup_readonly_e2e;
#[cfg(feature = "legacy-raft")]
mod backup_surface_e2e;
#[cfg(feature = "backend-orkv")]
mod ha_orkv_all_protocols_e2e;
#[cfg(feature = "backend-orkv")]
mod ha_orkv_dist_sql_helpers;
#[cfg(feature = "backend-orkv")]
mod ha_orkv_dist_sql_learner_e2e;
#[cfg(feature = "backend-orkv")]
mod ha_orkv_proto_helpers;
#[cfg(feature = "backend-orkv")]
mod ha_orkv_v5_multiregion_e2e;
#[cfg(feature = "legacy-raft")]
mod migrate_e2e;
#[cfg(feature = "legacy-raft")]
mod process_cluster_e2e;
#[cfg(feature = "legacy-raft")]
mod process_failover_e2e;
mod process_metrics_e2e;
mod process_sigterm_e2e;
#[cfg(feature = "legacy-raft")]
mod quorum_durability_e2e;
#[cfg(feature = "legacy-raft")]
mod raft_transport;
mod routing_newcmds_e2e;
mod security_hardening_e2e;
mod extent_full_protocols_e2e;
mod extent_process_chaos_e2e;
#[cfg(feature = "backend-orkv")]
mod ha_extent_multimodel_deep_e2e;
mod standalone_e2e;
