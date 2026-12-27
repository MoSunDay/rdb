//! `rdb standalone`: single-instance quick-start -- no yaml, no env vars, no
//! manual `CLUSTER INIT`, restart-idempotent. One command derives EVERY
//! protocol front from the base port (resp +0, monitor +2, raft-http +3,
//! raft-tcp +4, mysql +5, sql-rpc +6, kafka +7, rocksmq +8, es +9, s3 +10,
//! hrana +11, pg +12, amqp +13) plus optional `--unix-socket-dir` and
//! `--disable-legacy-raft` zero-Raft pure-local mode, reusing ONE persisted
//! random auth token across every plane.

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rdb::cluster_port::ClusterMode;
#[cfg(feature = "legacy-raft")]
use rdb::rtypes;
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, ds, monitor, resp, sql, state, store, topology};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(test)]
pub(crate) use crate::standalone_opts::derived_binds;
pub(crate) use crate::standalone_opts::{
    derived_binds_for, parse_args, port_warning, StandaloneOpts,
};

#[cfg(feature = "legacy-raft")]
pub(crate) const TOPOLOGY_KEY: &str = "cluster_slots_stable_instances";
pub(crate) const TOKEN_FILE: &str = "standalone_token";
#[cfg(feature = "legacy-raft")]
const LEADER_WAIT: Duration = Duration::from_secs(60);
#[cfg(feature = "legacy-raft")]
const POLL: Duration = Duration::from_millis(500);

/// What the standalone boot still owes after the config is built.
#[derive(Debug, Clone)]
pub(crate) struct Boot {
    pub opts: StandaloneOpts,
    pub token: TokenChoice,
}

/// Resolved auth credential plus what must still be written to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenChoice {
    pub token: String,
    pub persist: Option<String>,
    pub generated: bool,
}

pub(crate) fn resolve_token(dir: &Path, explicit: Option<&str>) -> Result<TokenChoice, String> {
    if let Some(t) = explicit {
        let t = t.trim();
        if t.is_empty() {
            return Err("--token must not be empty".to_string());
        }
        return Ok(TokenChoice {
            token: t.to_string(),
            persist: Some(t.to_string()),
            generated: false,
        });
    }
    if let Ok(existing) = std::fs::read_to_string(dir.join(TOKEN_FILE)) {
        let t = existing.trim().to_string();
        if !t.is_empty() {
            return Ok(TokenChoice {
                token: t,
                persist: None,
                generated: false,
            });
        }
    }
    let t = random_token()?;
    Ok(TokenChoice {
        token: t.clone(),
        persist: Some(t),
        generated: true,
    })
}

pub(crate) fn persist_token(dir: &Path, choice: &TokenChoice) -> Result<(), String> {
    if let Some(t) = &choice.persist {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        let path = dir.join(TOKEN_FILE);
        write_token(&path, t)?;
        if choice.generated {
            eprintln!(
                "[standalone] generated auth token (saved to {}, mode 0600)",
                path.display()
            );
        }
    }
    Ok(())
}

