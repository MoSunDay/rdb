//! Process entry (Rust port of Go `cmd/rdb/main.go` + `server.NewRDB`):
//! runtime setup, CLI/config loading, Raft control plane, backup listener,
//! protocol fronts, and graceful shutdown.

#[cfg(feature = "legacy-raft")]
mod beacon;
mod boot;
mod standalone;
mod standalone_opts;
#[cfg(test)]
mod standalone_tests;

use std::sync::Arc;
#[cfg(feature = "legacy-raft")]
use std::sync::RwLock;
use std::time::Duration;

use rdb::{conf, monitor};
#[cfg(feature = "legacy-raft")]
use rdb::{ds, rcache, resp, sql, state, topology};

/// Go `flag.String("config", ...)`: `-config`/`--config` (or `=X` forms);
/// last one wins, every other argument is ignored.
fn config_path_arg(args: &[String]) -> String {
    let mut path = conf::DEFAULT_CONFIG_PATH.to_string();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-config" || arg == "--config" {
            if i + 1 < args.len() {
                path = args[i + 1].clone();
                i += 1;
            }
        } else if let Some(v) = arg.strip_prefix("-config=") {
            path = v.to_string();
        } else if let Some(v) = arg.strip_prefix("--config=") {
            path = v.to_string();
        }
        i += 1;
    }
    path
}

fn config_missing_error(path: &str) -> Option<String> {
    if std::path::Path::new(path).is_file() {
        None
    } else {
        Some(format!("read config file {path}: no such file"))
    }
}

/// Optional `--role <learner|voter>` / `-role <...>` CLI override (`11-3`).
fn role_override_arg(args: &[String]) -> Option<String> {
    let mut role = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if (arg == "--role" || arg == "-role") && i + 1 < args.len() {
            role = Some(args[i + 1].to_ascii_lowercase());
            i += 1;
        } else if let Some(v) = arg
            .strip_prefix("--role=")
            .or_else(|| arg.strip_prefix("-role="))
        {
            role = Some(v.to_ascii_lowercase());
        }
        i += 1;
    }
    role
}

fn apply_role_override(args: &[String], conf: &mut conf::Config) {
    if role_override_arg(args).as_deref() != Some("learner") {
        return;
    }
    conf.cluster_mode = rdb::cluster_port::ClusterMode::NativeCluster;
    conf.read_preference = "analytical_learner".to_string();
    let nid = conf.orkv_node_id.max(1);
    let prefix = format!("{nid}@");
    let mut found = false;
    for entry in &mut conf.region_peers {
        if entry.starts_with(&prefix) {
            if !entry.ends_with("@learner") {
                entry.push_str("@learner");
            }
            found = true;
        }
    }
    if !found && !conf.orkv_repl_bind.is_empty() {
        conf.region_peers.push(format!(
            "{nid}@{}|{}@learner",
            conf.orkv_repl_bind, conf.bind
        ));
    }
}

fn startup_conf(args: &[String]) -> Result<(conf::Config, Option<standalone::Boot>), String> {
    if let Some((conf, boot)) = standalone::conf_from_args(args)? {
        return Ok((conf, Some(boot)));
    }
    let config_path = config_path_arg(args);
    if let Some(e) = config_missing_error(&config_path) {
        return Err(e);
    }
    let conf = conf::load(&config_path)?;
    if let Some(e) = empty_raft_token_error(&conf, &config_path) {
        return Err(e);
    }
    Ok((conf, None))
}

fn empty_raft_token_error(conf: &conf::Config, config_path: &str) -> Option<String> {
    if conf.raft_token.is_empty() {
        Some(format!(
            "raft_token is empty in {config_path}: an empty token disables control-plane auth; set a raft_token"
        ))
    } else {
        None
    }
}

#[cfg(any(test, feature = "legacy-raft"))]
fn raft_data_dir(conf: &conf::Config) -> String {
    format!("{}/{}/raft", conf.store_path, conf.bind)
}

