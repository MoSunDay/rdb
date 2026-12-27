//! CLI flag parsing and derived port allocation for `rdb standalone`:
//! supports `--host`, `--port`, `--dir`, `--token`, `--turso-db-dir`,
//! `--unix-socket-dir`, `--hrana-port`, `--pg-port`, `--amqp-port`,
//! `--storage-backend`, and `--disable-legacy-raft` (zero-Raft pure-local mode).

use std::path::PathBuf;

const USAGE: &str = "usage: rdb standalone [--host H] [--port P] [--dir PATH] [--token X] \
                     [--turso-db-dir PATH] [--unix-socket-dir PATH] [--hrana-port N] \
                     [--pg-port N] [--amqp-port N] [--storage-backend legacy_rocks|orkv] \
                     [--disable-legacy-raft] [--extent-bind HOST:PORT] \
                     [--extent-node-id N] [--extent-peers LIST] \
                     [--extent-ec-scheme none|rs4+2|rs6+3] [--extent-gc-interval-ms MS]";

/// Parsed `standalone` CLI flags (plain data).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StandaloneOpts {
    pub host: String,
    pub port: u16,
    pub dir: PathBuf,
    pub token: Option<String>,
    pub turso_db_dir: Option<PathBuf>,
    pub unix_socket_dir: Option<PathBuf>,
    pub hrana_port: Option<u16>,
    pub pg_port: Option<u16>,
    pub amqp_port: Option<u16>,
    pub storage_backend: String,
    pub disable_legacy_raft: bool,
    pub extent_bind: Option<String>,
    pub extent_node_id: u64,
    pub extent_peers: Vec<String>,
    pub extent_ec_scheme: String,
    pub extent_gc_interval_ms: u64,
}

/// Every listener address derived from the base port (with optional overrides).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DerivedBinds {
    pub resp: String,
    pub monitor: String,
    pub raft_http: String,
    pub raft_tcp: String,
    pub mysql: String,
    pub sql_rpc: String,
    pub kafka: String,
    pub rocksmq: String,
    pub es: String,
    pub s3: String,
    pub hrana: String,
    pub pg: String,
    pub amqp: String,
}

/// `--flag v` and `--flag=v` forms; last one wins, unknown flags fail.
pub(crate) fn parse_args(args: &[String]) -> Result<StandaloneOpts, String> {
    let mut opts = StandaloneOpts {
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
        disable_legacy_raft: cfg!(not(feature = "legacy-raft")),
        extent_bind: None,
        extent_node_id: 1,
        extent_peers: Vec::new(),
        extent_ec_scheme: String::new(),
        extent_gc_interval_ms: 30_000,
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let (name, inline) = match arg.strip_prefix("--") {
            Some(rest) => match rest.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (rest, None),
            },
            None => return Err(format!("unexpected standalone argument: {arg}\n{USAGE}")),
        };
        if name == "disable-legacy-raft" {
            if let Some(v) = inline {
                opts.disable_legacy_raft = matches!(v, "true" | "1" | "yes");
            } else {
                opts.disable_legacy_raft = true;
            }
            i += 1;
            continue;
        }
        let value = |i: &mut usize| -> Result<String, String> {
            if let Some(v) = inline {
                return Ok(v.to_string());
            }
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("--{name} needs a value\n{USAGE}"))
        };
        match name {
            "host" => opts.host = value(&mut i)?,
            "port" => {
                let raw = value(&mut i)?;
                let p: u16 = raw
                    .parse()
                    .map_err(|_| format!("invalid --port '{raw}': expected 1..=65522"))?;
                if p == 0 {
                    return Err("invalid --port '0': expected 1..=65522".to_string());
                }
                if p.checked_add(13).is_none() {
                    return Err(format!(
                        "--port {p} too high: derived ports reach +13 (max 65522)"
                    ));
                }
                opts.port = p;
            }
            "dir" => opts.dir = PathBuf::from(value(&mut i)?),
            "token" => opts.token = Some(value(&mut i)?),
            "turso-db-dir" => opts.turso_db_dir = Some(PathBuf::from(value(&mut i)?)),
            "unix-socket-dir" => opts.unix_socket_dir = Some(PathBuf::from(value(&mut i)?)),
            "hrana-port" => {
                opts.hrana_port = Some(parse_override_port("hrana-port", &value(&mut i)?)?)
            }
            "pg-port" => opts.pg_port = Some(parse_override_port("pg-port", &value(&mut i)?)?),
            "amqp-port" => {
                opts.amqp_port = Some(parse_override_port("amqp-port", &value(&mut i)?)?)
            }
            "extent-bind" => opts.extent_bind = Some(value(&mut i)?),
            "extent-node-id" => {
                let raw = value(&mut i)?;
                opts.extent_node_id = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|&v| v >= 1)
                    .ok_or_else(|| format!("invalid --extent-node-id '{raw}': expected >= 1"))?;
            }
            "extent-peers" => {
                let raw = value(&mut i)?;
                opts.extent_peers = raw
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "extent-ec-scheme" => {
                let raw = value(&mut i)?;
                let _ = rdb::extent::runtime::parse_ec_scheme(&raw)?;
                opts.extent_ec_scheme = raw;
            }
            "extent-gc-interval-ms" => {
                let raw = value(&mut i)?;
                opts.extent_gc_interval_ms = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --extent-gc-interval-ms '{raw}'"))?;
            }
            "storage-backend" => {
                let raw = value(&mut i)?;
                match raw.as_str() {
                    "legacy_rocks" | "orkv" => opts.storage_backend = raw,
                    _ => {
                        return Err(format!(
                            "invalid --storage-backend '{raw}': expected legacy_rocks or orkv"
                        ));
                    }
                }
            }
            _ => return Err(format!("unknown standalone flag: {arg}\n{USAGE}")),
        }
        i += 1;
    }
    Ok(opts)
}

fn parse_override_port(flag: &str, raw: &str) -> Result<u16, String> {
    let p: u16 = raw
        .parse()
        .map_err(|_| format!("invalid --{flag} '{raw}': expected 1..=65535"))?;
    if p == 0 {
        return Err(format!("invalid --{flag} '0': expected 1..=65535"));
    }
    Ok(p)
}

pub(crate) fn derived_binds(host: &str, port: u16) -> DerivedBinds {
    let at = |off: u16| format!("{host}:{}", port + off);
    DerivedBinds {
        resp: at(0),
        monitor: at(2),
        raft_http: at(3),
        raft_tcp: at(4),
        mysql: at(5),
        sql_rpc: at(6),
        kafka: at(7),
        rocksmq: at(8),
        es: at(9),
        s3: at(10),
        hrana: at(11),
        pg: at(12),
        amqp: at(13),
    }
}

pub(crate) fn derived_binds_for(opts: &StandaloneOpts) -> DerivedBinds {
    let mut b = derived_binds(&opts.host, opts.port);
    if let Some(p) = opts.hrana_port {
        b.hrana = format!("{}:{p}", opts.host);
    }
    if let Some(p) = opts.pg_port {
        b.pg = format!("{}:{p}", opts.host);
    }
    if let Some(p) = opts.amqp_port {
        b.amqp = format!("{}:{p}", opts.host);
    }
    b
}

/// Ports below 1024 need root/CAP_NET_BIND_SERVICE; surfaced as a warning.
pub(crate) fn port_warning(port: u16) -> Option<&'static str> {
    (port < 1024).then_some(
        "--port below 1024: privileged ports usually require root or CAP_NET_BIND_SERVICE",
    )
}
