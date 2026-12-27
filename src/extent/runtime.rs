//! Production multi-node Extent Store runtime (`23-3`):
//! bundles `ExtentServerHandle`, `LocalExtentStore`, `ExtentMetaPlane`, `PlacementRegistry`,
//! `S3ClusterBackend`, `KafkaExtentRegistry`, `ExtentSnapshotStore`, background GC + optional
//! cold EC tiering task, and Prometheus `rdb_extent_*` metrics.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;

use dashmap::DashMap;

use crate::amqp::extent_queue::AmqpExtentQueue;
use crate::kafka::extent_log::{open_kafka_extent_partition, KafkaExtentPartition, KafkaExtentRegistry};
use crate::s3::cluster_backend::{new_s3_cluster_backend, S3ClusterBackend};
use crate::storage_port::StoragePort;

use super::erasure::EcScheme;
use super::gc::drain_orphan_gc_queue;
use super::local_store::{open_local_extent_store, LocalExtentStore};
use super::meta_plane::{list_extent_metas, open_meta_plane_for_node, ExtentMetaPlane};
use super::placement::{
    new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo,
};
use super::repl_client::{new_replicated_extent_cluster, ReplicatedExtentCluster};
use super::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use super::snapshot_store::{new_extent_snapshot_store, ExtentSnapshotStore};
use super::tiering::{tier_cold_sealed_extents, TieringPolicy};
use super::types::{ExtentConfig, ExtentError, ExtentResult, ExtentState, SyncMode};

/// Runtime launch configuration for one node's Extent Data Plane.
#[derive(Debug, Clone)]
pub struct ExtentRuntimeConfig {
    pub bind: String,
    pub node_id: u64,
    pub peers: Vec<String>,
    pub ec_scheme: Option<EcScheme>,
    pub gc_interval_ms: u64,
    pub cold_ec_min_bytes: u64,
    pub replication_factor: usize,
}

impl Default for ExtentRuntimeConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:0".to_string(),
            node_id: 1,
            peers: Vec::new(),
            ec_scheme: None,
            gc_interval_ms: 30_000,
            cold_ec_min_bytes: 16 * 1024 * 1024,
            replication_factor: 3,
        }
    }
}

/// Atomic counters exposed on `/metrics` as `rdb_extent_*`.
#[derive(Default)]
pub struct ExtentRuntimeMetrics {
    pub gc_runs: AtomicU64,
    pub gc_extents_reclaimed: AtomicU64,
    pub ec_tier_runs: AtomicU64,
    pub ec_extents_converted: AtomicU64,
    pub ec_bytes_saved: AtomicU64,
}

/// Live handle to a node's integrated Extent Data Plane + background maintenance tasks.
pub struct ExtentRuntime {
    pub local_addr: String,
    pub node_id: u64,
    pub local_store: Arc<LocalExtentStore>,
    pub cluster: Arc<ReplicatedExtentCluster>,
    pub meta: Arc<ExtentMetaPlane>,
    pub placement: Arc<PlacementRegistry>,
    pub s3_backend: Arc<S3ClusterBackend>,
    pub kafka_registry: Arc<KafkaExtentRegistry>,
    pub amqp_queues: DashMap<String, DashMap<String, Arc<AmqpExtentQueue>>>,
    pub snapshot_store: Arc<ExtentSnapshotStore>,
    pub replication_factor: usize,
    pub rt_handle: tokio::runtime::Handle,
    pub metrics: Arc<ExtentRuntimeMetrics>,
    server: Mutex<Option<ExtentServerHandle>>,
    shutdown: Arc<AtomicBool>,
    bg_task: Mutex<Option<JoinHandle<()>>>,
}

/// Parse `--extent-ec-scheme` (`""`/`"none"` -> `None`, `"rs4+2"` -> `Rs4_2`, `"rs6+3"` -> `Rs6_3`).
pub fn parse_ec_scheme(raw: &str) -> Result<Option<EcScheme>, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "none" | "off" => Ok(None),
        "rs4+2" | "rs4_2" | "4+2" => Ok(Some(EcScheme::Rs4_2)),
        "rs6+3" | "rs6_3" | "6+3" => Ok(Some(EcScheme::Rs6_3)),
        other => Err(format!(
            "invalid --extent-ec-scheme '{other}': expected none|rs4+2|rs6+3"
        )),
    }
}

/// Parse one `--extent-peers` entry (`"node_id=host:port[@rack]"` or `"host:port[@rack]"`).
pub fn parse_peer_spec(spec: &str, fallback_id: u64) -> Result<StorageNodeInfo, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty extent peer spec".into());
    }
    let (node_id, rest) = match trimmed.split_once('=') {
        Some((id_s, addr_part)) => {
            let id = id_s
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("invalid peer node_id in '{trimmed}'"))?;
            (id, addr_part.trim())
        }
        None => (fallback_id, trimmed),
    };
    let (addr, rack) = match rest.split_once('@') {
        Some((a, r)) => (a.trim().to_string(), r.trim().to_string()),
        None => (rest.to_string(), format!("rack-{node_id}")),
    };
    if !addr.contains(':') {
        return Err(format!("invalid peer address '{addr}': expected host:port"));
    }
    Ok(StorageNodeInfo {
        node_id,
        addr,
        rack,
        free_bytes: 100 << 30,
        total_bytes: 200 << 30,
        healthy: true,
        last_heartbeat_ms: 1,
    })
}