fn write_token(path: &Path, token: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Ok(md) = std::fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            return Err(format!(
                "refusing to write token to symlink {}",
                path.display()
            ));
        }
    }
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| {
            f.write_all(token.as_bytes())?;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))
        })
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn random_token() -> Result<String, String> {
    use std::io::Read;
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("open /dev/urandom: {e}"))?
        .read_exact(&mut buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Full runtime config: store under `dir`, every protocol front on its derived
/// port (or override), unified credential across every auth plane.
pub(crate) fn build_conf(opts: &StandaloneOpts, token: &str) -> conf::Config {
    let b = derived_binds_for(opts);
    let unix_socket_path = opts
        .unix_socket_dir
        .as_ref()
        .map(|d| d.join("rdb.sock").to_string_lossy().into_owned())
        .unwrap_or_default();
    let (keyspace_layout, cluster_mode) = if opts.disable_legacy_raft {
        (KeyspaceLayout::OrderedNative, ClusterMode::Standalone)
    } else {
        (KeyspaceLayout::default(), ClusterMode::default())
    };
    conf::Config {
        store_path: opts.dir.to_string_lossy().into_owned(),
        bind: b.resp,
        monitor_addr: b.monitor,
        raft_tcp_address: b.raft_tcp,
        http_address: b.raft_http,
        raft_token: token.to_string(),
        mysql_bind: b.mysql,
        mysql_user: "root".to_string(),
        mysql_password: token.to_string(),
        hrana_bind: b.hrana,
        hrana_token: token.to_string(),
        pg_bind: b.pg,
        pg_password: token.to_string(),
        unix_socket_path,
        unix_socket_protocol: "hrana".to_string(),
        sql_rpc_bind: b.sql_rpc,
        kafka_bind: b.kafka,
        kafka_token: token.to_string(),
        rocksmq_bind: b.rocksmq,
        rocksmq_token: token.to_string(),
        es_bind: b.es,
        es_token: token.to_string(),
        s3_bind: b.s3,
        s3_token: token.to_string(),
        amqp_bind: b.amqp,
        amqp_token: token.to_string(),
        keyspace_layout,
        cluster_mode,
        turso_engine: opts.turso_db_dir.is_some(),
        turso_db_dir: opts
            .turso_db_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        extent_bind: opts.extent_bind.clone().unwrap_or_default(),
        extent_node_id: opts.extent_node_id,
        extent_peers: opts.extent_peers.clone(),
        extent_ec_scheme: opts.extent_ec_scheme.clone(),
        extent_gc_interval_ms: opts.extent_gc_interval_ms,
        ..Default::default()
    }
}

/// One-line endpoint summary for the startup log.
pub(crate) fn endpoints(c: &conf::Config) -> String {
    let turso = if c.turso_db_dir.is_empty() {
        "off".to_string()
    } else {
        c.turso_db_dir.clone()
    };
    let unix = if c.unix_socket_path.is_empty() {
        "off".to_string()
    } else {
        c.unix_socket_path.clone()
    };
    format!(
        "endpoints: resp={} monitor={} raft-http={} raft-tcp={} mysql={} sql-rpc={} \
         kafka={} rocksmq={} es={} s3={} hrana={} pg={} amqp={} unix={} turso={}",
        c.bind,
        c.monitor_addr,
        c.http_address,
        c.raft_tcp_address,
        c.mysql_bind,
        c.sql_rpc_bind,
        c.kafka_bind,
        c.rocksmq_bind,
        c.es_bind,
        c.s3_bind,
        c.hrana_bind,
        c.pg_bind,
        c.amqp_bind,
        unix,
        turso
    )
}

pub(crate) fn conf_from_args(args: &[String]) -> Result<Option<(conf::Config, Boot)>, String> {
    if args.first().map(String::as_str) != Some("standalone") {
        return Ok(None);
    }
    if !conf::raft_join_addr().is_empty() {
        return Err(
            "standalone mode cannot join an existing cluster: unset RAFT_JOIN_ADDR".to_string(),
        );
    }
    let opts = parse_args(&args[1..])?;
    if let Some(dir) = &opts.turso_db_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("--turso-db-dir {}: {e}", dir.display()))?;
    }
    if let Some(w) = port_warning(opts.port) {
        eprintln!("[standalone] warning: {w}");
    }
    let token = resolve_token(&opts.dir, opts.token.as_deref())?;
    eprintln!(
        "[standalone] host={} port={} dir={} backend={} legacy_raft={}",
        opts.host,
        opts.port,
        opts.dir.display(),
        opts.storage_backend,
        !opts.disable_legacy_raft
    );
    let conf = build_conf(&opts, &token.token);
    eprintln!("[standalone] {}", endpoints(&conf));
    Ok(Some((conf, Boot { opts, token })))
}

