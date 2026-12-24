//! Production `ClusterRuntimePort::OrkvNativeCluster` backed directly by
//! `orkv-cluster` (`RegionRouter`, `EpochFence`, `LeaderReplicator`,
//! `FollowerServer`, `LeaderLease`, `AnalyticalLearner`, `FailoverCoordinator`,
//! and Single-WAL `EngineMode::Standalone`/`EngineMode::Clustered`, 06-2).

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use orkv_cluster::{
    dispatch_write_batch, follower_addr, follower_stop, learner_stop, lease_renew,
    lease_revoke_term, new_failover_coordinator, new_leader_lease, open_local_control_plane,
    replicator_as_hook, replicator_stop, router_route_key_arc, start_analytical_learner,
    start_follower_server, AnalyticalLearner, ControlPlane, DispatchMetrics, EngineMode,
    EpochFence, FailoverCoordinator, FlatLeaseTable, FollowerServer, LeaderLease, LeaderReplicator,
    LocalControlPlane, PeerTransportPool, RegionEpoch as OrkvEpoch, RegionRouter, ReplicateOutcome,
    ReplicationPolicy,
};
use orkv_core::OrkvError;
use orkv_lsm::{LsmEngine, LsmWriteBatch};

use crate::storage_port::orkv_adapter::map_orkv_err;
use crate::storage_port::types::{PortError, PortResult};
use crate::store::orkv_store::WriteDispatchFn;

use super::orkv_cluster_view::{
    default_learner_schema, orkv_cluster_current_epoch, peer_specs_to_orkv, primary_leader_hint,
};
use super::orkv_v5_wiring::{
    attach_flat_lease_table, build_initial_regions, create_transport_pool, start_pooled_replicator,
    stop_transport_pool,
};
use super::types::{OrkvClusterConfig, OrkvNodeRole, OrkvPeerSpec, RegionEpoch, ReplMode};

pub(crate) const DEFAULT_REGION_ID: u64 = 1;

/// Live `orkv-cluster` native runtime attached to one `rdb` node.
/// Plain data carrier — all behavior lives in pure free functions.
pub struct OrkvNativeCluster {
    pub config: OrkvClusterConfig,
    pub lsm: Arc<LsmEngine>,
    pub control_plane: Arc<LocalControlPlane>,
    pub router: Arc<RegionRouter>,
    pub fence: Arc<EpochFence>,
    pub lease: Arc<LeaderLease>,
    pub failover: Arc<FailoverCoordinator>,
    pub dispatch_metrics: Arc<DispatchMetrics>,
    pub transport_pool: Arc<PeerTransportPool>,
    pub flat_lease: Option<Arc<FlatLeaseTable>>,
    pub(crate) lz4_enabled: AtomicBool,
    pub(crate) client_addrs: RwLock<HashMap<u64, String>>,
    pub(crate) sql_rpc_addrs: RwLock<HashMap<String, String>>,
    pub(crate) follower: RwLock<Option<Arc<FollowerServer>>>,
    pub(crate) learner: RwLock<Option<Arc<AnalyticalLearner>>>,
    pub(crate) replicator: RwLock<Option<Arc<LeaderReplicator>>>,
    pub(crate) engine_mode: RwLock<Arc<EngineMode>>,
    pub(crate) role: RwLock<OrkvNodeRole>,
    pub(crate) repl_addr: RwLock<String>,
    pub(crate) ready: AtomicBool,
}

impl fmt::Debug for OrkvNativeCluster {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrkvNativeCluster")
            .field("node_id", &self.config.node_id)
            .field("role", &current_role(self))
            .field("repl_mode", &self.config.repl_mode)
            .finish()
    }
}

pub(crate) fn to_orkv_policy(mode: ReplMode) -> ReplicationPolicy {
    match mode {
        ReplMode::LocalBypass => ReplicationPolicy::LocalBypass,
        ReplMode::AsyncReplica => ReplicationPolicy::AsyncReplica,
        ReplMode::SemiSyncQuorumMem => ReplicationPolicy::SemiSyncQuorumMem,
        ReplMode::SyncQuorumDisk => ReplicationPolicy::SyncQuorumDisk,
    }
}