/// Start one node's Extent Store server, Meta Plane, S3/Kafka/Snapshot bridges & background GC/EC task.
pub async fn start_extent_runtime(
    data_dir: &Path,
    port: Arc<StoragePort>,
    cfg: ExtentRuntimeConfig,
) -> ExtentResult<Arc<ExtentRuntime>> {
    let ext_cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: true,
        ..ExtentConfig::default()
    };
    let local_store = open_local_extent_store(&data_dir.join("extents"), ext_cfg.clone())?;
    let srv = start_extent_server(&cfg.bind, Arc::clone(&local_store), ext_cfg.clone()).await?;
    let local_addr = srv.local_addr.to_string();
    let node_id = cfg.node_id.max(1);
    let meta = open_meta_plane_for_node(port, node_id)?;
    let placement = new_placement_registry();
    upsert_storage_node(
        &placement,
        StorageNodeInfo {
            node_id,
            addr: local_addr.clone(),
            rack: format!("rack-{node_id}"),
            free_bytes: 100 << 30,
            total_bytes: 200 << 30,
            healthy: true,
            last_heartbeat_ms: 1,
        },
    );
    let mut next_fallback = node_id.saturating_add(1);
    for raw_peer in &cfg.peers {
        if raw_peer.trim().is_empty() {
            continue;
        }
        let info = parse_peer_spec(raw_peer, next_fallback).map_err(ExtentError::InvalidArg)?;
        next_fallback = info.node_id.saturating_add(1).max(next_fallback + 1);
        if info.node_id != node_id {
            upsert_storage_node(&placement, info);
        }
    }

    let node_cnt = super::placement::list_storage_nodes(&placement).len().max(1);
    let rf = cfg.replication_factor.max(1).min(node_cnt);
    let cluster = new_replicated_extent_cluster(node_id, Arc::clone(&local_store), ext_cfg);
    let s3_backend = new_s3_cluster_backend(
        Arc::clone(&meta),
        Arc::clone(&cluster),
        Arc::clone(&placement),
        rf,
        1,
    );
    let kafka_registry = Arc::new(KafkaExtentRegistry::default());
    let snapshot_store = new_extent_snapshot_store(
        Arc::clone(&cluster),
        Arc::clone(&meta),
        Arc::clone(&placement),
        rf,
        1,
    );
    let metrics = Arc::new(ExtentRuntimeMetrics::default());
    let shutdown = Arc::new(AtomicBool::new(false));

    let bg_handle = if cfg.gc_interval_ms > 0 {
        let interval = Duration::from_millis(cfg.gc_interval_ms.max(50));
        let sh = Arc::clone(&shutdown);
        let m_c = Arc::clone(&meta);
        let cl_c = Arc::clone(&cluster);
        let pl_c = Arc::clone(&placement);
        let met_c = Arc::clone(&metrics);
        let ec_scheme = cfg.ec_scheme;
        let min_cold = cfg.cold_ec_min_bytes;
        Some(tokio::spawn(async move {
            while !sh.load(Ordering::Acquire) {
                tokio::time::sleep(interval).await;
                if sh.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(gc) = drain_orphan_gc_queue(&m_c, &cl_c).await {
                    met_c.gc_runs.fetch_add(1, Ordering::Relaxed);
                    met_c.gc_extents_reclaimed.fetch_add(gc.extents_reclaimed as u64, Ordering::Relaxed);
                }
                if let Some(scheme) = ec_scheme {
                    let pol = TieringPolicy { scheme, min_cold_bytes: min_cold, ..TieringPolicy::default() };
                    if let Ok(tr) = tier_cold_sealed_extents(&cl_c, &m_c, &pl_c, pol).await {
                        met_c.ec_tier_runs.fetch_add(1, Ordering::Relaxed);
                        met_c.ec_extents_converted.fetch_add(tr.converted_extents as u64, Ordering::Relaxed);
                        let saved = tr.physical_bytes_before.saturating_sub(tr.physical_bytes_after);
                        met_c.ec_bytes_saved.fetch_add(saved, Ordering::Relaxed);
                    }
                }
            }
        }))
    } else {
        None
    };

    Ok(Arc::new(ExtentRuntime {
        local_addr,
        node_id,
        local_store,
        cluster,
        meta,
        placement,
        s3_backend,
        kafka_registry,
        amqp_queues: DashMap::new(),
        snapshot_store,
        replication_factor: rf,
        rt_handle: tokio::runtime::Handle::current(),
        metrics,
        server: Mutex::new(Some(srv)),
        shutdown,
        bg_task: Mutex::new(bg_handle),
    }))
}

