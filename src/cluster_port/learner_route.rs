//! HTAP `AnalyticalLearner` routing & vectorized OLAP helpers for
//! [`OrkvNativeCluster`] (`11-3`):
//! - Non-voting learner registration (`register_region_learner`)
//! - Physical `ORCOL02`/`ORCOL03` segment ingestion (`learner_ingest_columnar_segment`)
//! - Isolated AVX2 vectorized aggregation & late-materialization projection
//!   (`learner_query_aggregate`, `learner_query_project`) that never block OLTP Leader writes.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use orkv_cluster::{
    learner_drain, learner_ingest_columnar_segment, learner_peer_info, learner_query_aggregate,
    learner_query_project, learner_stats, learner_stop, register_region_learner,
    replicator_set_epoch, router_replace_all, router_route_key, start_analytical_learner,
    ControlPlane, FollowerStats, PeerInfo, PeerRole,
};
use orkv_columnar::{
    AggQuery, ColValue, GroupAggRow, HtapStats, ProjectQuery, QueryStats, TableSchema,
};
use orkv_io::new_rate_limiter;

use crate::storage_port::types::{PortError, PortResult};

use super::orkv_cluster::{from_orkv_epoch, map_cluster_err, OrkvNativeCluster, DEFAULT_REGION_ID};
use super::orkv_cluster_view::region_to_route;
use super::types::{KeyRegionRoute, OrkvNodeRole, OrkvPeerSpec};

/// Attach (or replace) a dedicated [`orkv_cluster::AnalyticalLearner`] on `c`
/// with a caller-provided columnar [`TableSchema`], returning its `PeerInfo`.
pub fn orkv_cluster_attach_learner(
    c: &OrkvNativeCluster,
    bind_addr: &str,
    htap_dir: &Path,
    schema: TableSchema,
) -> PortResult<PeerInfo> {
    if let Some(old) = c
        .learner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        learner_stop(&old);
    }
    let al = start_analytical_learner(
        c.config.node_id,
        bind_addr,
        Arc::clone(&c.lsm),
        Arc::clone(&c.fence),
        htap_dir,
        schema,
    )
    .map_err(map_cluster_err)?;
    let peer = learner_peer_info(&al);
    *c.repl_addr
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = peer.addr.clone();
    *c.learner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(al));
    *c.role
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = OrkvNodeRole::Learner;
    Ok(peer)
}

/// Register a non-voting `PeerRole::Learner` into `region_id`'s ControlPlane
/// metadata (bumping `conf_ver`) and refresh the node's `RegionRouter`.
pub fn orkv_cluster_register_learner(
    c: &OrkvNativeCluster,
    region_id: u64,
    peer: OrkvPeerSpec,
) -> PortResult<KeyRegionRoute> {
    if peer.node_id == 0 || peer.repl_addr.is_empty() {
        return Err(PortError::InvalidArgument(
            "learner peer requires non-zero node_id and repl_addr".into(),
        ));
    }
    let info = PeerInfo {
        node_id: peer.node_id,
        addr: peer.repl_addr.clone(),
        role: PeerRole::Learner,
    };
    let meta =
        register_region_learner(&*c.control_plane, region_id, info).map_err(map_cluster_err)?;
    c.client_addrs
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(peer.node_id, peer.client_addr);
    let regions = c.control_plane.list_regions().map_err(map_cluster_err)?;
    router_replace_all(&c.router, regions).map_err(map_cluster_err)?;
    if let Some(repl) = c
        .replicator
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        if repl.region_id == meta.region_id {
            replicator_set_epoch(repl, meta.epoch);
        }
    }
    Ok(region_to_route(c, &meta))
}

/// Return the [`PeerInfo`] (`PeerRole::Learner`) of this node's attached learner.
pub fn orkv_cluster_learner_peer_info(c: &OrkvNativeCluster) -> Option<PeerInfo> {
    c.learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|al| learner_peer_info(al))
}

/// Stream-ingest an immutable `ORCOL02`/`ORCOL03` columnar segment file into
/// this node's isolated `AnalyticalLearner` HTAP table (honoring `io_rate_limit_mbps`).
pub fn orkv_cluster_learner_ingest_segment(
    c: &OrkvNativeCluster,
    src_segment: &Path,
) -> PortResult<u64> {
    let al = c
        .learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or_else(|| {
            PortError::InvalidArgument("node has no attached AnalyticalLearner".into())
        })?;
    let limiter = (c.config.io_rate_limit_mbps > 0)
        .then(|| new_rate_limiter(c.config.io_rate_limit_mbps.saturating_mul(1024 * 1024)));
    learner_ingest_columnar_segment(&al, src_segment, limiter.as_ref()).map_err(map_cluster_err)
}

/// Execute an isolated AVX2 vectorized `GROUP BY` / OLAP aggregation directly
/// on this node's `AnalyticalLearner` without blocking OLTP Leader writes.
pub fn orkv_cluster_learner_aggregate(
    c: &OrkvNativeCluster,
    query: &AggQuery,
) -> PortResult<(Vec<GroupAggRow>, QueryStats)> {
    let al = c
        .learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or_else(|| {
            PortError::InvalidArgument("node has no attached AnalyticalLearner".into())
        })?;
    learner_query_aggregate(&al, query).map_err(map_cluster_err)
}

/// Execute an isolated late-materialization projection directly on this node's
/// `AnalyticalLearner`.
pub fn orkv_cluster_learner_project(
    c: &OrkvNativeCluster,
    query: &ProjectQuery,
) -> PortResult<(Vec<Vec<ColValue>>, QueryStats)> {
    let al = c
        .learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or_else(|| {
            PortError::InvalidArgument("node has no attached AnalyticalLearner".into())
        })?;
    learner_query_project(&al, query).map_err(map_cluster_err)
}

/// Return `(FollowerStats, HtapStats)` telemetry for an attached learner node.
pub fn orkv_cluster_learner_htap_stats(
    c: &OrkvNativeCluster,
) -> Option<(FollowerStats, HtapStats)> {
    c.learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|al| learner_stats(al))
}

/// Wait until all async WAL frames already received by the learner are applied.
pub fn orkv_cluster_learner_drain(c: &OrkvNativeCluster, timeout: Duration) -> bool {
    c.learner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_none_or(|al| learner_drain(al, timeout))
}

/// Resolve an analytical read route for `key`: prefers a registered non-voting
/// `PeerRole::Learner` on the owning Region, falling back to the Region's
/// default route if no learner is attached.
pub fn orkv_cluster_route_analytical_read(
    c: &OrkvNativeCluster,
    key: &[u8],
) -> PortResult<KeyRegionRoute> {
    let meta = router_route_key(&c.router, key)
        .or_else(|| c.control_plane.get_region(DEFAULT_REGION_ID).ok())
        .ok_or(PortError::NotFound)?;
    let learner_peer = meta.learners.first().cloned().or_else(|| {
        c.control_plane
            .get_region(DEFAULT_REGION_ID)
            .ok()
            .and_then(|d| d.learners.into_iter().next())
    });
    if let Some(lp) = learner_peer {
        let addr = c
            .client_addrs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&lp.node_id)
            .cloned()
            .unwrap_or_else(|| lp.addr.clone());
        return Ok(KeyRegionRoute {
            region_id: meta.region_id,
            epoch: from_orkv_epoch(meta.epoch),
            leader_node_id: lp.node_id,
            leader_addr: addr,
            is_local_leader: lp.node_id == c.config.node_id,
            start_key: meta.start_key,
            end_key: meta.end_key,
        });
    }
    Ok(region_to_route(c, &meta))
}
