//! Process configuration (Rust mirror of Go `internal/conf`).
//!
//! Go loads `conf.Content` from a YAML file at init time (flag `-config`,
//! default `config/config.yml`) using yaml.v2, where missing keys leave the
//! zero value in place. Here `load` returns the parsed `Config`; runtime
//! state (monitor collector, raft cache, sentinel clock, ...) is kept in
//! shared state elsewhere, so only the YAML-deserializable fields live here.

use std::collections::BTreeMap;

/// Default config path of the Go `-config` flag.
pub const DEFAULT_CONFIG_PATH: &str = "config/config.yml";

/// Static process configuration, decoded from YAML.
///
/// Every field is `#[serde(default)]` so missing YAML keys decode to zero
/// values, matching Go yaml.v2 semantics.
#[derive(Debug, Clone, PartialEq, Default, serde::Deserialize)]
pub struct Config {
    #[serde(default, rename = "store_path")]
    pub store_path: String,
    #[serde(default, rename = "bind")]
    pub bind: String,
    #[serde(default, rename = "monitor_addr")]
    pub monitor_addr: String,
    #[serde(default, rename = "raft_bind_address")]
    pub raft_tcp_address: String,
    #[serde(default, rename = "raft_http_bind_address")]
    pub http_address: String,
    #[serde(default, rename = "raft_token")]
    pub raft_token: String,
    #[serde(default, rename = "backup_store_path")]
    pub backup_store_path: String,
    #[serde(default, rename = "backup_bind")]
    pub backup_bind: String,
    #[serde(default, rename = "backup_monitor_addr")]
    pub backup_monitor_addr: String,
    #[serde(default, rename = "backup_target_map")]
    pub backup_target_map: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, rename = "allow_ip_list")]
    pub ip_list: Vec<String>,
    /// SQL data plane: MySQL-protocol listener (empty = disabled).
    #[serde(default, rename = "mysql_bind")]
    pub mysql_bind: String,
    /// SQL login user (empty = "root"); password may be empty.
    #[serde(default, rename = "mysql_user")]
    pub mysql_user: String,
    #[serde(default, rename = "mysql_password")]
    pub mysql_password: String,
    /// Turso / libSQL Hrana HTTP v2/v3 listener (empty = disabled).
    #[serde(default, rename = "hrana_bind")]
    pub hrana_bind: String,
    /// Bearer token for Hrana HTTP (empty = fall back to `raft_token`).
    #[serde(default, rename = "hrana_token")]
    pub hrana_token: String,
    /// PostgreSQL v3 Wire (`PGWire`) listener (empty = disabled).
    #[serde(default, rename = "pg_bind")]
    pub pg_bind: String,
    /// Password for PGWire (empty = fall back to `raft_token`).
    #[serde(default, rename = "pg_password")]
    pub pg_password: String,
    /// Optional Linux Unix Domain Socket path (mode 0600, empty = disabled).
    #[serde(default, rename = "unix_socket_path")]
    pub unix_socket_path: String,
    /// Protocol served on `unix_socket_path`: `"hrana"` (default) or `"mysql"`.
    #[serde(default, rename = "unix_socket_protocol")]
    pub unix_socket_protocol: String,
    /// Kafka wire front (P0: ApiVersions/Metadata; empty = disabled).
    #[serde(default, rename = "kafka_bind")]
    pub kafka_bind: String,
    /// Advertised broker host for Metadata/FindCoordinator replies.
    /// Empty = derive from kafka_bind (wildcard binds advertise
    /// "localhost" -- fine for loopback, useless remotely). Set this
    /// (and the port) when binding 0.0.0.0/:: for remote clients.
    #[serde(default, rename = "kafka_advertised_host")]
    pub kafka_advertised_host: String,
    /// Advertised broker port (0 = the kafka_bind port).
    #[serde(default, rename = "kafka_advertised_port")]
    pub kafka_advertised_port: i32,
    /// Kafka front connection cap; 0 = built-in default 4096. New
    /// connections beyond the cap are closed immediately.
    #[serde(default, rename = "kafka_max_connections")]
    pub kafka_max_connections: i64,
    /// Shared-secret for kafka SASL PLAIN auth (empty = auth disabled).
    #[serde(default, rename = "kafka_token")]
    pub kafka_token: String,
    /// Create missing topics with a single default partition on
    /// produce (Kafka-like auto-create). Default false = produce to
    /// an unknown topic keeps answering error 3 (zero behavior
    /// change).
    #[serde(default, rename = "kafka_auto_create_topics")]
    pub kafka_auto_create_topics: bool,
    /// RocksMQ-style HTTP front (P4; empty = disabled), see
    /// `src/rocksmq/` + features/rocksmq-http.md.
    #[serde(default, rename = "rocksmq_bind")]
    pub rocksmq_bind: String,
    /// Bearer token for the RocksMQ HTTP API (empty = auth disabled).
    #[serde(default, rename = "rocksmq_token")]
    pub rocksmq_token: String,
    /// Max concurrent rocksmq HTTP-front TCP connections
    /// (0 = built-in default 4096). New connections beyond the cap
    /// are closed immediately (mirrors `kafka_max_connections`).
    #[serde(default, rename = "rocksmq_max_connections")]
    pub rocksmq_max_connections: i64,
    /// Elasticsearch-compatible HTTP frontend on the search kernel
    /// (empty = disabled).
    #[serde(default, rename = "es_bind")]
    pub es_bind: String,
    /// Bearer token for the ES frontend (empty = no auth).
    #[serde(default, rename = "es_token")]
    pub es_token: String,
    /// ES HTTP front live-connection cap (0 = the built-in default;
    /// mirrors `kafka_max_connections` / `rocksmq_max_connections`).
    #[serde(default, rename = "es_max_connections")]
    pub es_max_connections: i64,
    /// S3-compatible object storage HTTP front (empty = disabled).
    #[serde(default, rename = "s3_bind")]
    pub s3_bind: String,
    /// Object-store root directory (empty = `<store_path>/s3`).
    #[serde(default, rename = "s3_store_path")]
    pub s3_store_path: String,
    /// Published/default bucket name (empty = "rdb").
    #[serde(default, rename = "s3_bucket")]
    pub s3_bucket: String,
    /// Bearer token for the S3 frontend (empty = no auth).
    #[serde(default, rename = "s3_token")]
    pub s3_token: String,
    /// RabbitMQ / AMQP 0-9-1 wire front (empty = disabled).
    #[serde(default, rename = "amqp_bind")]
    pub amqp_bind: String,
    /// AMQP 0-9-1 SASL PLAIN/AMQPLAIN token (empty = open).
    #[serde(default, rename = "amqp_token")]
    pub amqp_token: String,
    /// RocksDB checkpoint publish period in ms (0 = never publish).
    #[serde(default, rename = "s3_checkpoint_interval_ms")]
    pub s3_checkpoint_interval_ms: u64,
    /// Keep the newest N checkpoints (0 = built-in default 2).
    #[serde(default, rename = "s3_checkpoint_retention")]
    pub s3_checkpoint_retention: u32,
    /// Node-to-node SQL RPC (sub-plans, 2PC); empty = disabled.
    #[serde(default, rename = "sql_rpc_bind")]
    pub sql_rpc_bind: String,
    /// Multi-node Append-Only Extent Store RPC listener (`23-3`; empty = disabled).
    #[serde(default, rename = "extent_bind")]
    pub extent_bind: String,
    /// Local node ID inside the Extent Store cluster (0 or 1 = node 1).
    #[serde(default, rename = "extent_node_id")]
    pub extent_node_id: u64,
    /// Peer Extent Store nodes (`node_id=host:port[@rack]` or `host:port`).
    #[serde(default, rename = "extent_peers")]
    pub extent_peers: Vec<String>,
    /// Cold sealed-segment EC scheme (`none` | `rs4+2` | `rs6+3`).
    #[serde(default, rename = "extent_ec_scheme")]
    pub extent_ec_scheme: String,
    /// Background Extent GC/EC sweep period in ms (0 = default 30,000 ms).
    #[serde(default, rename = "extent_gc_interval_ms")]
    pub extent_gc_interval_ms: u64,
    /// Physical keyspace layout (02-2): `legacy_slotted` (default for existing
    /// Redis Cluster tests/configs) or `ordered_native` (slot-free contiguous
    /// keyspace aligned with ORkv Multi-CF & native Regions).
    #[serde(default, rename = "keyspace_layout")]
    pub keyspace_layout: crate::storage_port::keyspace::KeyspaceLayout,
    /// Cluster runtime mode (02-3): `standalone` (default local bypass: zero
    /// network, zero locks) or `native_cluster` (orkv-cluster Key-Range Regions).
    #[serde(default, rename = "cluster_mode")]
    pub cluster_mode: crate::cluster_port::ClusterMode,
    /// Native ORkv cluster node id (`06-2`; 0 = auto 1).
    #[serde(default, rename = "orkv_node_id")]
    pub orkv_node_id: u64,
    /// Native ORkv cluster replication TCP bind (`FollowerServer` / `AnalyticalLearner`).
    #[serde(default, rename = "orkv_repl_bind")]
    pub orkv_repl_bind: String,
    /// Native ORkv replication durability policy (`local_bypass` | `async_replica` | `semi_sync_quorum_mem` | `sync_quorum_disk`).
    #[serde(default, rename = "repl_mode")]
    pub repl_mode: String,
    /// Native ORkv region peer descriptors (`<node_id>@<repl_addr>[|<client_addr>][@learner]`).
    #[serde(default, rename = "region_peers")]
    pub region_peers: Vec<String>,
    /// Native ORkv read preference (`leader` | `follower_ok` | `analytical_learner`).
    #[serde(default, rename = "read_preference")]
    pub read_preference: String,
    /// Native ORkv physical migration I/O rate limit in MiB/s (0 = unlimited).
    #[serde(default, rename = "io_rate_limit_mbps")]
    pub io_rate_limit_mbps: u64,
    /// Optional initial region leader node_id for ORkv native cluster bootstrap.
    #[serde(default, rename = "orkv_leader_id")]
    pub orkv_leader_id: Option<u64>,
    /// LeaderLease duration in ms (0 = default 1500ms).
    #[serde(default, rename = "orkv_lease_ms")]
    pub orkv_lease_ms: u64,
    /// Initial ORkv V5 uniform Region shard count (0 or 1 = single Region; 16/64/256/1024).
    #[serde(default, rename = "orkv_region_count")]
    pub orkv_region_count: u16,
    /// ORkv V5 WAL replication compression (`lz4` | `none`; empty defaults to `lz4`).
    #[serde(default, rename = "orkv_repl_compression")]
    pub orkv_repl_compression: String,
    /// ORkv V5 lock-free 128B FlatLeaseTable toggle (`None` defaults to `true`).
    #[serde(default, rename = "orkv_flat_lease")]
    pub orkv_flat_lease: Option<bool>,
    /// ORkv V5 PeerTransportPool TCP lanes per remote peer (0 = default 2, clamped 1..=4).
    #[serde(default, rename = "orkv_transport_lanes")]
    pub orkv_transport_lanes: usize,
    /// Embedded turso engine switch (T1 of plans/2026-11-09-turso-engine):
    /// false (default) keeps the SQL plane exactly on the rocks engine.
    #[serde(default, rename = "turso_engine")]
    pub turso_engine: bool,
    /// Root directory of the per-database turso library files
    /// (`<turso_db_dir>/<name>.db`); the engine stays disabled while
    /// empty, so `turso_engine: true` alone changes nothing.
    #[serde(default, rename = "turso_db_dir")]
    pub turso_db_dir: String,
    /// Columnar engine: max rows one transaction/INSERT statement may
    /// append before the flush refuses it (0 = built-in default 65536).
    #[serde(default, rename = "columnar_flush_rows")]
    pub columnar_flush_rows: u64,
    /// Columnar engine: max buffered row bytes one transaction/INSERT
    /// statement may append before the flush refuses it (0 = built-in
    /// default 64 MiB). No spill to disk.
    #[serde(default, rename = "columnar_flush_bytes")]
    pub columnar_flush_bytes: u64,
    /// Redis MULTI/EXEC transactions; disabled -> MULTI errors.
    #[serde(default, rename = "tx")]
    pub tx: TxConfig,
    /// Lite Mode engine knobs (dead-letter sweeps, delayed scans).
    #[serde(default, rename = "lite")]
    pub lite: LiteConfig,
}