fn main() {
    let mut builder = if std::env::var("RDB_CURRENT_THREAD").is_ok() {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    builder.enable_all();
    #[cfg(tokio_unstable)]
    builder.disable_lifo_slot();
    if let Ok(n) = std::env::var("RDB_WORKER_THREADS") {
        if let Ok(n) = n.parse::<usize>() {
            if n > 0 {
                builder.worker_threads(n);
            }
        }
    }
    let runtime = match builder.build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("build tokio runtime failed: {e}");
            std::process::exit(1);
        }
    };
    #[cfg(tokio_unstable)]
    eprintln!("tokio LIFO slot: disabled (tokio_unstable cfg set)");
    #[cfg(not(tokio_unstable))]
    eprintln!(
        "tokio LIFO slot: ENABLED (DANGER: rebuild with RUSTFLAGS=\"--cfg tokio_unstable\" -- see COMPAT.md)"
    );
    runtime.block_on(do_main());
    runtime.shutdown_timeout(Duration::from_secs(2));
}

async fn do_main() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("[PANIC] {info}");
        let bt = std::backtrace::Backtrace::force_capture();
        eprintln!("[PANIC] backtrace:\n{bt}");
    }));
    if std::env::var("RUST_LOG").is_ok() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut conf, standalone_opts) = match startup_conf(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    apply_role_override(&args, &mut conf);
    println!("Start..");
    println!("Bind: {}", conf.bind);
    println!("Path: {}", conf.store_path);

    let collector = Arc::new(monitor::new_collector());
    let monitor_addr = conf.monitor_addr.clone();
    let monitor_allow = conf.ip_list.clone();
    let serve_collector = collector.clone();
    tokio::spawn(async move {
        if let Err(e) = monitor::serve_filtered(&monitor_addr, serve_collector, monitor_allow).await
        {
            eprintln!("monitor serve failed: {e}");
            std::process::exit(1);
        }
    });

    #[cfg(feature = "backend-orkv")]
    if conf.cluster_mode == rdb::cluster_port::ClusterMode::NativeCluster
        && !conf.orkv_repl_bind.is_empty()
    {
        boot::orkv_cluster_run::run_native_cluster(conf, collector).await;
        return;
    }

    if let Some(boot) = standalone_opts
        .as_ref()
        .filter(|b| b.opts.disable_legacy_raft)
        .cloned()
    {
        standalone::run_no_raft(conf, Some(boot), collector).await;
        return;
    }

    #[cfg(not(feature = "legacy-raft"))]
    {
        if !conf::raft_join_addr().is_empty() {
            eprintln!(
                "legacy openraft cluster mode has been retired from default builds (11-1);                  use cluster_mode: native_cluster with orkv_repl_bind/region_peers,                  or rebuild with --features legacy-raft"
            );
            std::process::exit(2);
        }
        standalone::run_no_raft(conf, standalone_opts, collector).await;
    }

    #[cfg(feature = "legacy-raft")]
    run_legacy_raft_main(conf, standalone_opts, collector).await;
}

