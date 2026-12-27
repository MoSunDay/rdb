//! Unit tests for the `standalone` quick-start (split out of
//! `src/standalone.rs` to respect the 400-line file cap).

use std::path::PathBuf;

use crate::standalone::*;

fn opts() -> StandaloneOpts {
    StandaloneOpts {
        host: "127.0.0.1".to_string(),
        port: 6379,
        dir: PathBuf::from("./rdb-standalone"),
        token: None,
        turso_db_dir: None,
        unix_socket_dir: None,
        hrana_port: None,
        pg_port: None,
        amqp_port: None,
        storage_backend: rdb::store::default_backend_name().to_string(),
        disable_legacy_raft: !cfg!(feature = "legacy-raft"),
        extent_bind: None,
        extent_node_id: 1,
        extent_peers: Vec::new(),
        extent_ec_scheme: String::new(),
        extent_gc_interval_ms: 30_000,
    }
}

fn parse(args: &[&str]) -> Result<StandaloneOpts, String> {
    parse_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

#[test]
fn parse_defaults_and_forms() {
    assert_eq!(parse(&[]).unwrap(), opts());
    let p = parse(&["--host", "0.0.0.0", "--port", "7000"]).unwrap();
    assert_eq!((p.host.as_str(), p.port), ("0.0.0.0", 7000));
    let eq = parse(&["--host=::1", "--port=1", "--dir=/tmp/x", "--token=t"]).unwrap();
    assert_eq!(
        (eq.host.as_str(), eq.port, eq.dir.to_str().unwrap()),
        ("::1", 1, "/tmp/x")
    );
    assert_eq!(eq.token.as_deref(), Some("t"));
    // Last one wins.
    assert_eq!(parse(&["--port", "1", "--port", "2"]).unwrap().port, 2);
    assert!(parse(&["--port", "abc"])
        .unwrap_err()
        .contains("invalid --port"));
    // +10 derivation must stay inside the u16 port range.
    assert!(parse(&["--port", "65530"])
        .unwrap_err()
        .contains("too high"));
    assert!(parse(&["--port", "65522"]).is_ok());
    assert!(parse(&["--port"]).unwrap_err().contains("needs a value"));
    assert!(parse(&["--wat", "x"])
        .unwrap_err()
        .contains("unknown standalone flag"));
}

#[test]
fn derived_binds_follow_e2e_offsets() {
    let b = derived_binds("127.0.0.1", 32700);
    assert_eq!(b.resp, "127.0.0.1:32700");
    assert_eq!(b.monitor, "127.0.0.1:32702");
    assert_eq!(b.raft_http, "127.0.0.1:32703");
    assert_eq!(b.raft_tcp, "127.0.0.1:32704");
    assert_eq!(b.mysql, "127.0.0.1:32705");
    assert_eq!(b.sql_rpc, "127.0.0.1:32706");
    assert_eq!(b.kafka, "127.0.0.1:32707");
    assert_eq!(b.rocksmq, "127.0.0.1:32708");
    assert_eq!(b.es, "127.0.0.1:32709");
    assert_eq!(b.s3, "127.0.0.1:32710");
    assert_eq!(b.hrana, "127.0.0.1:32711");
    assert_eq!(b.pg, "127.0.0.1:32712");
    assert_eq!(b.amqp, "127.0.0.1:32713");
}

#[test]
fn token_resolved_then_persisted_with_restart_reuse() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Fresh resolve is pure: nothing written, token generated.
    let c1 = resolve_token(dir.path(), None).expect("resolve");
    assert_eq!(c1.token.len(), 32);
    assert!(c1.token.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(c1.persist.as_deref(), Some(c1.token.as_str()));
    assert!(c1.generated);
    assert!(!dir.path().join(TOKEN_FILE).exists());
    // persist writes the file (and creates dir if missing).
    persist_token(dir.path(), &c1).expect("persist");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(TOKEN_FILE)).unwrap(),
        c1.token
    );
    // Restart: same token read back, nothing to persist.
    let c2 = resolve_token(dir.path(), None).unwrap();
    assert_eq!(c2.token, c1.token);
    assert_eq!(c2.persist, None);
    assert!(!c2.generated);
    // Explicit --token wins and re-persists; file content follows.
    let c3 = resolve_token(dir.path(), Some("my-token")).unwrap();
    assert_eq!(
        (c3.token.as_str(), c3.persist.as_deref(), c3.generated),
        ("my-token", Some("my-token"), false)
    );
    persist_token(dir.path(), &c3).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join(TOKEN_FILE)).unwrap(),
        "my-token"
    );
    // Empty / whitespace explicit token is refused; restart still reads
    // the last persisted value with nothing to rewrite.
    assert!(resolve_token(dir.path(), Some("  ")).is_err());
    assert!(resolve_token(dir.path(), Some("")).is_err());
    let c4 = resolve_token(dir.path(), None).unwrap();
    assert_eq!(
        (c4.token.as_str(), c4.persist.as_deref()),
        ("my-token", None)
    );
    // 0600 on the persisted file.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(dir.path().join(TOKEN_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    // persist with persist=None is a no-op (restart path leaves no write).
    persist_token(dir.path(), &c4).unwrap();
}

