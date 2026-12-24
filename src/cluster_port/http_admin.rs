//! Authenticated HTTP admin endpoints for `OrkvNativeCluster` (`06-2`):
//! - `GET  /admin/cluster/status`
//! - `POST /admin/cluster/promote?term=<t>&conf_ver=<c>&peers=<csv>`
//! - `POST /admin/cluster/step_down?term=<t>&leader_id=<id>&leader_hint=<addr>`
//! - `POST /admin/cluster/fence?region_id=<r>&term=<t>&conf_ver=<c>&leader_hint=<addr>`
//! - `POST /admin/cluster/split?region_id=<r>&split_key=<k>&new_region_id=<n>`
//! - `POST /admin/cluster/migrate?region_id=<r>&dst_dir=<path>&dst_node_id=<id>&dst_repl_addr=<a>`

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use orkv_lsm::{open_lsm, LsmOptions};
use serde_json::json;

use crate::state::{self, Shared};
use crate::store::backup::verify_admin_token;

use super::orkv_cluster::{OrkvNativeCluster, DEFAULT_REGION_ID};
use super::orkv_cluster_ops::{
    orkv_cluster_drain_follower, orkv_cluster_fence_epoch, orkv_cluster_migrate_region,
    orkv_cluster_promote_leader, orkv_cluster_split_region, orkv_cluster_step_down,
};
use super::orkv_cluster_view::orkv_cluster_status;
use super::types::{OrkvPeerSpec, RegionEpoch};

fn err_json(msg: &str) -> String {
    json!({ "ok": false, "error": msg }).to_string()
}

fn require_post_auth(
    method: &str,
    head: &str,
    expected_token: &str,
    params: &HashMap<String, String>,
) -> Result<(), (&'static str, String)> {
    if method != "POST" {
        return Err(("405 Method Not Allowed", err_json("POST required")));
    }
    if !verify_admin_token(head, expected_token, params) {
        return Err(("401 Unauthorized", err_json("unauthorized")));
    }
    Ok(())
}

/// Dispatch `/admin/cluster/*` routes for an active [`OrkvNativeCluster`].
pub fn route_cluster_admin(
    shared: &Arc<Shared>,
    cluster: &Arc<OrkvNativeCluster>,
    path: &str,
    method: &str,
    head: &str,
    expected_token: &str,
    params: &HashMap<String, String>,
) -> Option<(&'static str, String)> {
    match path {
        "/admin/cluster/status" => {
            let st = orkv_cluster_status(cluster);
            let body = serde_json::to_string(&st).unwrap_or_else(|_| "{}".to_string());
            Some(("200 OK", body))
        }
        "/admin/cluster/promote" => Some(handle_promote(
            shared,
            cluster,
            method,
            head,
            expected_token,
            params,
        )),
        "/admin/cluster/step_down" => Some(handle_step_down(
            shared,
            cluster,
            method,
            head,
            expected_token,
            params,
        )),
        "/admin/cluster/fence" => Some(handle_fence(cluster, method, head, expected_token, params)),
        "/admin/cluster/split" => Some(handle_split(cluster, method, head, expected_token, params)),
        "/admin/cluster/migrate" => Some(handle_migrate(
            cluster,
            method,
            head,
            expected_token,
            params,
        )),
        _ => None,
    }
}