#[cfg(feature = "legacy-raft")]
async fn run_legacy_raft_main(
    conf: conf::Config,
    standalone_opts: Option<standalone::Boot>,
    collector: Arc<monitor::Collector>,
) {
    let data_dir = raft_data_dir(&conf);
    let force_bootstrap = standalone_opts.is_some();
    let node = match rcache::new_raft_node_with_token(
        &data_dir,
        &conf.raft_tcp_address,
        force_bootstrap,
        conf.raft_token.clone(),
    )
    .await
    {
        Ok(n) => n,
        Err(e) => {
            eprintln!("new raft node failed:{e}");
            std::process::exit(1);
        }
    };
    if standalone_opts.is_some() {
        standalone::refuse_multi_node_store(&node.kv, &conf.bind);
    }
    if let Some(boot) = &standalone_opts {
        if let Err(e) = standalone::persist_token(&boot.opts.dir, &boot.token) {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
    let raft = node.raft.clone();

    let join_addr = match raft.is_initialized().await {
        Ok(true) => String::new(),
        Ok(false) => conf::raft_join_addr(),
        Err(e) => {
            eprintln!("check raft initialization failed:{e}");
            conf::raft_join_addr()
        }
    };
    if beacon::enabled() {
        beacon::spawn_beacon(raft.clone());
    }

    let raft_rpc_listener = match tokio::net::TcpListener::bind(&conf.raft_tcp_address).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "new raft node failed:listen {} failed: {e}",
                conf.raft_tcp_address
            );
            std::process::exit(1);
        }
    };
    let serve_raft = raft.clone();
    let serve_raft_token = conf.raft_token.clone();
    let serve_raft_ips = conf.ip_list.clone();
    tokio::spawn(async move {
        if let Err(e) = rcache::service::serve_on_with_auth(
            raft_rpc_listener,
            serve_raft,
            serve_raft_token,
            serve_raft_ips,
        )
        .await
        {
            eprintln!("new raft node failed:{e}");
            std::process::exit(1);
        }
    });

    if !join_addr.is_empty() {
        if let Err(e) =
            rcache::join::join_cluster(&join_addr, &conf.raft_tcp_address, &conf.raft_token).await
        {
            eprintln!("join raft cluster failed:{e}");
            std::process::exit(1);
        }
    }

    let (apply_tx, apply_rx) =
        tokio::sync::mpsc::channel::<state::ApplyReq>(state::APPLY_CHANNEL_CAPACITY);
    state::spawn_apply_loop(raft.clone(), apply_rx);

    let raft_state = Arc::new(RwLock::new(state::RaftState {
        is_leader: false,
        leader_addr: String::new(),
        state_label: "Follower".to_string(),
        node_desc: format!("{} [Follower]", conf.raft_tcp_address),
        stats: Vec::new(),
        kv: std::collections::BTreeMap::new(),
        apply_count: 0,
        live_kv: Some(node.kv.clone()),
        apply_tx: Some(apply_tx),
        local_sink: None,
        sql_seq_floors: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
    }));
    let topo = Arc::new(RwLock::new(topology::empty()));
    {
        let r = raft_state.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let val = state::raft_get(&r, boot::TOPOLOGY_KEY);
        let owners = state::raft_get(&r, topology::OWNER_MAP_KEY);
        *topo.write().unwrap_or_else(std::sync::PoisonError::into_inner) = topology::refresh_with_owners(&val, &owners);
    }

    if standalone_opts.is_some() {
        standalone::spawn_ensure_topology(raft_state.clone(), conf.clone());
        rdb::monitor_sql::set_repl_status(&collector.sql_storage, "standalone", 0, 0);
    }

    let cluster_ts = Arc::new(sql::tx::global::ClusterTs::new(
        sql::tx::global::ClusterTsDeps {
            raft: raft_state.clone(),
            topo: topo.clone(),
            binds: sql::tx::nodes::NodeBinds {
                resp: conf.bind.clone(),
                raft: conf.raft_tcp_address.clone(),
                http: conf.http_address.clone(),
                mysql: conf.mysql_bind.clone(),
                sql_rpc: conf.sql_rpc_bind.clone(),
            },
            token: conf.raft_token.clone(),
        },
    ));
    sql::tx::global::spawn_refill(cluster_ts.clone());
    sql::tx::nodes::spawn_register(cluster_ts.deps().clone());

    let http_listener = match tokio::net::TcpListener::bind(&conf.http_address).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("listen {} failed: {}", conf.http_address, e);
            std::process::exit(1);
        }
    };
    let http_store = rcache::http::store_slot();
    let http_store_slot = Arc::clone(&http_store);
    {
        let (http_raft, http_kv, http_token) =
            (raft.clone(), node.kv.clone(), conf.raft_token.clone());
        let (http_mux, http_ts, http_allow_ips) = (
            rcache::http::membership_mux(),
            cluster_ts.clone(),
            conf.ip_list.clone(),
        );
        tokio::spawn(async move {
            let _ = rcache::http::serve_on_filtered(
                http_listener,
                http_raft,
                http_kv,
                http_token,
                http_mux,
                Some(http_ts),
                http_store,
                http_allow_ips,
            )
            .await;
        });
    }

    boot::spawn_topology_sync(topo.clone(), node.kv.clone());
    boot::spawn_metrics_sync(
        raft_state.clone(),
        raft.clone(),
        conf.raft_tcp_address.clone(),
    );
    boot::spawn_raft_stats(raft_state.clone(), collector.clone());

    rcache::ha::spawn_backup_map_init(raft.clone(), node.kv.clone(), &conf);
    let ha_mux = rcache::ha::observer_mux();
    rcache::ha::spawn_leader_probe(
        raft.clone(),
        node.kv.clone(),
        topo.clone(),
        conf.raft_tcp_address.clone(),
        ha_mux,
    );

    if !conf.backup_bind.is_empty() {
        spawn_backup_listener(&conf, &topo, &raft_state, &collector, &cluster_ts);
    }

    let store_backend: String = standalone_opts
        .as_ref()
        .map(|b| b.opts.storage_backend.clone())
        .unwrap_or_else(|| rdb::store::default_backend_name().to_string());
    let store = match boot::open_store_with_backend(&conf.store_path, &conf.bind, &store_backend) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("start store failed: {e}");
            std::process::exit(1);
        }
    };
    let shared = Arc::new(state::Shared {
        conf: conf.clone(),
        mode: state::Mode::Normal,
        store: store.clone(),
        topology: topo,
        raft: raft_state,
        monitor: collector,
        latch: ds::latch::Latch::new(),
        wait_hub: ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    *http_store_slot.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&store));
    monitor::attach_store(&shared.monitor, Arc::clone(&store));
    shared.sql_ts.enable_cluster(cluster_ts);
    boot::recover_sql_floor(&shared);
    boot::spawn_background_sweeps(&shared);

    let listener = match resp::bind(&conf.bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    boot::fronts::spawn_protocol_fronts(&conf, &shared).await;

    tokio::select! {
        _ = resp::serve(listener, Arc::clone(&shared)) => {}
        _ = boot::shutdown::wait_for_signal() => {}
    }
    boot::shutdown::drain_and_stop(&shared, &raft, &http_store_slot).await;
}