pub(crate) fn from_orkv_epoch(ep: OrkvEpoch) -> RegionEpoch {
    RegionEpoch {
        conf_ver: ep.conf_ver,
        term: ep.term,
    }
}
pub(crate) fn to_orkv_epoch(ep: RegionEpoch) -> OrkvEpoch {
    OrkvEpoch {
        term: ep.term,
        conf_ver: ep.conf_ver,
    }
}
pub(crate) fn map_cluster_err(err: OrkvError) -> PortError {
    map_orkv_err(err)
}
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn current_role(c: &OrkvNativeCluster) -> OrkvNodeRole {
    *c.role
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Bootstrap an [`OrkvNativeCluster`] runtime atop `lsm` (zero 16,384 Redis slots).
pub fn open_orkv_native_cluster(
    lsm: Arc<LsmEngine>,
    cfg: OrkvClusterConfig,
    htap_dir: Option<&Path>,
) -> PortResult<Arc<OrkvNativeCluster>> {
    let mut all_specs = cfg.region_peers.clone();
    let self_is_learner = all_specs
        .iter()
        .find(|p| p.node_id == cfg.node_id)
        .is_some_and(|p| p.is_learner);
    if !all_specs.iter().any(|p| p.node_id == cfg.node_id) {
        all_specs.push(OrkvPeerSpec {
            node_id: cfg.node_id,
            repl_addr: cfg.repl_bind.clone(),
            client_addr: cfg.advertise_addr.clone(),
            is_learner: false,
        });
    }
    let mut client_map = HashMap::new();
    for p in &all_specs {
        client_map.insert(p.node_id, p.client_addr.clone());
    }
    let (voters, learners) = peer_specs_to_orkv(&all_specs);
    let init_leader = cfg
        .initial_leader_id
        .or_else(|| voters.first().map(|p| p.node_id));
    let init_regions = build_initial_regions(&cfg, &voters, &learners, init_leader)?;
    let cp = Arc::new(
        open_local_control_plane(Arc::clone(&lsm), init_regions.clone())
            .map_err(map_cluster_err)?,
    );
    let router = Arc::clone(&cp.router);
    let fence = Arc::clone(&cp.fence);
    let lease = Arc::new(new_leader_lease(
        DEFAULT_REGION_ID,
        Duration::from_millis(cfg.lease_ms.max(200)),
    ));
    let is_local_bypass_pre = cfg.repl_mode == ReplMode::LocalBypass || voters.len() <= 1;
    let flat_lease = (!is_local_bypass_pre && cfg.flat_lease_enabled)
        .then(|| attach_flat_lease_table(&init_regions, &lease, &fence));
    let transport_pool = create_transport_pool(&cfg);
    let failover = Arc::new(new_failover_coordinator(
        &voters,
        cfg.heartbeat_timeout_ms.max(200),
        1024,
        now_ms(),
    ));

    let mut follower_slot = None;
    let mut learner_slot = None;
    let mut bound_repl_addr = cfg.repl_bind.clone();
    if !cfg.repl_bind.is_empty() && cfg.repl_mode != ReplMode::LocalBypass {
        if self_is_learner {
            let dir = htap_dir.map(Path::to_path_buf).unwrap_or_else(|| {
                std::env::temp_dir().join(format!("rdb_learner_{}", cfg.node_id))
            });
            let al = start_analytical_learner(
                cfg.node_id,
                &cfg.repl_bind,
                Arc::clone(&lsm),
                Arc::clone(&fence),
                &dir,
                default_learner_schema(),
            )
            .map_err(map_cluster_err)?;
            bound_repl_addr = follower_addr(&al.follower);
            learner_slot = Some(Arc::new(al));
        } else {
            let srv = start_follower_server(
                cfg.node_id,
                &cfg.repl_bind,
                Arc::clone(&lsm),
                Arc::clone(&fence),
            )
            .map_err(map_cluster_err)?;
            bound_repl_addr = follower_addr(&srv);
            follower_slot = Some(Arc::new(srv));
        }
    }

    let is_local_bypass = cfg.repl_mode == ReplMode::LocalBypass || voters.len() <= 1;
    let (role, replicator_slot, engine_mode) = if is_local_bypass && !self_is_learner {
        lease_renew(&lease, 1, None);
        (
            OrkvNodeRole::Standalone,
            None,
            Arc::new(EngineMode::Standalone),
        )
    } else if self_is_learner {
        (
            OrkvNodeRole::Learner,
            None,
            Arc::new(EngineMode::Standalone),
        )
    } else if init_leader == Some(cfg.node_id) {
        let ep = cp
            .get_region(DEFAULT_REGION_ID)
            .map(|m| m.epoch)
            .unwrap_or(OrkvEpoch {
                term: 1,
                conf_ver: 1,
            });
        let mut repl_peers = voters;
        repl_peers.extend(learners);
        let repl = start_pooled_replicator(
            DEFAULT_REGION_ID,
            cfg.node_id,
            ep,
            repl_peers,
            Arc::clone(&lsm),
            Arc::clone(&fence),
            Arc::clone(&lease),
            Duration::from_millis(cfg.ack_timeout_ms.max(250)),
            Arc::clone(&transport_pool),
        )?;
        lease_renew(&lease, ep.term, None);
        let hook = replicator_as_hook(Arc::clone(&repl));
        let mode = Arc::new(EngineMode::Clustered {
            router: Arc::clone(&router),
            fence: Arc::clone(&fence),
            hook,
        });
        (OrkvNodeRole::Leader, Some(repl), mode)
    } else {
        (
            OrkvNodeRole::Follower,
            None,
            Arc::new(EngineMode::Standalone),
        )
    };

    let lz4_init = cfg.repl_compression_lz4;
    Ok(Arc::new(OrkvNativeCluster {
        config: cfg,
        lsm,
        control_plane: cp,
        router,
        fence,
        lease,
        failover,
        dispatch_metrics: Arc::new(DispatchMetrics::default()),
        transport_pool,
        flat_lease,
        lz4_enabled: AtomicBool::new(lz4_init),
        client_addrs: RwLock::new(client_map),
        sql_rpc_addrs: RwLock::new(HashMap::new()),
        follower: RwLock::new(follower_slot),
        learner: RwLock::new(learner_slot),
        replicator: RwLock::new(replicator_slot),
        engine_mode: RwLock::new(engine_mode),
        role: RwLock::new(role),
        repl_addr: RwLock::new(bound_repl_addr),
        ready: AtomicBool::new(true),
    }))
}

/// Gracefully stop replicator, follower, and analytical learner workers.
pub fn orkv_cluster_close(c: &OrkvNativeCluster) {
    c.ready.store(false, Ordering::Release);
    if let Some(r) = c
        .replicator
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        replicator_stop(&r);
    }
    stop_transport_pool(&c.transport_pool);
    if let Some(s) = c
        .follower
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        follower_stop(&s);
    }
    if let Some(a) = c
        .learner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        learner_stop(&a);
    }
}

