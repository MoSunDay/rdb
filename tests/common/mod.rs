//! Shared helpers for the process-level e2e tests: spawn the REAL `rdb`
//! binary (cargo's `CARGO_BIN_EXE_rdb`) against REAL yaml configs written
//! into a per-test tempdir, talk RESP2 over raw TcpStreams, and drive the
//! cluster lifecycle (bootstrap -> join -> leader -> init). This is a
//! module (`mod common;`), not a test binary of its own. The process
//! launch and respawn loop lives in the child module `spawn`.

#![allow(dead_code)]

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use mysql_async::prelude::Queryable;

/// Fake raft token for the e2e configs (NEVER the real one from
/// /root/rdb/config -- no secrets in the repo).
pub mod lite;
pub mod mq;
pub mod mysql;
/// Process launch + the respawn rules (EADDRINUSE, fatal `/join`);
/// its public API is re-exported below, so call sites keep reading
/// `common::spawn_node(..)`. The private launch helpers stay visible
/// to the child modules only (`super::spawn_child` in `mysql.rs`).
pub mod spawn;
use spawn::{early_exit_kind, spawn_child, SPAWN_ATTEMPTS};
pub use spawn::{spawn_node, spawn_node_yaml};

pub const TOKEN: &str = "e2e-fake-token-0123456789abcdef0123456789abcdef";

/// Per-reply socket timeout; loopback plus debug-profile handlers stay far
/// below this, so a timeout means something is genuinely stuck.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How much of the node's stderr log failure context prints.
const STDERR_TAIL_BYTES: u64 = 2048;

/// Substring test on raw bytes (`haystack.contains(needle)` for &[u8]).
pub fn contains_bytes(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// Ports ever handed out by THIS test process: a port is never handed out
/// twice. The kernel hands a released port out again at ~1/|ephemeral range|
/// per probe, and a workspace run draws thousands -- a sibling test's probe
/// landing on the port of a node that is between `kill_now()` and its
/// same-config `respawn()` (raft identity = address, so the port must come
/// back) made that respawn die on `listen 127.0.0.1:43787 failed: Address
/// already in use` (batch-14 gate); the same race hits the first bind of a
/// node whose probe->bind window lost the port. Cross-process reuse
/// (concurrent runs, foreign processes) stays the accepted risk.
fn handed_out() -> &'static Mutex<HashSet<u16>> {
    static HANDED_OUT: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    HANDED_OUT.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Enter `port` into the process-wide reservation ([`handed_out`]):
/// false when the port was handed out before (the caller redraws). For
/// fixtures that derive a block of ports from one base (`rdb standalone`
/// binds base+0..base+10) instead of drawing each port.
pub fn reserve_port(port: u16) -> bool {
    handed_out()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(port)
}

/// Reserve a single free loopback port registered in process-wide [`handed_out`].
#[allow(dead_code)]
pub fn free_port() -> u16 {
    loop {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let port = l.local_addr().expect("local_addr").port();
        drop(l);
        if reserve_port(port) {
            return port;
        }
    }
}

/// Atomically reserve a contiguous `len`-port loopback block outside Linux's ephemeral
/// `32768..60999` range so parallel multi-port `rdb standalone` tests never collide (`29-4`).
#[allow(dead_code)]
pub fn reserve_port_block(len: u16) -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT_BASE: AtomicU16 = AtomicU16::new(20_000);
    let stride = len.max(1).saturating_add(2);
    for _ in 0..512 {
        let base = NEXT_BASE.fetch_add(stride, Ordering::Relaxed);
        if !(18_000..=31_800u16.saturating_sub(len)).contains(&base) {
            NEXT_BASE.store(20_000, Ordering::Relaxed);
            continue;
        }
        let ports: Vec<u16> = (0..len).map(|o| base + o).collect();
        let mut set = handed_out().lock().unwrap_or_else(|e| e.into_inner());
        if ports.iter().any(|p| set.contains(p)) {
            continue;
        }
        let held: Vec<_> = ports
            .iter()
            .filter_map(|p| TcpListener::bind(("127.0.0.1", *p)).ok())
            .collect();
        if held.len() != usize::from(len) {
            continue;
        }
        for p in &ports {
            set.insert(*p);
        }
        drop(held);
        return base;
    }
    panic!("no free {len}-port block in non-ephemeral range on 127.0.0.1");
}

