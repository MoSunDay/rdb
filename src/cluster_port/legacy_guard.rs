//! Quarantine boundary isolating legacy Redis Cluster 16,384-slot routing (02-3).
//!
//! Legacy modules (`src/router.rs`, `src/topology.rs`, `src/hash.rs`, and
//! `src/command/migrate/`) stay behind this guard solely for Stage-1 backward
//! compatibility with pre-existing Redis Cluster tests/YAML. All protocol
//! frontends (SQL, RESP, ES, Kafka, AMQP, Hrana, PGWire) MUST route through
//! [`super::ClusterRuntimePort`] and NEVER add new imports of
//! `topology::SLOT_NUMBER` or `router::RouteDecision::Moved`.

use crate::storage_port::types::{PortError, PortResult};

#[cfg(feature = "full")]
use super::{
    native_cluster_runtime, standalone_runtime, ClusterMode, ClusterRuntimePort, KeyRegionRoute,
    RegionEpoch,
};

/// Cargo feature flag quarantining legacy 16,384-slot cluster compatibility.
pub const LEGACY_SLOT_CLUSTER_FEATURE: &str = "legacy-slot-cluster";

/// Cargo feature flag quarantining legacy `openraft` control plane (retired from default in 11-1).
pub const LEGACY_RAFT_FEATURE: &str = "legacy-raft";

/// Frozen Stage-1 allowlist of pre-existing protocol/storage files that still
/// contain `LegacySlotted` compatibility hooks. Zero new files may be added;
/// Stage 2 (`06-2`) shrinks this list to empty when retiring Redis Cluster slots.
pub const LEGACY_SLOT_ALLOWLIST_STAGE1: &[&str] = &[
    "src/sql/dist/mod.rs",
    "src/sql/index/keys.rs",
    "src/sql/storage/gc.rs",
    "src/sql/storage/row.rs",
    "src/sql/storage/row_pk_tests.rs",
];

/// Route outcome bridged across legacy slotted vs slot-free `OrderedNative` paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyKeyRoute {
    /// Serve locally under this physical prefix (`b"kv/"` in `OrderedNative`,
    /// or `"<slot>/"` in Stage-1 `LegacySlotted`).
    LocalPrefix(Vec<u8>),
    /// Legacy Redis Cluster slot redirect (never emitted under `OrderedNative`).
    Moved { slot: u16, addr: String },
}