/// `[tx]` section. Serde's `default` calls [`Default::default`] (NOT the
/// derive): the manual impl keeps `enabled = true` when the section is
/// absent, matching `Config::default()` used by tests and Lite Mode.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct TxConfig {
    #[serde(default = "tx_enabled_default")]
    pub enabled: bool,
}

fn tx_enabled_default() -> bool {
    true
}

impl Default for TxConfig {
    fn default() -> Self {
        TxConfig {
            enabled: tx_enabled_default(),
        }
    }
}

/// `lite:` section (engine-side Lite Mode knobs). The derive Default is
/// the correct zero-value default (every knob treats 0 = off), unlike
/// `tx` -- no manual impl needed.
#[derive(Debug, Clone, PartialEq, Default, serde::Deserialize)]
pub struct LiteConfig {
    /// Idle threshold, ms, for the background auto-redelivery sweep
    /// (0 = sweep disabled, the upgrade default: zero behavior change).
    #[serde(default, rename = "redelivery_idle_ms")]
    pub redelivery_idle_ms: u64,
    /// Interval, ms, for the background delayed-message due-scan
    /// (0 = scan disabled, the upgrade default: zero behavior change).
    #[serde(default, rename = "delay_sweep_ms")]
    pub delay_sweep_ms: u64,
    /// Idle threshold, ms, for the background consumer GC that
    /// reclaims dead group members (0 = GC disabled, the upgrade
    /// default: zero behavior change).
    #[serde(default, rename = "consumer_gc_ms")]
    pub consumer_gc_ms: u64,
}