/// Reserve one free loopback port: bind :0, read the port, drop the
/// listener; redraw while the port was already handed out (see
/// [`handed_out`]). Also the primitive behind the front-specific fixtures
/// (`kafka_front_common`, s3, rocksmq) that used to carry private probe
/// copies outside the reservation.
pub fn free_addr() -> String {
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local_addr");
        drop(listener);
        if reserve_port(addr.port()) {
            return addr.to_string();
        }
    }
}

/// `N` pairwise-distinct free ports for ONE node. Before the process-wide
/// reservation, consecutive :0 probes DID hand back the same ephemeral port
/// once the probe listener was dropped: seen as `raft=http=127.0.0.1:38475`
/// in `process_cluster_e2e::failed_first_join_is_retried_on_restart`, whose
/// same-config respawn then died on its own `listen` with EADDRINUSE
/// (batch-14 gate, 3 concurrent `--test cluster` runs).
pub fn free_ports<const N: usize>() -> [String; N] {
    let mut ports: Vec<String> = Vec::with_capacity(N);
    ports.extend((0..N).map(|_| free_addr()));
    ports.try_into().expect("N ports collected above")
}

/// One spawned rdb process plus everything needed to talk to or restart it.
pub struct ProcNode {
    /// Per-node data dir (config, rocksdb store and raft log live below it).
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub stderr_path: PathBuf,
    pub child: Child,
    /// resp / raft-rpc / raft-http / monitor bind addresses.
    pub resp: String,
    pub raft: String,
    pub http: String,
    pub monitor: String,
    /// MySQL-protocol bind address ("" when the SQL plane is disabled).
    pub mysql: String,
    /// M3 2PC node-to-node bind address ("" when disabled).
    pub sql_rpc: String,
    /// ES-compatible HTTP bind address ("" when disabled).
    pub es: String,
}

impl ProcNode {
    /// Last chunk of the child's stderr log, for assertion messages.
    pub fn stderr_tail(&self) -> String {
        let mut f = match std::fs::File::open(&self.stderr_path) {
            Ok(f) => f,
            Err(_) => return "<no stderr log>".to_string(),
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(STDERR_TAIL_BYTES)));
        let mut s = String::new();
        let _ = f.read_to_string(&mut s);
        s
    }

    /// Failure context: who this node is, plus its stderr tail.
    pub fn ctx(&self) -> String {
        format!(
            "[resp={} raft={} http={} monitor={} dir={}] stderr tail:\n{}",
            self.resp,
            self.raft,
            self.http,
            self.monitor,
            self.dir.display(),
            self.stderr_tail()
        )
    }

    /// SIGKILL + reap (kill() is SIGKILL on unix).
    pub fn kill_now(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Restart with the SAME config path + data dir and NO RAFT_BOOTSTRAP /
    /// RAFT_JOIN_ADDR (persistent raft state + unchanged addr: the leader
    /// replicates to it). Stderr is appended to the same log.
    pub fn respawn(&mut self) {
        self.kill_now();
        self.child = spawn_child(&self.config_path, false, None, &self.stderr_path, true);
    }
}