/// Execute one Single-WAL write batch through `orkv_cluster::dispatch_write_batch`.
pub fn orkv_cluster_dispatch_write(
    c: &OrkvNativeCluster,
    batch: LsmWriteBatch,
    routing_key: Option<&[u8]>,
) -> PortResult<(u64, ReplicateOutcome)> {
    let role = current_role(c);
    if matches!(role, OrkvNodeRole::Follower | OrkvNodeRole::Learner) {
        let ep = orkv_cluster_current_epoch(c);
        return Err(PortError::EpochStale {
            current_epoch: ep.term,
            leader_hint: primary_leader_hint(c),
        });
    }
    let mode = Arc::clone(
        &c.engine_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let hint = if matches!(*mode, EngineMode::Clustered { .. }) {
        let region = routing_key
            .and_then(|k| router_route_key_arc(&c.router, k))
            .or_else(|| orkv_cluster::router_get_region_arc(&c.router, DEFAULT_REGION_ID));
        region.map(|m| (m.region_id, m.epoch))
    } else {
        None
    };
    match dispatch_write_batch(
        &mode,
        &c.lsm,
        batch,
        hint,
        routing_key,
        Some(&c.dispatch_metrics),
    ) {
        Ok(res) => Ok(res),
        Err(OrkvError::StaleEpoch {
            expected,
            leader_hint,
            ..
        }) => {
            lease_revoke_term(&c.lease, expected);
            *c.role
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = OrkvNodeRole::Follower;
            Err(PortError::EpochStale {
                current_epoch: expected,
                leader_hint: leader_hint.or_else(|| primary_leader_hint(c)),
            })
        }
        Err(e) => Err(map_cluster_err(e)),
    }
}

/// Build a [`WriteDispatchFn`] suitable for attaching to [`crate::store::orkv_store::OrkvStore`].
pub fn orkv_cluster_make_store_dispatcher(c: Arc<OrkvNativeCluster>) -> WriteDispatchFn {
    Arc::new(move |batch: LsmWriteBatch, key: Option<&[u8]>| {
        orkv_cluster_dispatch_write(&c, batch, key)
            .map(|(seq, _)| seq)
            .map_err(|e| e.to_string())
    })
}

/// Register a peer's SQL 2PC RPC address keyed by its client/RESP address (`11-3`).
pub fn orkv_cluster_register_sql_rpc(
    c: &OrkvNativeCluster,
    client_addr: impl Into<String>,
    sql_rpc_addr: impl Into<String>,
) {
    c.sql_rpc_addrs
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(client_addr.into(), sql_rpc_addr.into());
}

/// Resolve a peer's registered SQL 2PC RPC address by its client/RESP address (`11-3`).
pub fn orkv_cluster_lookup_sql_rpc(c: &OrkvNativeCluster, client_addr: &str) -> Option<String> {
    c.sql_rpc_addrs
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(client_addr)
        .cloned()
}