/// Gracefully stop the Extent background maintenance loop and RPC server.
pub fn stop_extent_runtime(rt: &ExtentRuntime) {
    rt.shutdown.store(true, Ordering::Release);
    if let Some(h) = rt.bg_task.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        h.abort();
    }
    if let Some(srv) = rt.server.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        stop_extent_server(&srv);
    }
}

/// Render Prometheus text exposition (`rdb_extent_*`) for `/metrics`.
pub fn extent_prometheus_metrics(rt: &ExtentRuntime) -> String {
    let (mut open, mut sealed, mut deleting, mut ec_cnt, mut live_b, mut dead_b) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    if let Ok(all) = list_extent_metas(&rt.meta) {
        for em in all {
            match em.state {
                ExtentState::Open => open += 1,
                ExtentState::Sealed => sealed += 1,
                ExtentState::Deleting => deleting += 1,
            }
            if em.ec_stripe.is_some() {
                ec_cnt += 1;
            }
            live_b = live_b.saturating_add(em.live_bytes);
            dead_b = dead_b.saturating_add(em.dead_bytes);
        }
    }
    format!(
        "# HELP rdb_extent_total Count of Extent segments by state\n\
         # TYPE rdb_extent_total gauge\n\
         rdb_extent_total{{state=\"open\"}} {open}\n\
         rdb_extent_total{{state=\"sealed\"}} {sealed}\n\
         rdb_extent_total{{state=\"deleting\"}} {deleting}\n\
         # HELP rdb_extent_ec_striped_total Cold sealed extents encoded with Reed-Solomon EC\n\
         # TYPE rdb_extent_ec_striped_total gauge\n\
         rdb_extent_ec_striped_total {ec_cnt}\n\
         # HELP rdb_extent_live_bytes Total live payload bytes tracked in Extent Meta Plane\n\
         # TYPE rdb_extent_live_bytes gauge\n\
         rdb_extent_live_bytes {live_b}\n\
         # HELP rdb_extent_dead_bytes Total dead payload bytes awaiting GC compaction\n\
         # TYPE rdb_extent_dead_bytes gauge\n\
         rdb_extent_dead_bytes {dead_b}\n\
         # HELP rdb_extent_gc_runs_total Background Extent orphan GC sweep iterations\n\
         # TYPE rdb_extent_gc_runs_total counter\n\
         rdb_extent_gc_runs_total {}\n\
         # HELP rdb_extent_gc_reclaimed_total Extents physically unlinked by GC\n\
         # TYPE rdb_extent_gc_reclaimed_total counter\n\
         rdb_extent_gc_reclaimed_total {}\n\
         # HELP rdb_extent_ec_converted_total Cold sealed extents converted to EC\n\
         # TYPE rdb_extent_ec_converted_total counter\n\
         rdb_extent_ec_converted_total {}\n\
         # HELP rdb_extent_ec_bytes_saved_total Physical bytes saved by cold EC tiering\n\
         # TYPE rdb_extent_ec_bytes_saved_total counter\n\
         rdb_extent_ec_bytes_saved_total {}\n",
        rt.metrics.gc_runs.load(Ordering::Relaxed),
        rt.metrics.gc_extents_reclaimed.load(Ordering::Relaxed),
        rt.metrics.ec_extents_converted.load(Ordering::Relaxed),
        rt.metrics.ec_bytes_saved.load(Ordering::Relaxed),
    )
}


/// Run an async Extent operation safely from either a Tokio worker thread (`block_in_place`)
/// or an external OS thread (e.g., `AmqpFastStore` leader loop) (`26-2`).
pub fn run_extent_sync<F, T>(rt: &ExtentRuntime, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::block_in_place(|| rt.rt_handle.block_on(fut))
    } else {
        rt.rt_handle.block_on(fut)
    }
}

/// Lazily open & cache one Kafka partition backed by `ExtentRuntime` (`26-2`).
pub fn get_or_open_kafka_partition(
    rt: &ExtentRuntime,
    topic: &str,
    partition: u32,
) -> ExtentResult<Arc<KafkaExtentPartition>> {
    if let Some(hit) = rt.kafka_registry.get(topic, partition) {
        return Ok(hit);
    }
    let opened = open_kafka_extent_partition(
        topic.to_string(),
        partition,
        Arc::clone(&rt.cluster),
        Arc::clone(&rt.meta),
        Arc::clone(&rt.placement),
        rt.replication_factor,
        1,
        rt.cluster.cfg.segment_max_bytes,
    )?;
    rt.kafka_registry.register(Arc::clone(&opened));
    Ok(rt.kafka_registry.get(topic, partition).unwrap_or(opened))
}