impl Drop for ProcNode {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Failure context for a whole cluster.
pub fn all_ctx(nodes: &[ProcNode]) -> String {
    nodes
        .iter()
        .map(|n| n.ctx())
        .collect::<Vec<_>>()
        .join("\n----\n")
}

/// Write the node's conf.yaml (only the keys the binary needs) plus
/// `extra` verbatim top-level yaml lines at the end (e.g. a `lite:`
/// section for the MQ sweep knobs; empty for every stock node).
#[allow(clippy::too_many_arguments)] // a flat key list beats a struct here
fn write_config(
    path: &Path,
    node_dir: &Path,
    resp: &str,
    raft: &str,
    http: &str,
    monitor: &str,
    mysql: &str,
    extra: &str,
) {
    let sql_keys = if mysql.is_empty() {
        String::new()
    } else {
        format!("mysql_bind: \"{mysql}\"\nmysql_user: \"root\"\nmysql_password: \"e2e-sql-pass\"\n")
    };
    let yaml = format!(
        "bind: \"{resp}\"\nstore_path: \"{}\"\nraft_bind_address: \"{raft}\"\n\
         raft_http_bind_address: \"{http}\"\nmonitor_addr: \"{monitor}\"\nraft_token: \"{TOKEN}\"\n{sql_keys}{extra}",
        node_dir.display()
    );
    std::fs::write(path, yaml).expect("write conf.yaml");
}

/// Spawn a node with the SQL (MySQL-protocol) plane enabled on a fresh
/// port; native-password login is root/e2e-sql-pass.
pub fn spawn_node_mysql(
    dir: &Path,
    id: usize,
    bootstrap: bool,
    join_http: Option<&str>,
) -> ProcNode {
    let node_dir = dir.join(format!("node{id}"));
    std::fs::create_dir_all(&node_dir).expect("create node dir");
    for _ in 0..SPAWN_ATTEMPTS {
        let [resp, raft, http, monitor, mysql] = free_ports();
        let config_path = node_dir.join("conf.yaml");
        write_config(
            &config_path,
            &node_dir,
            &resp,
            &raft,
            &http,
            &monitor,
            &mysql,
            "",
        );
        let stderr_path = node_dir.join("stderr.log");
        let mut child = spawn_child(&config_path, bootstrap, join_http, &stderr_path, false);
        if !matches!(early_exit_kind(&mut child, &stderr_path), Some(true)) {
            return ProcNode {
                dir: node_dir,
                config_path,
                stderr_path,
                child,
                resp,
                raft,
                http,
                monitor,
                mysql,
                sql_rpc: String::new(),
                es: String::new(),
            };
        }
    }
    panic!("rdb kept dying at startup; see stderr.log in {node_dir:?}");
}

/// Spawn a node with BOTH SQL planes enabled on fresh ports: the MySQL
/// frontend (login root/e2e-sql-pass, same as `spawn_node_mysql`) and
/// the M3 2PC node-to-node transport (`sql_rpc_bind`). The base yaml
/// comes from stock [`write_config`]; the 2PC bind is appended as one
/// extra top-level key.
pub fn spawn_node_sql(dir: &Path, id: usize, bootstrap: bool, join_http: Option<&str>) -> ProcNode {
    let node_dir = dir.join(format!("node{id}"));
    std::fs::create_dir_all(&node_dir).expect("create node dir");
    for _ in 0..SPAWN_ATTEMPTS {
        let [resp, raft, http, monitor, mysql, sql_rpc] = free_ports();
        let config_path = node_dir.join("conf.yaml");
        write_config(
            &config_path,
            &node_dir,
            &resp,
            &raft,
            &http,
            &monitor,
            &mysql,
            "",
        );
        std::fs::write(
            &config_path,
            format!(
                "{}sql_rpc_bind: \"{sql_rpc}\"\n",
                std::fs::read_to_string(&config_path).expect("read back conf.yaml")
            ),
        )
        .expect("append sql_rpc_bind");
        let stderr_path = node_dir.join("stderr.log");
        let mut child = spawn_child(&config_path, bootstrap, join_http, &stderr_path, false);
        if !matches!(early_exit_kind(&mut child, &stderr_path), Some(true)) {
            return ProcNode {
                dir: node_dir,
                config_path,
                stderr_path,
                child,
                resp,
                raft,
                http,
                monitor,
                mysql,
                sql_rpc,
                es: String::new(),
            };
        }
    }
    panic!("rdb kept dying at startup; see stderr.log in {node_dir:?}");
}

/// Spawn a node with the Elasticsearch-compatible HTTP frontend
/// enabled on a fresh port (no Bearer auth: es_token stays empty).
/// Base yaml from `write_config` (unchanged signature); `es_bind` +
/// `es_token` are appended as extra top-level keys after the fact,
/// exactly like `spawn_node_sql` appends `sql_rpc_bind`.
pub fn spawn_node_es(dir: &Path, id: usize, bootstrap: bool, join_http: Option<&str>) -> ProcNode {
    let node_dir = dir.join(format!("node{id}"));
    std::fs::create_dir_all(&node_dir).expect("create node dir");
    for _ in 0..SPAWN_ATTEMPTS {
        let [resp, raft, http, monitor, es] = free_ports();
        let config_path = node_dir.join("conf.yaml");
        write_config(
            &config_path,
            &node_dir,
            &resp,
            &raft,
            &http,
            &monitor,
            "",
            "",
        );
        std::fs::write(
            &config_path,
            format!(
                "{}es_bind: \"{es}\"\nes_token: \"\"\n",
                std::fs::read_to_string(&config_path).expect("read back conf.yaml")
            ),
        )
        .expect("append es_bind");
        let stderr_path = node_dir.join("stderr.log");
        let mut child = spawn_child(&config_path, bootstrap, join_http, &stderr_path, false);
        if !matches!(early_exit_kind(&mut child, &stderr_path), Some(true)) {
            return ProcNode {
                dir: node_dir,
                config_path,
                stderr_path,
                child,
                resp,
                raft,
                http,
                monitor,
                mysql: String::new(),
                sql_rpc: String::new(),
                es,
            };
        }
    }
    panic!("rdb kept dying at startup; see stderr.log in {node_dir:?}");
}

/// Spawn node `id` with the OPTIONAL READ-ONLY BACKUP LISTENER enabled:
/// base yaml from `write_config` (no SQL plane), then `backup_bind` +
/// `backup_store_path` appended as extra top-level keys (the binary only
/// binds the backup RESP listener -- backed by its OWN store -- when
/// `backup_bind` is non-empty). Returns the node plus the backup RESP
/// bind address; the same EADDRINUSE respawn loop as `spawn_node_sql`.
pub fn spawn_node_backup(
    dir: &Path,
    id: usize,
    bootstrap: bool,
    join_http: Option<&str>,
) -> (ProcNode, String) {
    let node_dir = dir.join(format!("node{id}"));
    std::fs::create_dir_all(&node_dir).expect("create node dir");
    for _ in 0..SPAWN_ATTEMPTS {
        let [resp, raft, http, monitor, backup] = free_ports();
        let config_path = node_dir.join("conf.yaml");
        write_config(
            &config_path,
            &node_dir,
            &resp,
            &raft,
            &http,
            &monitor,
            "",
            "",
        );
        std::fs::write(
            &config_path,
            format!(
                "{}backup_bind: \"{backup}\"\nbackup_store_path: \"{}/backup_store/\"\n",
                std::fs::read_to_string(&config_path).expect("read back conf.yaml"),
                node_dir.display()
            ),
        )
        .expect("append backup keys");
        let stderr_path = node_dir.join("stderr.log");
        let mut child = spawn_child(&config_path, bootstrap, join_http, &stderr_path, false);
        if !matches!(early_exit_kind(&mut child, &stderr_path), Some(true)) {
            return (
                ProcNode {
                    dir: node_dir,
                    config_path,
                    stderr_path,
                    child,
                    resp,
                    raft,
                    http,
                    monitor,
                    mysql: String::new(),
                    sql_rpc: String::new(),
                    es: String::new(),
                },
                backup,
            );
        }
    }
    panic!("rdb kept dying at startup; see stderr.log in {node_dir:?}");
}

/// Poll the node's MySQL port until it accepts connections.
pub async fn wait_mysql_ready(node: &ProcNode, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if TcpStream::connect(&node.mysql).await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "mysql port never came up; {}",
            node.ctx()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Open a mysql_async connection to the node's MySQL frontend as
/// `root`/`pass`, retrying while the port settles. Retries only IO
/// errors: handshake/auth failures fail fast.
pub async fn mysql_root_conn(node: &ProcNode, pass: &str) -> mysql_async::Conn {
    let port: u16 = node.mysql.rsplit(':').next().unwrap().parse().unwrap();
    let opts = || {
        mysql_async::OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(port)
            .user(Some("root"))
            .pass(Some(pass))
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match mysql_async::Conn::new(opts()).await {
            Ok(c) => return c,
            Err(mysql_async::Error::Io(_)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await
            }
            Err(e) => panic!("mysql connect: {e}"),
        }
    }
}

/// The server error a statement failed with (panics on success or on a
/// non-server error).
pub async fn mysql_server_error(
    conn: &mut mysql_async::Conn,
    sql: &str,
) -> mysql_async::ServerError {
    match conn.query::<mysql_async::Row, _>(sql).await {
        Err(mysql_async::Error::Server(e)) => e,
        other => panic!("expected server error for {sql}, got {other:?}"),
    }
}

/// Poll the node's RESP port (100ms interval) until it accepts connections;
/// a child that exits first fails fast with its stderr tail. RESP is the
/// LAST listener the binary binds, so readiness implies monitor + raft +
/// http (+ join) are all up.
pub async fn wait_resp_ready(node: &mut ProcNode, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(Some(status)) = node.child.try_wait() {
            let msg = format!(
                "rdb exited before RESP ready (status {status})\n{}",
                node.ctx()
            );
            panic!("{msg}");
        }
        if TcpStream::connect(&node.resp).await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "resp {} not accepting within {secs}s\n{}",
            node.resp,
            node.ctx()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Encode one RESP array command frame.
fn encode_cmd(args: &[&[u8]]) -> Vec<u8> {
    let mut buf = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        buf.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        buf.extend_from_slice(a);
        buf.extend_from_slice(b"\r\n");
    }
    buf
}

/// Read ONE reply from `sock`+`buf`, drill.py `read_one` semantics: the
/// buffer is shared across successive replies on one connection (the
/// server pipelines AUTH + command replies into one TCP segment). A
/// `simple/error/int` line is returned as-is; a bulk `$N` (N >= 0) as
/// `$N\r\n<payload>` (no trailing CRLF); `$-1` stays `$-1`. Timeouts/EOF
/// become markers so exact equality assertions still print something
/// diagnosable.
async fn read_one(sock: &mut TcpStream, buf: &mut Vec<u8>) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + REPLY_TIMEOUT;
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = buf[..pos].to_vec();
            let mut rest = buf.split_off(pos + 2);
            if line.starts_with(b"$") && line != b"$-1" {
                let n: usize = match std::str::from_utf8(&line[1..])
                    .ok()
                    .and_then(|s| s.parse().ok())
                {
                    Some(n) => n,
                    None => return line,
                };
                while rest.len() < n + 2 {
                    match tokio::time::timeout_at(deadline, sock.read(&mut chunk)).await {
                        // EOF, IO error or timeout: return what arrived.
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                            let mut reply = line.clone();
                            reply.extend_from_slice(b"\r\n");
                            reply.extend_from_slice(&rest);
                            reply.extend_from_slice(b"<INCOMPLETE>");
                            return reply;
                        }
                        Ok(Ok(k)) => rest.extend_from_slice(&chunk[..k]),
                    }
                }
                let mut reply = line;
                reply.extend_from_slice(b"\r\n");
                reply.extend_from_slice(&rest[..n]);
                *buf = rest.split_off(n + 2);
                return reply;
            }
            *buf = rest;
            return line;
        }
        match tokio::time::timeout_at(deadline, sock.read(&mut chunk)).await {
            Ok(Ok(0)) => {
                let mut reply = buf.clone();
                reply.extend_from_slice(b"<EOF>");
                return reply;
            }
            Ok(Ok(k)) => buf.extend_from_slice(&chunk[..k]),
            Ok(Err(_)) => return b"<IO-ERR>".to_vec(),
            Err(_) => return b"<TIMEOUT>".to_vec(),
        }
    }
}

