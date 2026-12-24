//! Data types for [`super::ClusterRuntimePort`] aligned 1:1 with `orkv-cluster` (02-3 / 06-2).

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

impl ReadPreference {
    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "follower" | "follower_ok" | "prefer_replica" | "replica" => Self::FollowerOk,
            "learner" | "analytical" | "analytical_learner" => Self::AnalyticalLearner,
            _ => Self::Leader,
        }
    }
}

/// Replication durability policy mapped 1:1 onto `orkv_cluster::ReplicationPolicy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplMode {
    #[default]
    LocalBypass,
    AsyncReplica,
    SemiSyncQuorumMem,
    SyncQuorumDisk,
}

impl ReplMode {
    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "async" | "async_replica" => Self::AsyncReplica,
            "semi_sync" | "semi_sync_quorum_mem" | "quorum_mem" => Self::SemiSyncQuorumMem,
            "sync" | "sync_quorum_disk" | "quorum_disk" => Self::SyncQuorumDisk,
            _ => Self::LocalBypass,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalBypass => "local_bypass",
            Self::AsyncReplica => "async_replica",
            Self::SemiSyncQuorumMem => "semi_sync_quorum_mem",
            Self::SyncQuorumDisk => "sync_quorum_disk",
        }
    }
}

/// Current node role in an `OrkvNativeCluster` replication group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrkvNodeRole {
    #[default]
    Standalone,
    Leader,
    Follower,
    Learner,
}

impl OrkvNodeRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Leader => "leader",
            Self::Follower => "follower",
            Self::Learner => "learner",
        }
    }

    pub fn metric_code(self) -> f64 {
        match self {
            Self::Standalone => 0.0,
            Self::Leader => 1.0,
            Self::Follower => 2.0,
            Self::Learner => 3.0,
        }
    }
}

/// Peer descriptor for `orkv-cluster` Region membership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrkvPeerSpec {
    pub node_id: u64,
    /// Replication TCP address (`FollowerServer` / `AnalyticalLearner` bind).
    pub repl_addr: String,
    /// Client/protocol advertise address (e.g. RESP or Hrana hint).
    pub client_addr: String,
    pub is_learner: bool,
}

impl OrkvPeerSpec {
    /// Parse `"<node_id>@<repl_addr>[|<client_addr>][@learner]"` peer specs.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (body, is_learner) = match trimmed.strip_suffix("@learner") {
            Some(rest) => (rest, true),
            None => (trimmed, false),
        };
        let (id_str, addr_part) = body.split_once('@')?;
        let node_id = id_str.trim().parse::<u64>().ok()?;
        let (repl_addr, client_addr) = match addr_part.split_once('|') {
            Some((r, c)) => (r.trim().to_string(), c.trim().to_string()),
            None => {
                let r = addr_part.trim().to_string();
                (r.clone(), r)
            }
        };
        if repl_addr.is_empty() {
            return None;
        }
        Some(Self {
            node_id,
            repl_addr,
            client_addr,
            is_learner,
        })
    }
}

/// Configuration for `OrkvNativeCluster` (`06-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrkvClusterConfig {
    pub node_id: u64,
    pub cluster_id: u64,
    pub repl_bind: String,
    pub advertise_addr: String,
    pub repl_mode: ReplMode,
    pub region_peers: Vec<OrkvPeerSpec>,
    pub read_preference: ReadPreference,
    pub io_rate_limit_mbps: u64,
    pub lease_ms: u64,
    pub heartbeat_timeout_ms: u64,
    pub ack_timeout_ms: u64,
    pub initial_leader_id: Option<u64>,
    /// Number of initial uniform key-range Regions (`1..=1024`, default `1`).
    pub region_count: u16,
    /// Enable LZ4 wire compression on `PeerTransportPool` WAL replication (`11-2`).
    pub repl_compression_lz4: bool,
    /// Attach 128B-aligned lock-free `FlatLeaseTable` mirror to `LeaderLease` & `EpochFence`.
    pub flat_lease_enabled: bool,
    /// Persistent TCP lanes per remote peer in `PeerTransportPool` (`1..=4`, default `2`).
    pub transport_lanes_per_peer: usize,
}

impl Default for OrkvClusterConfig {
    fn default() -> Self {
        Self {
            node_id: 1,
            cluster_id: 1,
            repl_bind: String::new(),
            advertise_addr: "127.0.0.1:6379".to_string(),
            repl_mode: ReplMode::SemiSyncQuorumMem,
            region_peers: Vec::new(),
            read_preference: ReadPreference::Leader,
            io_rate_limit_mbps: 0,
            lease_ms: 1_500,
            heartbeat_timeout_ms: 1_000,
            ack_timeout_ms: 2_000,
            initial_leader_id: Some(1),
            region_count: 1,
            repl_compression_lz4: true,
            flat_lease_enabled: true,
            transport_lanes_per_peer: 2,
        }
    }
}

/// Live status snapshot exposed by `/admin/cluster/status` & `/readyz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrkvClusterStatus {
    pub node_id: u64,
    pub role: OrkvNodeRole,
    pub repl_mode: ReplMode,
    pub repl_addr: String,
    pub advertise_addr: String,
    pub epoch: RegionEpoch,
    pub leader_hint: Option<String>,
    pub lease_valid: bool,
    pub region_count: usize,
    pub applied_lsn: u64,
    pub mem_lsn: u64,
    pub disk_lsn: u64,
    pub max_peer_lag: u64,
    pub fenced_rejects: u64,
    pub flat_lease_enabled: bool,
    pub lease_clock_mode: String,
    pub transport_lanes: usize,
    pub repl_raw_bytes: u64,
    pub repl_wire_bytes: u64,
    pub lz4_enabled: bool,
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

/// In-memory Key-Range Region cluster state (used for backend-agnostic contract tests).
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
    #[cfg(feature = "backend-orkv")]
    OrkvNativeCluster(Arc<super::orkv_cluster::OrkvNativeCluster>),
}
