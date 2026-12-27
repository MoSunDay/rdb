//! Pure ORkv Native Region Cluster process runner (`06-2`).
//!
//! Launches all 9 protocol frontends + native HTTP control plane (`/healthz`,
//! `/readyz`, `/admin/backup`, `/admin/scrub`, `/admin/cluster/*`) directly
//! over `OrkvNativeCluster` (`Single-WAL` `LeaderReplicator`/`FollowerServer`,
//! `EpochFence`, `LeaderLease`, `AnalyticalLearner`) with ZERO `openraft` and
//! ZERO Redis 16,384-slot `CLUSTER INIT`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rdb::cluster_port::{
    http_admin, open_orkv_native_cluster, orkv_cluster_close, orkv_cluster_make_store_dispatcher,
    orkv_cluster_status, OrkvClusterConfig, OrkvNativeCluster, OrkvNodeRole, OrkvPeerSpec,
    ReadPreference, ReplMode,
};
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, ds, monitor, resp, sql, state, store, topology};

fn build_cluster_cfg(c: &conf::Config) -> OrkvClusterConfig {
    let node_id = if c.orkv_node_id == 0 {
        1
    } else {
        c.orkv_node_id
    };
    let peers: Vec<OrkvPeerSpec> = c
        .region_peers
        .iter()
        .filter_map(|raw| OrkvPeerSpec::parse(raw))
        .collect();
    let repl_mode = if c.repl_mode.is_empty() {
        ReplMode::SemiSyncQuorumMem
    } else {
        ReplMode::parse_str(&c.repl_mode)
    };
    OrkvClusterConfig {
        node_id,
        cluster_id: 1,
        repl_bind: c.orkv_repl_bind.clone(),
        advertise_addr: c.bind.clone(),
        repl_mode,
        region_peers: peers,
        read_preference: ReadPreference::parse_str(&c.read_preference),
        io_rate_limit_mbps: c.io_rate_limit_mbps,
        lease_ms: if c.orkv_lease_ms == 0 {
            1_500
        } else {
            c.orkv_lease_ms
        },
        heartbeat_timeout_ms: 1_000,
        ack_timeout_ms: 2_000,
        initial_leader_id: c.orkv_leader_id,
        region_count: c.orkv_region_count.clamp(1, 1024),
        repl_compression_lz4: !matches!(
            c.orkv_repl_compression.trim().to_ascii_lowercase().as_str(),
            "none" | "off" | "false" | "0"
        ),
        flat_lease_enabled: c.orkv_flat_lease.unwrap_or(true),
        transport_lanes_per_peer: if c.orkv_transport_lanes == 0 {
            2
        } else {
            c.orkv_transport_lanes.clamp(1, 4)
        },
    }
}