/// Connect, AUTH with `token`, run one command, return the raw command
/// reply (the AUTH reply is consumed and discarded). Connect failures are
/// returned as markers so poll loops can just retry.
pub async fn cmd_one_shot(addr: &str, token: &str, args: &[&[u8]]) -> Vec<u8> {
    let mut sock = match TcpStream::connect(addr).await {
        Ok(s) => s,
        Err(e) => return format!("<CONN-ERR {e}>").into_bytes(),
    };
    let auth = encode_cmd(&[b"AUTH", token.as_bytes()]);
    let cmd = encode_cmd(args);
    if sock.write_all(&auth).await.is_err() || sock.write_all(&cmd).await.is_err() {
        return b"<WRITE-ERR>".to_vec();
    }
    let mut buf: Vec<u8> = Vec::new();
    let _auth_reply = read_one(&mut sock, &mut buf).await;
    read_one(&mut sock, &mut buf).await
}

/// Connect and exchange raw bytes with no AUTH (pre-auth probes); returns
/// the first reply line/payload.
pub async fn raw_exchange(addr: &str, bytes: &[u8]) -> Vec<u8> {
    let mut sock = match TcpStream::connect(addr).await {
        Ok(s) => s,
        Err(e) => return format!("<CONN-ERR {e}>").into_bytes(),
    };
    if sock.write_all(bytes).await.is_err() {
        return b"<WRITE-ERR>".to_vec();
    }
    let mut buf: Vec<u8> = Vec::new();
    read_one(&mut sock, &mut buf).await
}