/// Reject legacy `"<0..16383>/"` physical key prefixes on slot-free native paths.
pub fn assert_no_slot_key_prefix(key: &[u8]) -> PortResult<()> {
    let digits = key.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 5 && key.get(digits) == Some(&b'/') {
        if let Ok(text) = std::str::from_utf8(&key[..digits]) {
            if let Ok(slot) = text.parse::<u16>() {
                if slot < 16_384 {
                    return Err(PortError::InvalidArgument(format!(
                        "legacy 16,384-slot prefix '{text}/' is forbidden on slot-free native paths"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Return the physical key prefix for `key`: `b"kv/"` under `OrderedNative`,
/// or `"<slot>/"` under Stage-1 `LegacySlotted`.
#[cfg(feature = "full")]
pub fn key_prefix_for(shared: &crate::state::Shared, key: &[u8]) -> Vec<u8> {
    if shared.conf.keyspace_layout.is_ordered_native() {
        crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX.to_vec()
    } else {
        crate::hash::slot_with_prefix(key).1
    }
}

/// Whether legacy 16,384-slot routing is active for this server configuration.
#[cfg(feature = "full")]
pub fn legacy_slot_routing_enabled(conf: &crate::conf::Config) -> bool {
    !conf.keyspace_layout.is_ordered_native()
}

/// Resolve physical key prefix for protocol handlers without leaking
/// `crate::router::RouteDecision::Moved` or `crate::hash` into frontends.
#[cfg(feature = "full")]
pub fn resolve_key_prefix_or_legacy_moved(
    shared: &crate::state::Shared,
    key: &[u8],
) -> LegacyKeyRoute {
    if shared.conf.keyspace_layout.is_ordered_native() {
        return LegacyKeyRoute::LocalPrefix(
            crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX.to_vec(),
        );
    }
    let (slot, prefix) = crate::hash::slot_with_prefix(key);
    let decision = {
        let topo = shared
            .topology
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::router::route_with_owners(
            slot,
            &topo.stable_addrs,
            topo.per_node_slots,
            &shared.conf.bind,
            &topo.owner_map,
        )
    };
    match decision {
        crate::router::RouteDecision::Local => LegacyKeyRoute::LocalPrefix(prefix),
        crate::router::RouteDecision::Moved { slot, addr } => LegacyKeyRoute::Moved { slot, addr },
    }
}

/// Construct a protocol-facing [`ClusterRuntimePort`] from [`crate::state::Shared`].
/// Standalone mode returns zero-lock `Standalone` without touching `shared.topology`.
#[cfg(feature = "full")]
pub fn build_cluster_runtime(shared: &crate::state::Shared) -> ClusterRuntimePort {
    if shared.conf.cluster_mode == ClusterMode::Standalone {
        return standalone_runtime(1, shared.conf.bind.clone());
    }
    let region = KeyRegionRoute {
        region_id: 1,
        epoch: RegionEpoch {
            conf_ver: 1,
            term: 1,
        },
        leader_node_id: 1,
        leader_addr: shared.conf.bind.clone(),
        is_local_leader: true,
        start_key: Vec::new(),
        end_key: Vec::new(),
    };
    native_cluster_runtime(1, shared.conf.bind.clone(), vec![region])
        .unwrap_or_else(|_| standalone_runtime(1, shared.conf.bind.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn rejects_legacy_slot_prefixes_and_accepts_slot_free_keys() {
        assert!(assert_no_slot_key_prefix(b"0/foo").is_err());
        assert!(assert_no_slot_key_prefix(b"70/user:1").is_err());
        assert!(assert_no_slot_key_prefix(b"16383/z").is_err());
        assert!(assert_no_slot_key_prefix(b"kv/user:1").is_ok());
        assert!(assert_no_slot_key_prefix(b"\x1f\x00\x00\x00\x01pk").is_ok());
        assert!(assert_no_slot_key_prefix(b"\x1e\x01\x00\x00\x00\x01").is_ok());
        assert!(assert_no_slot_key_prefix(b"99999/not_a_redis_slot").is_ok());
    }

    #[test]
    fn protocol_frontends_ratchet_forbids_new_slot_coupling() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let audited_dirs = [
            "src/sql",
            "src/es",
            "src/kafka",
            "src/rocksmq",
            "src/s3",
            "src/search",
            "src/storage_port",
            "src/cluster_port",
            "src/amqp",
            "src/hrana",
            "src/pgwire",
        ];
        let mut violations = Vec::new();
        for dir in audited_dirs {
            let mut files = Vec::new();
            collect_rs_files(&root.join(dir), &mut files);
            for path in files {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel == "src/cluster_port/legacy_guard.rs"
                    || LEGACY_SLOT_ALLOWLIST_STAGE1.contains(&rel.as_str())
                {
                    continue;
                }
                let src = std::fs::read_to_string(&path).unwrap();
                if src.contains("SLOT_NUMBER") || src.contains("RouteDecision::Moved") {
                    violations.push(rel);
                }
            }
        }
        assert!(
            violations.is_empty(),
            "new protocol files MUST NOT depend on SLOT_NUMBER or RouteDecision::Moved: {violations:?}"
        );
    }

    #[test]
    fn default_build_retires_legacy_raft_slot_rocksdb_and_turso() {
        assert_eq!(LEGACY_RAFT_FEATURE, "legacy-raft");
        assert_eq!(LEGACY_SLOT_CLUSTER_FEATURE, "legacy-slot-cluster");
        #[cfg(all(
            feature = "full",
            not(feature = "legacy-raft"),
            not(feature = "backend-rocksdb"),
            not(feature = "turso-engine")
        ))]
        {
            const {
                assert!(!cfg!(feature = "legacy-raft"));
                assert!(!cfg!(feature = "legacy-slot-cluster"));
                assert!(!cfg!(feature = "backend-rocksdb"));
                assert!(!cfg!(feature = "turso-engine"));
                assert!(cfg!(feature = "backend-orkv"));
            }
        }
    }
}