fn handle_promote(
    shared: &Arc<Shared>,
    cluster: &Arc<OrkvNativeCluster>,
    method: &str,
    head: &str,
    expected_token: &str,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    if let Err(resp) = require_post_auth(method, head, expected_token, params) {
        return resp;
    }
    let region_id = params
        .get("region_id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_REGION_ID);
    let cur = super::orkv_cluster_view::orkv_cluster_current_epoch(cluster);
    let term = params
        .get("term")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(cur.term + 1);
    let conf_ver = params
        .get("conf_ver")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(cur.conf_ver);
    let peer_override = params.get("peers").map(|raw| {
        raw.split(',')
            .filter_map(OrkvPeerSpec::parse)
            .collect::<Vec<_>>()
    });
    let _ = orkv_cluster_drain_follower(cluster, Duration::from_secs(2));
    match orkv_cluster_promote_leader(
        cluster,
        region_id,
        RegionEpoch { conf_ver, term },
        peer_override,
    ) {
        Ok(ep) => {
            {
                let mut r = shared
                    .raft
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                r.is_leader = true;
                r.leader_addr = shared.conf.bind.clone();
                r.state_label = "Leader".to_string();
            }
            state::hydrate_local_catalog(shared);
            (
                "200 OK",
                json!({
                    "ok": true,
                    "role": "leader",
                    "region_id": region_id,
                    "term": ep.term,
                    "conf_ver": ep.conf_ver
                })
                .to_string(),
            )
        }
        Err(e) => ("500 Internal Server Error", err_json(&e.to_string())),
    }
}

fn handle_step_down(
    shared: &Arc<Shared>,
    cluster: &Arc<OrkvNativeCluster>,
    method: &str,
    head: &str,
    expected_token: &str,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    if let Err(resp) = require_post_auth(method, head, expected_token, params) {
        return resp;
    }
    let region_id = params
        .get("region_id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_REGION_ID);
    let cur = super::orkv_cluster_view::orkv_cluster_current_epoch(cluster);
    let term = params
        .get("term")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(cur.term + 1);
    let conf_ver = params
        .get("conf_ver")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(cur.conf_ver);
    let new_leader_id = params.get("leader_id").and_then(|v| v.parse::<u64>().ok());
    let leader_hint = params.get("leader_hint").cloned();
    match orkv_cluster_step_down(
        cluster,
        region_id,
        RegionEpoch { conf_ver, term },
        new_leader_id,
        leader_hint.clone(),
    ) {
        Ok(()) => {
            {
                let mut r = shared
                    .raft
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                r.is_leader = false;
                if let Some(h) = leader_hint {
                    r.leader_addr = h;
                }
                r.state_label = "Follower".to_string();
            }
            (
                "200 OK",
                json!({ "ok": true, "role": "follower", "term": term }).to_string(),
            )
        }
        Err(e) => ("500 Internal Server Error", err_json(&e.to_string())),
    }
}

fn handle_fence(
    cluster: &Arc<OrkvNativeCluster>,
    method: &str,
    head: &str,
    expected_token: &str,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    if let Err(resp) = require_post_auth(method, head, expected_token, params) {
        return resp;
    }
    let region_id = params
        .get("region_id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_REGION_ID);
    let term = match params.get("term").and_then(|v| v.parse::<u64>().ok()) {
        Some(t) => t,
        None => return ("400 Bad Request", err_json("missing term")),
    };
    let conf_ver = params
        .get("conf_ver")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1);
    let leader_hint = params.get("leader_hint").cloned();
    match orkv_cluster_fence_epoch(
        cluster,
        region_id,
        RegionEpoch { conf_ver, term },
        leader_hint,
    ) {
        Ok(()) => (
            "200 OK",
            json!({ "ok": true, "region_id": region_id, "term": term }).to_string(),
        ),
        Err(e) => ("409 Conflict", err_json(&e.to_string())),
    }
}

fn handle_split(
    cluster: &Arc<OrkvNativeCluster>,
    method: &str,
    head: &str,
    expected_token: &str,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    if let Err(resp) = require_post_auth(method, head, expected_token, params) {
        return resp;
    }
    let region_id = params
        .get("region_id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_REGION_ID);
    let new_region_id = params
        .get("new_region_id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(region_id + 1);
    let split_key = params
        .get("split_key")
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_else(|| b"m".to_vec());
    match orkv_cluster_split_region(cluster, region_id, &split_key, new_region_id) {
        Ok(res) => (
            "200 OK",
            json!({
                "ok": true,
                "left_region_id": res.left.region_id,
                "right_region_id": res.right.region_id,
                "split_slot": res.split_slot,
                "elapsed_micros": res.elapsed_micros
            })
            .to_string(),
        ),
        Err(e) => ("400 Bad Request", err_json(&e.to_string())),
    }
}

fn handle_migrate(
    cluster: &Arc<OrkvNativeCluster>,
    method: &str,
    head: &str,
    expected_token: &str,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    if let Err(resp) = require_post_auth(method, head, expected_token, params) {
        return resp;
    }
    let region_id = params
        .get("region_id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_REGION_ID);
    let dst_dir = match params.get("dst_dir").filter(|s| !s.is_empty()) {
        Some(d) => d.as_str(),
        None => return ("400 Bad Request", err_json("missing dst_dir")),
    };
    let dst_node_id = params
        .get("dst_node_id")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(99);
    let dst_repl_addr = params
        .get("dst_repl_addr")
        .map(String::as_str)
        .unwrap_or("127.0.0.1:0");
    let dst_path = Path::new(dst_dir);
    let staging = dst_path.join("_mig_staging");
    let dst_lsm = match open_lsm(dst_path, LsmOptions::default()) {
        Ok(l) => l,
        Err(e) => return ("500 Internal Server Error", err_json(&e.to_string())),
    };
    match orkv_cluster_migrate_region(
        cluster,
        region_id,
        &dst_lsm,
        dst_node_id,
        dst_repl_addr,
        &staging,
        None,
    ) {
        Ok(st) => (
            "200 OK",
            json!({
                "ok": true,
                "region_id": region_id,
                "sst_files_ingested": st.sst_files_ingested,
                "sst_bytes_transferred": st.sst_bytes_transferred,
                "l1_direct_ingests": st.l1_direct_ingests,
                "delta_batches_replayed": st.delta_batches_replayed,
                "elapsed_ms": st.elapsed_ms
            })
            .to_string(),
        ),
        Err(e) => ("500 Internal Server Error", err_json(&e.to_string())),
    }
}