#[cfg(feature = "legacy-raft")]
fn spawn_backup_listener(
    conf: &conf::Config,
    topo: &Arc<RwLock<topology::Topology>>,
    raft_state: &Arc<RwLock<state::RaftState>>,
    collector: &Arc<monitor::Collector>,
    cluster_ts: &Arc<sql::tx::global::ClusterTs>,
) {
    let mut backup_conf = conf.clone();
    backup_conf.bind = conf.backup_bind.clone();
    backup_conf.store_path = conf.backup_store_path.clone();
    let store = match boot::open_store(&backup_conf.store_path, &backup_conf.bind) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("start backup store failed: {e}");
            std::process::exit(1);
        }
    };
    let shared = Arc::new(state::Shared {
        conf: backup_conf.clone(),
        mode: state::Mode::Backup,
        store,
        topology: topo.clone(),
        raft: raft_state.clone(),
        monitor: collector.clone(),
        latch: ds::latch::Latch::new(),
        wait_hub: ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    shared.sql_ts.enable_cluster(cluster_ts.clone());
    boot::recover_sql_floor(&shared);
    ds::expire::spawn_active_expire(Arc::clone(&shared));
    let listener = match resp::bind(&backup_conf.bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    tokio::spawn(resp::serve(listener, shared));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> String {
        config_path_arg(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn config_arg_forms() {
        assert_eq!(parse(&[]), conf::DEFAULT_CONFIG_PATH);
        assert_eq!(parse(&["-config", "a.yml"]), "a.yml");
        assert_eq!(parse(&["--config", "b.yml"]), "b.yml");
        assert_eq!(parse(&["-config=c.yml"]), "c.yml");
        assert_eq!(parse(&["--config=d.yml"]), "d.yml");
        assert_eq!(parse(&["-config", "a.yml", "--config=e.yml"]), "e.yml");
        assert_eq!(
            parse(&["-other", "x", "-config"]),
            conf::DEFAULT_CONFIG_PATH
        );
        assert_eq!(parse(&["stray"]), conf::DEFAULT_CONFIG_PATH);
    }

    #[test]
    fn missing_config_file_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        std::fs::write(&path, "bind: 127.0.0.1:32681\n").expect("write");
        assert_eq!(config_missing_error(path.to_str().unwrap()), None);
        let missing = dir.path().join("nope.yml");
        let err = config_missing_error(missing.to_str().unwrap()).expect("err");
        assert!(err.contains("read config file"), "got: {err}");
        assert!(err.contains("no such file"), "got: {err}");
        assert!(config_missing_error(dir.path().to_str().unwrap()).is_some());
    }

    #[test]
    fn empty_raft_token_is_reported() {
        let tokenless = conf::Config {
            bind: "127.0.0.1:32681".to_string(),
            ..Default::default()
        };
        let err = empty_raft_token_error(&tokenless, "conf.yaml").expect("err");
        assert!(err.contains("raft_token is empty"), "got: {err}");
        assert!(err.contains("conf.yaml"), "names the config: {err}");
        let with_token = conf::Config {
            raft_token: "some-token".to_string(),
            ..tokenless
        };
        assert_eq!(empty_raft_token_error(&with_token, "conf.yaml"), None);
    }

    #[test]
    fn data_dir_matches_go_join() {
        let conf = conf::Config {
            store_path: "/data".to_string(),
            bind: "127.0.0.1:32681".to_string(),
            ..Default::default()
        };
        assert_eq!(raft_data_dir(&conf), "/data/127.0.0.1:32681/raft");
    }
}