#[test]
fn port_warning_flags_privileged_range_only() {
    assert!(port_warning(80).is_some());
    assert!(port_warning(1023).is_some());
    assert!(port_warning(1024).is_none());
    assert!(port_warning(6379).is_none());
    assert!(port_warning(65525).is_none());
}

#[test]
fn build_conf_wires_every_plane_and_one_credential() {
    let c = build_conf(&opts(), "tok123");
    assert_eq!(c.store_path, "./rdb-standalone");
    assert_eq!(c.bind, "127.0.0.1:6379");
    assert_eq!(c.raft_tcp_address, "127.0.0.1:6383");
    assert_eq!(c.http_address, "127.0.0.1:6382");
    assert_eq!(c.mysql_bind, "127.0.0.1:6384");
    assert_eq!(c.hrana_bind, "127.0.0.1:6390");
    assert_eq!(c.pg_bind, "127.0.0.1:6391");
    for field in [
        &c.raft_token,
        &c.mysql_password,
        &c.hrana_token,
        &c.pg_password,
        &c.kafka_token,
        &c.rocksmq_token,
        &c.es_token,
        &c.s3_token,
        &c.amqp_token,
    ] {
        assert_eq!(field, "tok123");
    }
    // The backup plane stays off in standalone mode.
    assert!(c.backup_bind.is_empty() && c.backup_store_path.is_empty());
    // Turso stays off unless the flag is given (default = old bits).
    assert!(!c.turso_engine && c.turso_db_dir.is_empty());
    let mut t = opts();
    t.turso_db_dir = Some(PathBuf::from("/tmp/tdb"));
    let c = build_conf(&t, "tok123");
    assert!(c.turso_engine && c.turso_db_dir == "/tmp/tdb");
}

#[test]
fn topology_plan_three_branches() {
    let own = "127.0.0.1:6379";
    assert_eq!(topology_plan("", own), TopologyPlan::Seed);
    assert_eq!(topology_plan("   ", own), TopologyPlan::Seed);
    assert_eq!(topology_plan(own, own), TopologyPlan::Done);
    assert_eq!(topology_plan(&format!(" {own} "), own), TopologyPlan::Done);
    for v in ["127.0.0.1:6379,127.0.0.1:7000", "127.0.0.1:7000"] {
        assert_eq!(topology_plan(v, own), TopologyPlan::Refuse(v.to_string()));
    }
}

#[test]
fn parse_production_flags_and_overrides() {
    let o = parse(&[
        "--port",
        "30000",
        "--unix-socket-dir",
        "/tmp/uds",
        "--hrana-port",
        "41001",
        "--pg-port",
        "41002",
        "--amqp-port",
        "41003",
        "--storage-backend",
        "orkv",
        "--disable-legacy-raft",
    ])
    .expect("parse extended flags");
    assert_eq!(o.unix_socket_dir, Some(PathBuf::from("/tmp/uds")));
    assert_eq!(o.hrana_port, Some(41001));
    assert_eq!(o.pg_port, Some(41002));
    assert_eq!(o.amqp_port, Some(41003));
    assert_eq!(o.storage_backend, "orkv");
    assert!(o.disable_legacy_raft);
    let c = build_conf(&o, "tok");
    assert_eq!(c.hrana_bind, "127.0.0.1:41001");
    assert_eq!(c.pg_bind, "127.0.0.1:41002");
    assert_eq!(c.amqp_bind, "127.0.0.1:41003");
    assert_eq!(c.unix_socket_path, "/tmp/uds/rdb.sock");
    assert!(c.keyspace_layout.is_ordered_native());
    assert!(parse(&["--storage-backend", "invalid"]).is_err());
}

#[test]
fn parse_extent_flags() {
    let o = parse(&[
        "--extent-bind", "127.0.0.1:9101",
        "--extent-node-id=2",
        "--extent-peers", "1=127.0.0.1:9101@r1,3=127.0.0.1:9103@r3",
        "--extent-ec-scheme", "rs4+2",
        "--extent-gc-interval-ms", "5000",
    ]).unwrap();
    assert_eq!(o.extent_bind.as_deref(), Some("127.0.0.1:9101"));
    assert_eq!(o.extent_node_id, 2);
    assert_eq!(o.extent_peers.len(), 2);
    assert_eq!(o.extent_ec_scheme, "rs4+2");
    assert_eq!(o.extent_gc_interval_ms, 5000);
    assert!(parse(&["--extent-ec-scheme", "invalid"]).is_err());
}