/// The reply to a bare AUTH (used for the explicit +OK assertion).
pub async fn auth_reply(addr: &str, token: &str) -> Vec<u8> {
    raw_exchange(addr, &encode_cmd(&[b"AUTH", token.as_bytes()])).await
}

/// Poll `raft nodes` on every node until one reports "[Leader]" (the label
/// refreshes from raft metrics within ~500ms); returns its index.
pub async fn wait_leader(nodes: &[ProcNode], secs: u64) -> usize {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last: Vec<Vec<u8>> = Vec::new();
    loop {
        for (i, n) in nodes.iter().enumerate() {
            let r = cmd_one_shot(&n.resp, TOKEN, &[b"raft", b"nodes"]).await;
            if contains_bytes(&r, b"[Leader]") {
                return i;
            }
            last.push(r);
        }
        assert!(
            Instant::now() < deadline,
            "no [Leader] in `raft nodes` within {secs}s; last replies {last:?}\n{}",
            all_ctx(nodes)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `CLUSTER INIT <resp-binds>` on the leader; must reply exactly `+done`.
pub async fn cluster_init(leader: &ProcNode, resp_binds: &[String]) {
    let instances = resp_binds.join(",");
    let r = cmd_one_shot(
        &leader.resp,
        TOKEN,
        &[b"cluster", b"init", instances.as_bytes()],
    )
    .await;
    assert_eq!(
        r,
        b"+done",
        "cluster init on leader (resp {}) failed\n{}",
        leader.resp,
        leader.ctx()
    );
}

/// Poll `cluster nodes` on EVERY node until every reply lists every bind
/// (topology sync is a 3s ticker, so allow for a few rounds).
pub async fn wait_cluster_nodes_list_all(nodes: &[ProcNode], binds: &[String], secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let mut all = true;
        for n in nodes {
            let r = cmd_one_shot(&n.resp, TOKEN, &[b"cluster", b"nodes"]).await;
            if !binds.iter().all(|b| contains_bytes(&r, b.as_bytes())) {
                all = false;
                break;
            }
        }
        if all {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "cluster nodes did not list every bind within {secs}s\n{}",
            all_ctx(nodes)
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Full cluster bring-up: node0 bootstraps and must be leading BEFORE any
/// joiner spawns (the HTTP /join is a single attempt, no retry), joiners
/// connect through node0's raft-http addr, then leader + `CLUSTER INIT` +
/// topology convergence. Returns the nodes and the leader index.
pub async fn start_cluster(dir: &Path, n: usize) -> (Vec<ProcNode>, usize) {
    let mut nodes = Vec::new();
    let mut first = spawn_node(dir, 0, true, None);
    // Generous poll windows: on a loaded CI box the binary's pebble open
    // (sync writes) and raft bootstrap can take well over 30s; the
    // child-exit fast-fail inside wait_resp_ready still catches real
    // startup crashes promptly.
    wait_resp_ready(&mut first, 90).await;
    nodes.push(first);
    let l0 = wait_leader(&nodes, 120).await;
    assert_eq!(l0, 0, "node0 must lead before joins\n{}", all_ctx(&nodes));

    let join = nodes[0].http.clone();
    for id in 1..n {
        let mut node = spawn_node(dir, id, false, Some(&join));
        wait_resp_ready(&mut node, 90).await;
        nodes.push(node);
    }
    let leader = wait_leader(&nodes, 120).await;
    let binds: Vec<String> = nodes.iter().map(|x| x.resp.clone()).collect();
    cluster_init(&nodes[leader], &binds).await;
    wait_cluster_nodes_list_all(&nodes, &binds, 90).await;
    (nodes, leader)
}

/// 3-node SQL cluster bring-up: bootstrap + 2 joiners with the MySQL and
/// sql_rpc planes enabled, CLUSTER INIT, and a converged `sql_nodes`
/// registry (self-registration is a 3s ticker: leaders self-write,
/// followers forward through /sql/nodes, so poll the raft-replicated
/// registry until every node shows a live sql_rpc bind). Returns the
/// nodes in spawn order; node0 is the bootstrap leader.
pub async fn start_sql_cluster(dir: &Path, n: usize) -> Vec<ProcNode> {
    let mut nodes = Vec::new();
    let mut first = spawn_node_sql(dir, 0, true, None);
    wait_resp_ready(&mut first, 30).await;
    wait_mysql_ready(&first, 15).await;
    nodes.push(first);
    assert_eq!(wait_leader(&nodes, 60).await, 0, "node0 must lead first");
    let join = nodes[0].http.clone();
    for id in 1..n {
        let mut node = spawn_node_sql(dir, id, false, Some(&join));
        wait_resp_ready(&mut node, 30).await;
        wait_mysql_ready(&node, 15).await;
        nodes.push(node);
    }
    let leader = wait_leader(&nodes, 60).await;
    let binds: Vec<String> = nodes.iter().map(|x| x.resp.clone()).collect();
    cluster_init(&nodes[leader], &binds).await;
    wait_cluster_nodes_list_all(&nodes, &binds, 30).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let reg = cmd_one_shot(&nodes[leader].resp, TOKEN, &[b"raft", b"get", b"sql_nodes"]).await;
        let ready = binds.iter().all(|b| contains_bytes(&reg, b.as_bytes()))
            && !contains_bytes(&reg, b"\"sql_rpc\":\"\"");
        if ready {
            return nodes;
        }
        assert!(
            Instant::now() < deadline,
            "registry never converged: {reg:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}