/// Boot and run a pure `OrkvNativeCluster` node until SIGTERM/SIGINT.
pub async fn run_native_cluster(mut c: conf::Config, collector: Arc<monitor::Collector>) {
    // Force slot-free OrderedNative layout: zero 16,384 Redis slots.
    c.keyspace_layout = KeyspaceLayout::OrderedNative;
    let st = match crate::boot::open_store_with_backend(&c.store_path, &c.bind, "orkv") {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("[orkv-cluster] open store failed: {e}");
            std::process::exit(1);
        }
    };
    monitor::attach_store(&collector, Arc::clone(&st));

    let lsm = match store::as_orkv_db(&st) {
        Some(db) => Arc::clone(&db.lsm),
        None => {
            eprintln!("[orkv-cluster] store is not backed by writable ORkvDb");
            std::process::exit(1);
        }
    };
    let htap_dir = store::db_path(&st).join("learner_htap");
    let cluster_cfg = build_cluster_cfg(&c);
    let cluster = match open_orkv_native_cluster(lsm, cluster_cfg, Some(Path::new(&htap_dir))) {
        Ok(cl) => cl,
        Err(e) => {
            eprintln!("[orkv-cluster] start native cluster failed: {e}");
            std::process::exit(1);
        }
    };
    match *st {
        store::Store::Orkv(ref orkv_st) => {
            store::orkv_store::attach_write_dispatcher(
                orkv_st,
                orkv_cluster_make_store_dispatcher(Arc::clone(&cluster)),
            );
        }
        #[cfg(feature = "backend-rocksdb")]
        store::Store::LegacyRocks(_) => {}
    }
    state::attach_orkv_cluster(&st, &cluster);
    monitor::attach_cluster(&collector, Arc::clone(&cluster));

    let init_status = orkv_cluster_status(&cluster);
    let is_leader = matches!(
        init_status.role,
        OrkvNodeRole::Leader | OrkvNodeRole::Standalone
    );
    let mut raft_stub = state::stub_raft(&c);
    raft_stub.is_leader = is_leader;
    raft_stub.leader_addr = init_status
        .leader_hint
        .clone()
        .unwrap_or_else(|| c.bind.clone());
    raft_stub.state_label = match init_status.role {
        OrkvNodeRole::Leader | OrkvNodeRole::Standalone => "Leader".to_string(),
        OrkvNodeRole::Follower => "Follower".to_string(),
        OrkvNodeRole::Learner => "Learner".to_string(),
    };
    if !c.sql_rpc_bind.is_empty() {
        rdb::cluster_port::orkv_cluster_register_sql_rpc(&cluster, &c.bind, &c.sql_rpc_bind);
    }
    raft_stub.local_sink = Some(Arc::clone(&st));

    let shared = Arc::new(state::Shared {
        conf: c.clone(),
        mode: state::Mode::Normal,
        store: Arc::clone(&st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(raft_stub)),
        monitor: collector,
        latch: ds::latch::Latch::new(),
        wait_hub: ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
    });
    state::hydrate_local_catalog(&shared);
    crate::boot::spawn_background_sweeps(&shared);

    if !c.http_address.is_empty() {
        spawn_cluster_http_control(
            c.http_address.clone(),
            Arc::clone(&shared),
            Arc::clone(&cluster),
            c.raft_token.clone(),
            c.ip_list.clone(),
        )
        .await;
    }

    let listener = match resp::bind(&c.bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[orkv-cluster] bind {} failed: {e}", c.bind);
            std::process::exit(1);
        }
    };
    crate::boot::fronts::spawn_protocol_fronts(&c, &shared).await;
    eprintln!(
        "[orkv-cluster] node={} role={} repl={} resp={} (slot-free native cluster ready)",
        init_status.node_id,
        init_status.role.as_str(),
        init_status.repl_addr,
        c.bind
    );

    tokio::select! {
        _ = resp::serve(listener, Arc::clone(&shared)) => {}
        _ = crate::boot::shutdown::wait_for_signal() => {}
    }

    match *st {
        store::Store::Orkv(ref orkv_st) => {
            store::orkv_store::detach_write_dispatcher(orkv_st);
        }
        #[cfg(feature = "backend-rocksdb")]
        store::Store::LegacyRocks(_) => {}
    }
    state::detach_orkv_cluster(&st);
    orkv_cluster_close(&cluster);
}

async fn spawn_cluster_http_control(
    addr: String,
    shared: Arc<state::Shared>,
    cluster: Arc<OrkvNativeCluster>,
    token: String,
    allow_ips: Vec<String>,
) {
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[orkv-cluster] listen http {addr} failed: {e}");
            std::process::exit(1);
        }
    };
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            if !rdb::utils::ip_allowed(&allow_ips, peer) {
                continue;
            }
            let sh = Arc::clone(&shared);
            let cl = Arc::clone(&cluster);
            let tok = token.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 8192];
                let n =
                    match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
                        Ok(Ok(n)) if n > 0 => n,
                        _ => return,
                    };
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut parts = head.lines().next().unwrap_or("").split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("/");
                let (path, qs) = target.split_once('?').unwrap_or((target, ""));
                let params_vec = rdb::rpc_util::parse_query(qs);
                let params_map: HashMap<String, String> = params_vec.iter().cloned().collect();
                let (status, body) = if let Some(resp) = http_admin::route_cluster_admin(
                    &sh,
                    &cl,
                    path,
                    method,
                    &head,
                    &tok,
                    &params_map,
                ) {
                    resp
                } else {
                    let cs = orkv_cluster_status(&cl);
                    match path {
                        "/healthz" => {
                            store::backup::route_healthz(true, "orkv", "orkv_native_cluster")
                        }
                        "/readyz" => store::backup::route_readyz(
                            Some(&sh.store),
                            "orkv",
                            "orkv_native_cluster",
                            cs.epoch.term,
                            sql::tx::floor::recover(&sh.store),
                        ),
                        "/admin/backup" => store::backup::route_admin_backup(
                            Some(&sh.store),
                            method,
                            &head,
                            &tok,
                            &params_vec,
                        ),
                        "/admin/scrub" => store::backup::route_admin_scrub(
                            Some(&sh.store),
                            method,
                            &head,
                            &tok,
                            &params_vec,
                        ),
                        _ => ("404 Not Found", "404 page not found\n".to_string()),
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
}