/// Zero-Raft pure-local standalone runtime (`--disable-legacy-raft`):
/// opens the local store directly (OrderedNative + local catalog sink), exposes
/// `/healthz`/`/readyz`/`/admin/backup` on `http_address` and all 9 protocols.
pub(crate) async fn run_no_raft(
    conf: conf::Config,
    boot: Option<Boot>,
    collector: Arc<monitor::Collector>,
) {
    if let Some(ref b) = boot {
        if let Err(e) = persist_token(&b.opts.dir, &b.token) {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
    let backend = boot
        .as_ref()
        .map(|b| b.opts.storage_backend.clone())
        .unwrap_or_else(|| store::default_backend_name().to_string());
    let st = match crate::boot::open_store_with_backend(&conf.store_path, &conf.bind, &backend) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("start store failed: {e}");
            std::process::exit(1);
        }
    };
    let mut raft = state::stub_raft(&conf);
    raft.is_leader = true;
    raft.local_sink = Some(Arc::clone(&st));
    for (k, v) in store::iter_prefix(&st, state::EMBEDDED_CATALOG_PREFIX) {
        let logical = k.strip_prefix(state::EMBEDDED_CATALOG_PREFIX).unwrap_or(&k);
        if let (Ok(ks), Ok(vs)) = (std::str::from_utf8(logical), String::from_utf8(v)) {
            raft.kv.insert(ks.to_string(), vs);
        }
    }
    let raft_state = Arc::new(RwLock::new(raft));
    let topo = Arc::new(RwLock::new(topology::refresh(&conf.bind)));
    monitor::attach_store(&collector, Arc::clone(&st));
    rdb::monitor_sql::set_repl_status(&collector.sql_storage, "standalone_no_raft", 0, 0);

    let shared = Arc::new(state::Shared {
        conf: conf.clone(),
        mode: state::Mode::Normal,
        store: Arc::clone(&st),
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
    crate::boot::recover_sql_floor(&shared);
    crate::boot::spawn_background_sweeps(&shared);

    crate::boot::fronts::spawn_protocol_fronts(&conf, &shared).await;
    if !conf.http_address.is_empty() {
        spawn_no_raft_control(
            conf.http_address.clone(),
            Arc::clone(&st),
            conf.raft_token.clone(),
            backend.clone(),
            conf.ip_list.clone(),
        )
        .await;
    }

    let listener = match resp::bind(&conf.bind) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    eprintln!("[standalone] zero-raft pure-local mode ready");
    tokio::select! {
        _ = resp::serve(listener, Arc::clone(&shared)) => {}
        _ = crate::boot::shutdown::wait_for_signal() => {}
    }
    crate::boot::shutdown::drain_local_and_stop(&shared).await;
}

async fn spawn_no_raft_control(
    addr: String,
    st: Arc<store::Store>,
    token: String,
    backend: String,
    allow_ips: Vec<String>,
) {
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("listen {addr} failed: {e}");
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
            let (st, token, backend) = (Arc::clone(&st), token.clone(), backend.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await
                else {
                    return;
                };
                let head = String::from_utf8_lossy(&buf[..n]);
                let first = head.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let params = rdb::rpc_util::parse_query(query);
                let (status, body) = match path {
                    "/healthz" => store::backup::route_healthz_store(
                        Some(&st),
                        &backend,
                        "standalone_no_raft",
                    ),
                    "/readyz" => {
                        let wm = sql::tx::floor::recover(&st);
                        store::backup::route_readyz(
                            Some(&st),
                            &backend,
                            "standalone_no_raft",
                            1,
                            wm,
                        )
                    }
                    "/admin/backup" => {
                        store::backup::route_admin_backup(Some(&st), method, &head, &token, &params)
                    }
                    "/admin/scrub" => {
                        store::backup::route_admin_scrub(Some(&st), method, &head, &token, &params)
                    }
                    _ => ("404 Not Found", "404 page not found\n".to_string()),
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

#[cfg(any(test, feature = "legacy-raft"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TopologyPlan {
    Seed,
    Done,
    Refuse(String),
}

#[cfg(any(test, feature = "legacy-raft"))]
pub(crate) fn topology_plan(current: &str, own_bind: &str) -> TopologyPlan {
    let list: Vec<&str> = current
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if list.is_empty() {
        TopologyPlan::Seed
    } else if list.len() == 1 && list[0] == own_bind {
        TopologyPlan::Done
    } else {
        TopologyPlan::Refuse(current.trim().to_string())
    }
}

#[cfg(feature = "legacy-raft")]
pub(crate) fn sql_nodes_seed(
    c: &conf::Config,
    current_registry: &str,
) -> Option<rtypes::RaftLogEntryData> {
    let binds = sql::tx::nodes::NodeBinds {
        resp: c.bind.clone(),
        raft: c.raft_tcp_address.clone(),
        http: c.http_address.clone(),
        mysql: c.mysql_bind.clone(),
        sql_rpc: c.sql_rpc_bind.clone(),
    };
    sql::tx::nodes::merged_registry(current_registry, &binds).map(|value| {
        rtypes::RaftLogEntryData {
            key: sql::tx::nodes::SQL_NODES_KEY.to_string(),
            value,
        }
    })
}

#[cfg(feature = "legacy-raft")]
pub(crate) fn refuse_multi_node_store(kv: &rdb::rpc_util::KvMap, own_bind: &str) {
    let current = kv
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(TOPOLOGY_KEY)
        .cloned()
        .unwrap_or_default();
    if let TopologyPlan::Refuse(v) = topology_plan(&current, own_bind) {
        eprintln!(
            "[standalone] refusing to start: this store holds a multi-node \
             topology ({v}) that does not match single instance {own_bind}"
        );
        std::process::exit(1);
    }
}

#[cfg(feature = "legacy-raft")]
pub(crate) fn spawn_ensure_topology(raft_state: Arc<RwLock<state::RaftState>>, c: conf::Config) {
    tokio::spawn(async move {
        let read_key = |k: &str| state::raft_get(&raft_state.read().unwrap_or_else(std::sync::PoisonError::into_inner), k);
        let deadline = tokio::time::Instant::now() + LEADER_WAIT;
        loop {
            match topology_plan(&read_key(TOPOLOGY_KEY), &c.bind) {
                TopologyPlan::Done => return,
                TopologyPlan::Refuse(v) => {
                    eprintln!("[standalone] refusing to start: multi-node topology ({v})");
                    std::process::exit(1);
                }
                TopologyPlan::Seed => {}
            }
            if raft_state.read().unwrap_or_else(std::sync::PoisonError::into_inner).is_leader {
                let entry = rtypes::RaftLogEntryData {
                    key: TOPOLOGY_KEY.to_string(),
                    value: c.bind.clone(),
                };
                let started = state::raft_apply_start(&mut raft_state.write().unwrap_or_else(std::sync::PoisonError::into_inner), &entry);
                let applied = match started {
                    Ok(ticket) => state::raft_apply_await(ticket).await,
                    Err(e) => Err(e),
                };
                if applied.is_ok() {
                    if let Some(seed) = sql_nodes_seed(&c, &read_key(sql::tx::nodes::SQL_NODES_KEY))
                    {
                        let s2 = state::raft_apply_start(&mut raft_state.write().unwrap_or_else(std::sync::PoisonError::into_inner), &seed);
                        if let Ok(t) = s2 {
                            let _ = state::raft_apply_await(t).await;
                        }
                    }
                    eprintln!("[standalone] single-node topology initialized");
                    return;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                eprintln!(
                    "[standalone] leader election timed out after {}s",
                    LEADER_WAIT.as_secs()
                );
                std::process::exit(1);
            }
            tokio::time::sleep(POLL).await;
        }
    });
}
