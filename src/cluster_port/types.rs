//! Data types for [`super::ClusterRuntimePort`] aligned 1:1 with `orkv-cluster` (02-3).

use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

/// Deployment runtime mode aligned 1:1 with `orkv_cluster::EngineMode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterMode {
    /// Local bypass: zero network RPCs, zero cluster locks, zero probe overhead.
    #[default]
    Standalone,
    /// Native Key-Range Region cluster mode (`orkv-cluster`).
    NativeCluster,
}

/// Read routing preference for protocol queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadPreference {
    /// Linearizable read on region leader (default for OLTP / SQL / KV).
    #[default]
    Leader,
    /// Bounded-staleness read acceptable from follower replica.
    FollowerOk,
    /// Analytical / columnar scan routed to `orkv-cluster::AnalyticalLearner`.
    AnalyticalLearner,
}

/// Region configuration & leadership epoch (1:1 mirror of `orkv_cluster::RegionEpoch`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RegionEpoch {
    pub conf_ver: u64,
    pub term: u64,
}

/// Key-Range Region route entry covering `[start_key, end_key)` where empty
/// `end_key` denotes `+infinity`. Zero CRC16 / 16,384-slot coupling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRegionRoute {
    pub region_id: u64,
    pub epoch: RegionEpoch,
    pub leader_node_id: u64,
    pub leader_addr: String,
    pub is_local_leader: bool,
    pub start_key: Vec<u8>,
    pub end_key: Vec<u8>,
}

/// Immutable topology view returned to protocol metadata handlers
/// (Kafka `Metadata`, ES `/_nodes`, SQL `SHOW CLUSTER`, `/healthz`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterTopologySnapshot {
    pub mode: ClusterMode,
    pub local_node_id: u64,
    pub local_addr: String,
    pub epoch: RegionEpoch,
    pub regions: Vec<KeyRegionRoute>,
    pub peer_addrs: Vec<String>,
}

/// Liveness and readiness status aligned with `orkv::orkv_healthz` / `orkv_readyz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReadiness {
    pub alive: bool,
    pub ready: bool,
    pub mode: ClusterMode,
    pub epoch: RegionEpoch,
    pub reason: String,
}

/// Epoch-fencing decision mirroring `orkv_cluster::fence_check_write`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteFenceResult {
    Allowed {
        region_id: u64,
        epoch: RegionEpoch,
    },
    StaleEpoch {
        region_id: u64,
        expected: RegionEpoch,
        actual: RegionEpoch,
        leader_hint: Option<String>,
    },
    NotLeader {
        region_id: u64,
        leader_hint: Option<String>,
    },
}

/// Zero-lock, zero-network standalone runtime state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneRuntime {
    pub node_id: u64,
    pub advertise_addr: String,
}

/// Native Key-Range Region cluster state (swapped onto `orkv_cluster::RegionRouter`
/// + `EpochFence` + `LeaderLease` in Stage 2 `06-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRegionState {
    pub local_node_id: u64,
    pub local_addr: String,
    pub regions: Vec<KeyRegionRoute>,
    pub ready: bool,
}

/// Static-dispatch cluster runtime port (zero `dyn` overhead).
#[derive(Clone, Debug)]
pub enum ClusterRuntimePort {
    Standalone(StandaloneRuntime),
    NativeCluster(Arc<RwLock<NativeRegionState>>),
}