/// Read and parse the YAML config file at `path`.
///
/// Go equivalent: `ioutil.ReadFile` + `yaml.Unmarshal` into `conf.Content`
/// (both fatal on error); here errors are returned as `String` with context.
pub fn load(path: &str) -> Result<Config, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read config file {path}: {e}"))?;
    serde_yaml::from_str(&text).map_err(|e| format!("parse config file {path}: {e}"))
}

/// Go: `os.Getenv("RAFT_BOOTSTRAP") == "true"` (exact match only).
pub fn raft_bootstrap() -> bool {
    std::env::var("RAFT_BOOTSTRAP")
        .map(|v| v == "true")
        .unwrap_or(false)
}

/// Go: `os.Getenv("RAFT_JOIN_ADDR")`; empty string means "no join".
pub fn raft_join_addr() -> String {
    std::env::var("RAFT_JOIN_ADDR").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors the structure of /root/rdb/config/conf_32681.yaml with a
    /// FAKE token (never copy real secrets into tests).
    const FULL_YAML: &str = r#"
bind: 127.0.0.1:32681
store_path: /tmp/
backup_bind: 127.0.0.1:32682
backup_store_path: /tmp/backup
raft_http_bind_address: 127.0.0.1:12681
raft_token: "fake-token-0000000000000000000000000000000000000000000000000000"
raft_bind_address: 127.0.0.1:22681
monitor_addr: 127.0.0.1:42681
backup_monitor_addr: 127.0.0.1:42682

# only leader
allow_ip_list:
  - 127.0.0.1
# only leader
backup_target_map:
  127.0.0.1:22681:
    src: 127.0.0.1:32681
    target: 127.0.0.1:32684
  127.0.0.1:22683:
    src: 127.0.0.1:32683
    target: 127.0.0.1:32686
"#;

    #[test]
    fn tx_section_defaults_and_overrides() {
        // absent section -> enabled (manual Default, not the derive's false)
        let cfg: Config = serde_yaml::from_str("bind: 1.2.3.4:1").unwrap();
        assert!(cfg.tx.enabled);
        assert!(Config::default().tx.enabled);
        // explicit disable
        let cfg: Config = serde_yaml::from_str("bind: 1.2.3.4:1\ntx:\n  enabled: false\n").unwrap();
        assert!(!cfg.tx.enabled);
        // section present, flag omitted -> still enabled
        let cfg: Config = serde_yaml::from_str("bind: 1.2.3.4:1\ntx: {}\n").unwrap();
        assert!(cfg.tx.enabled);
    }

    #[test]
    fn lite_section_defaults_and_overrides() {
        // Absent section -> derive Default (sweep OFF): zero behavior
        // change on upgrade, and Config::default() agrees.
        let cfg: Config = serde_yaml::from_str("bind: 1.2.3.4:1").unwrap();
        assert_eq!(cfg.lite.redelivery_idle_ms, 0);
        assert_eq!(cfg.lite.delay_sweep_ms, 0);
        assert_eq!(cfg.lite.consumer_gc_ms, 0);
        assert_eq!(cfg.lite, Config::default().lite);
        // Section present, key omitted -> still off; explicit value
        // parses under the section's own name.
        let cfg: Config = serde_yaml::from_str("bind: 1.2.3.4:1\nlite: {}\n").unwrap();
        assert_eq!(cfg.lite.redelivery_idle_ms, 0);
        assert_eq!(cfg.lite.delay_sweep_ms, 0);
        assert_eq!(cfg.lite.consumer_gc_ms, 0);
        let cfg: Config =
            serde_yaml::from_str("bind: 1.2.3.4:1\nlite:\n  redelivery_idle_ms: 30000\n").unwrap();
        assert_eq!(cfg.lite.redelivery_idle_ms, 30000);
        assert_eq!(cfg.lite.delay_sweep_ms, 0);
        let cfg: Config =
            serde_yaml::from_str("bind: 1.2.3.4:1\nlite:\n  delay_sweep_ms: 5000\n").unwrap();
        assert_eq!(cfg.lite.redelivery_idle_ms, 0);
        assert_eq!(cfg.lite.delay_sweep_ms, 5000);
        let cfg: Config =
            serde_yaml::from_str("bind: 1.2.3.4:1\nlite:\n  consumer_gc_ms: 300000\n").unwrap();
        assert_eq!(cfg.lite.redelivery_idle_ms, 0);
        assert_eq!(cfg.lite.delay_sweep_ms, 0);
        assert_eq!(cfg.lite.consumer_gc_ms, 300000);
    }

    /// P3 backfill knobs (W0 lane C): `kafka_auto_create_topics`,
    /// `rocksmq_max_connections`, `lite.consumer_gc_ms`. Defaults are
    /// false / 0 / 0 (zero behavior change on upgrade); each key
    /// parses from a yaml string with the value set.
    #[test]
    fn mq_p3_knobs_defaults_and_parse() {
        let cfg: Config = serde_yaml::from_str("").expect("empty yaml parses");
        assert!(!cfg.kafka_auto_create_topics);
        assert_eq!(cfg.rocksmq_max_connections, 0);
        assert_eq!(cfg.lite.consumer_gc_ms, 0);

        let cfg: Config = serde_yaml::from_str("bind: 1.2.3.4:1").unwrap();
        assert!(!cfg.kafka_auto_create_topics);
        assert_eq!(cfg.rocksmq_max_connections, 0);
        assert_eq!(cfg.lite.consumer_gc_ms, 0);
        assert_eq!(cfg.es_max_connections, 0);

        let cfg: Config = serde_yaml::from_str(
            "bind: 1.2.3.4:1\nkafka_auto_create_topics: true\nrocksmq_max_connections: 128\nlite:\n  consumer_gc_ms: 60000\n",
        )
        .unwrap();
        assert!(cfg.kafka_auto_create_topics);
        assert_eq!(cfg.rocksmq_max_connections, 128);
        assert_eq!(cfg.lite.consumer_gc_ms, 60000);
        // the ES front's cap knob parses the same way
        let cfg: Config =
            serde_yaml::from_str("bind: 1.2.3.4:1\nes_max_connections: 64\n").unwrap();
        assert_eq!(cfg.es_max_connections, 64);

        // Explicit off survives a round-trip too (upgrade path).
        let cfg: Config = serde_yaml::from_str(
            "bind: 1.2.3.4:1\nkafka_auto_create_topics: false\nrocksmq_max_connections: 0\nlite:\n  consumer_gc_ms: 0\n",
        )
        .unwrap();
        assert!(!cfg.kafka_auto_create_topics);
        assert_eq!(cfg.rocksmq_max_connections, 0);
        assert_eq!(cfg.lite.consumer_gc_ms, 0);
    }

    /// Batch 2 MQ auth tokens: absent -> empty (auth disabled); present
    /// -> round-trip with FAKE tokens (never copy real secrets).
    #[test]
    fn mq_token_defaults_and_parse() {
        let cfg: Config = serde_yaml::from_str("bind: 1.2.3.4:1").unwrap();
        assert_eq!(cfg.kafka_token, "");
        assert_eq!(cfg.rocksmq_token, "");
        let cfg: Config = serde_yaml::from_str(
            "bind: 1.2.3.4:1\nkafka_token: \"fake-kafka-token-000\"\nrocksmq_token: \"fake-rocksmq-token-000\"\n",
        )
        .unwrap();
        assert_eq!(cfg.kafka_token, "fake-kafka-token-000");
        assert_eq!(cfg.rocksmq_token, "fake-rocksmq-token-000");
    }

    #[test]
    fn parse_full_yaml() {
        let cfg: Config = serde_yaml::from_str(FULL_YAML).expect("full yaml parses");
        assert_eq!(cfg.bind, "127.0.0.1:32681");
        assert_eq!(cfg.store_path, "/tmp/");
        assert_eq!(cfg.backup_bind, "127.0.0.1:32682");
        assert_eq!(cfg.backup_store_path, "/tmp/backup");
        assert_eq!(cfg.http_address, "127.0.0.1:12681");
        assert_eq!(
            cfg.raft_token,
            "fake-token-0000000000000000000000000000000000000000000000000000"
        );
        assert_eq!(cfg.raft_tcp_address, "127.0.0.1:22681");
        assert_eq!(cfg.monitor_addr, "127.0.0.1:42681");
        assert_eq!(cfg.backup_monitor_addr, "127.0.0.1:42682");
        assert_eq!(cfg.ip_list, vec!["127.0.0.1".to_string()]);
        assert_eq!(cfg.backup_target_map.len(), 2);
        let m1 = &cfg.backup_target_map["127.0.0.1:22681"];
        assert_eq!(m1["src"], "127.0.0.1:32681");
        assert_eq!(m1["target"], "127.0.0.1:32684");
        let m2 = &cfg.backup_target_map["127.0.0.1:22683"];
        assert_eq!(m2["src"], "127.0.0.1:32683");
        assert_eq!(m2["target"], "127.0.0.1:32686");
    }

    #[test]
    fn parse_minimal_yaml_defaults() {
        // Missing keys become zero values (Go yaml.v2 semantics).
        let cfg: Config = serde_yaml::from_str("bind: 127.0.0.1:1\n").expect("parses");
        assert_eq!(cfg.bind, "127.0.0.1:1");
        assert_eq!(cfg.store_path, "");
        assert_eq!(cfg.monitor_addr, "");
        assert_eq!(cfg.raft_tcp_address, "");
        assert_eq!(cfg.http_address, "");
        assert_eq!(cfg.raft_token, "");
        assert_eq!(cfg.backup_store_path, "");
        assert_eq!(cfg.backup_bind, "");
        assert_eq!(cfg.backup_monitor_addr, "");
        assert!(cfg.backup_target_map.is_empty());
        assert!(cfg.ip_list.is_empty());

        // Even a completely empty document yields all defaults.
        let empty: Config = serde_yaml::from_str("").expect("empty yaml parses");
        assert_eq!(empty, Config::default());
    }

    #[test]
    fn load_from_file_and_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        std::fs::write(&path, FULL_YAML).expect("write");
        let cfg = load(path.to_str().unwrap()).expect("load");
        assert_eq!(cfg.bind, "127.0.0.1:32681");

        let err = load("/nonexistent/no-such-config.yml").unwrap_err();
        assert!(err.contains("read config file"), "got: {err}");

        let bad = dir.path().join("bad.yml");
        std::fs::write(&bad, "bind: [unclosed\n").expect("write");
        let err = load(bad.to_str().unwrap()).unwrap_err();
        assert!(err.contains("parse config file"), "got: {err}");
    }

    /// Env mutation is process-global, so all env assertions live in ONE
    /// test (one thread) and each var is removed after use.
    #[test]
    fn env_helpers() {
        // RAFT_BOOTSTRAP: only exactly "true" enables bootstrapping.
        std::env::remove_var("RAFT_BOOTSTRAP");
        assert!(!raft_bootstrap());
        std::env::set_var("RAFT_BOOTSTRAP", "true");
        assert!(raft_bootstrap());
        std::env::set_var("RAFT_BOOTSTRAP", "True");
        assert!(!raft_bootstrap());
        std::env::set_var("RAFT_BOOTSTRAP", "1");
        assert!(!raft_bootstrap());
        std::env::set_var("RAFT_BOOTSTRAP", "");
        assert!(!raft_bootstrap());
        std::env::remove_var("RAFT_BOOTSTRAP");
        assert!(!raft_bootstrap());

        // RAFT_JOIN_ADDR: missing -> "" (caller treats empty as no-join).
        std::env::remove_var("RAFT_JOIN_ADDR");
        assert_eq!(raft_join_addr(), "");
        std::env::set_var("RAFT_JOIN_ADDR", "127.0.0.1:22681");
        assert_eq!(raft_join_addr(), "127.0.0.1:22681");
        std::env::remove_var("RAFT_JOIN_ADDR");
        assert_eq!(raft_join_addr(), "");
    }

    #[test]
    fn default_config_path_matches_go_flag() {
        assert_eq!(DEFAULT_CONFIG_PATH, "config/config.yml");
    }
}
