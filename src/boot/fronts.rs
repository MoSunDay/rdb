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
pub fn spawn_protocol_fronts(conf: &conf::Config, shared: &Arc<state::Shared>) {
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
    if !conf.extent_bind.is_empty() {
        let s3_listener = (!conf.s3_bind.is_empty()).then(|| bind_or_exit(s3::http::bind(&conf.s3_bind)));
        let cfg_c = conf.clone();
        let sh_c = Arc::clone(shared);
        tokio::spawn(async move {
            let port = Arc::new(state::storage_port(&sh_c));
            let ec_scheme = extent::runtime::parse_ec_scheme(&cfg_c.extent_ec_scheme).ok().flatten();
            let rt_cfg = extent::runtime::ExtentRuntimeConfig {
                bind: cfg_c.extent_bind.clone(),
                node_id: cfg_c.extent_node_id.max(1),
                peers: cfg_c.extent_peers.clone(),
                ec_scheme,
                gc_interval_ms: if cfg_c.extent_gc_interval_ms == 0 { 30_000 } else { cfg_c.extent_gc_interval_ms },
                ..extent::runtime::ExtentRuntimeConfig::default()
            };
            let data_dir = std::path::PathBuf::from(&cfg_c.store_path);
            match extent::runtime::start_extent_runtime(&data_dir, port, rt_cfg).await {
                Ok(rt) => {
                    eprintln!("[extent] data plane listening on {}", rt.local_addr);
                    monitor::attach_extent_runtime(&sh_c.monitor, Arc::clone(&rt));
                    if let Some(l) = s3_listener {
                        let s3_root = if cfg_c.s3_store_path.is_empty() {
                            data_dir.join("s3")
                        } else {
                            std::path::PathBuf::from(&cfg_c.s3_store_path)
                        };
                        if let Ok(obj_st) = s3::object::open(&s3_root) {
                            s3::http::serve_with_cluster(l, obj_st, cfg_c.s3_token.clone(), Arc::clone(&rt.s3_backend)).await;
                        }
                    }
                }
                Err(e) => eprintln!("[extent] failed to start runtime on {}: {e}", cfg_c.extent_bind),
            }
        });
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
