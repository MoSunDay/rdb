//! Multi-protocol frontend listener binding and spawning (MySQL, ES, Kafka,
//! RocksMQ, S3, SQL 2PC RPC, plus upcoming Hrana/PGWire/UnixSocket/Repl).

use std::sync::Arc;

use rdb::{amqp, conf, es, extent, kafka, monitor, rocksmq, s3, sql, state};

fn bind_or_exit<T>(res: Result<T, String>) -> T {
    match res {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// Bind and spawn every configured data-plane protocol front on `shared`.
///
/// When `--extent-bind` is enabled, `ExtentRuntime` is started and attached to BOTH
/// `state` and `monitor` **before** protocol listeners and `/readyz` are exposed (`26-2`).
pub async fn spawn_protocol_fronts(conf: &conf::Config, shared: &Arc<state::Shared>) {
    let mut extent_rt = None;
    if !conf.extent_bind.is_empty() {
        let port = Arc::new(state::storage_port(shared));
        let ec_scheme = extent::runtime::parse_ec_scheme(&conf.extent_ec_scheme).ok().flatten();
        let rt_cfg = extent::runtime::ExtentRuntimeConfig {
            bind: conf.extent_bind.clone(),
            node_id: conf.extent_node_id.max(1),
            peers: conf.extent_peers.clone(),
            ec_scheme,
            gc_interval_ms: if conf.extent_gc_interval_ms == 0 { 30_000 } else { conf.extent_gc_interval_ms },
            ..extent::runtime::ExtentRuntimeConfig::default()
        };
        let data_dir = std::path::PathBuf::from(&conf.store_path);
        let rt = bind_or_exit(
            extent::runtime::start_extent_runtime(&data_dir, port, rt_cfg)
                .await
                .map_err(|e| format!("[extent] failed to start runtime on {}: {e}", conf.extent_bind)),
        );
        eprintln!("[extent] data plane listening on {}", rt.local_addr);
        state::attach_extent_runtime(&shared.store, Arc::clone(&rt));
        monitor::attach_extent_runtime(&shared.monitor, Arc::clone(&rt));
        extent_rt = Some(rt);
    }
    if !conf.mysql_bind.is_empty() {
        let listener = bind_or_exit(sql::front::bind(&conf.mysql_bind));
        tokio::spawn(sql::front::serve(listener, Arc::clone(shared)));
    }
    if !conf.hrana_bind.is_empty() {
        let listener = bind_or_exit(sql::hrana::bind(&conf.hrana_bind));
        eprintln!("[hrana] listening on {}", conf.hrana_bind);
        tokio::spawn(sql::hrana::serve(listener, Arc::clone(shared)));
    }
    if !conf.pg_bind.is_empty() {
        let listener = bind_or_exit(sql::pg::bind(&conf.pg_bind));
        eprintln!("[pg] listening on {}", conf.pg_bind);
        tokio::spawn(sql::pg::serve(listener, Arc::clone(shared)));
    }
    if !conf.unix_socket_path.is_empty() {
        let proto = sql::front::unix::parse_protocol(&conf.unix_socket_protocol);
        let (listener, guard) = bind_or_exit(sql::front::unix::bind_unix(std::path::Path::new(
            &conf.unix_socket_path,
        )));
        eprintln!(
            "[unix] listening on {} (mode 0600, protocol={:?})",
            conf.unix_socket_path, proto
        );
        tokio::spawn(sql::front::unix::serve_unix(
            listener,
            guard,
            Arc::clone(shared),
            proto,
        ));
    }
    if !conf.es_bind.is_empty() {
        let listener = bind_or_exit(es::http::bind(&conf.es_bind));
        let token = conf.es_token.clone();
        tokio::spawn(es::http::serve(listener, Arc::clone(shared), token));
    }
    if !conf.kafka_bind.is_empty() {
        let listener = bind_or_exit(kafka::bind(&conf.kafka_bind));
        tokio::spawn(kafka::serve(listener, Arc::clone(shared)));
    }
    if !conf.rocksmq_bind.is_empty() {
        let listener = bind_or_exit(rocksmq::bind(&conf.rocksmq_bind));
        tokio::spawn(rocksmq::serve(listener, Arc::clone(shared)));
    }
    if !conf.amqp_bind.is_empty() {
        let listener = bind_or_exit(amqp::bind(&conf.amqp_bind));
        tokio::spawn(amqp::serve(listener, Arc::clone(shared)));
    }
    if let Some(rt) = extent_rt {
        if !conf.s3_bind.is_empty() {
            let s3_listener = bind_or_exit(s3::http::bind(&conf.s3_bind));
            let data_dir = std::path::PathBuf::from(&conf.store_path);
            let s3_root = if conf.s3_store_path.is_empty() {
                data_dir.join("s3")
            } else {
                std::path::PathBuf::from(&conf.s3_store_path)
            };
            let obj_st = bind_or_exit(s3::object::open(&s3_root).map_err(|e| format!("open s3 store failed: {e}")));
            let tok = conf.s3_token.clone();
            tokio::spawn(s3::http::serve_with_cluster(s3_listener, obj_st, tok, Arc::clone(&rt.s3_backend)));
        }
    } else if !conf.s3_bind.is_empty() {
        let listener = bind_or_exit(s3::http::bind(&conf.s3_bind));
        tokio::spawn(s3::http::serve(listener, Arc::clone(shared)));
    }
    s3::checkpoint::spawn_publisher(Arc::clone(shared));
    if !conf.sql_rpc_bind.is_empty() {
        let listener = bind_or_exit(sql::dist::server::bind(&conf.sql_rpc_bind));
        tokio::spawn(sql::dist::server::serve_on(listener, Arc::clone(shared)));
    }
    sql::dist::recover::spawn_recover(Arc::clone(shared));
}
