//! `rdb standalone` e2e: one command, zero config, EVERY protocol front
//! up (RESP / MySQL / SQL-RPC / Kafka / RocksMQ / ES / S3 / Hrana / PGWire /
//! AMQP 0-9-1 + `/healthz` + `/readyz` + `/admin/backup`), stable token across
//! restarts with data intact, refusal to downgrade a multi-node cluster store,
//! and `--disable-legacy-raft` + `--unix-socket-dir` zero-Raft pure-local mode.

use crate::common;

use std::io::{Read as StdRead, Seek, SeekFrom};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::lite::text;
use common::{cmd_one_shot, contains_bytes};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

/// One `rdb standalone` child + everything the assertions need.
struct Standalone {
    child: Child,
    dir: PathBuf,
    stderr_path: PathBuf,
    host: String,
    port: u16,
}

impl Standalone {
    fn at(&self, off: u16) -> String {
        format!("{}:{}", self.host, self.port + off)
    }
    fn resp(&self) -> String {
        self.at(0)
    }
    fn token(&self) -> String {
        std::fs::read_to_string(self.dir.join("standalone_token"))
            .unwrap_or_default()
            .trim()
            .to_string()
    }
    fn stderr_tail(&self) -> String {
        let mut f = match std::fs::File::open(&self.stderr_path) {
            Ok(f) => f,
            Err(_) => return "<no stderr log>".to_string(),
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
        let mut s = String::new();
        let _ = f.read_to_string(&mut s);
        s
    }
    fn alive(&mut self, what: &str) {
        match self.child.try_wait() {
            Ok(None) => {}
            Ok(Some(st)) => panic!(
                "standalone exited during {what} (status {st})\n{}",
                self.stderr_tail()
            ),
            Err(e) => panic!("try_wait failed: {e}"),
        }
    }
    fn kill_now(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Standalone {
    fn drop(&mut self) {
        self.kill_now();
    }
}

fn spawn_standalone_with(
    dir: &Path,
    host: &str,
    port: u16,
    turso_dir: Option<&Path>,
    extra_args: &[&str],
) -> Standalone {
    std::fs::create_dir_all(dir).expect("mkdir");
    let stderr_path = dir.join("stderr.log");
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&stderr_path)
        .expect("stderr log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args(["standalone", "--host", host, "--port", &port.to_string()])
        .arg("--dir")
        .arg(dir)
        .args(extra_args);
    if let Some(t) = turso_dir {
        cmd.arg("--turso-db-dir").arg(t);
    }
    for k in [
        "RAFT_BOOTSTRAP",
        "RAFT_JOIN_ADDR",
        "RDB_BEACON",
        "RDB_DEBUG_REPL",
        "RUST_LOG",
    ] {
        cmd.env_remove(k);
    }
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn rdb standalone");
    Standalone {
        child,
        dir: dir.to_path_buf(),
        stderr_path,
        host: host.to_string(),
        port,
    }
}

fn spawn_standalone(dir: &Path, host: &str, port: u16, turso_dir: Option<&Path>) -> Standalone {
    spawn_standalone_with(dir, host, port, turso_dir, &[])
}

/// A base port with the whole +0..+13 derivation window free (14 ports covering
/// RESP, monitor, raft http, raft tcp, +4 gap, mysql, sql_rpc, kafka, rocksmq,
/// es, s3, hrana, pgwire, amqp) and never handed out before in this process.
fn free_port_block() -> u16 {
    for _ in 0..32 {
        let probe = TcpListener::bind("127.0.0.1:0").expect("probe bind");
        let port = probe.local_addr().expect("addr").port();
        drop(probe);
        let block: Vec<u16> = (0u16..=13).filter_map(|o| port.checked_add(o)).collect();
        let held: Vec<_> = block
            .iter()
            .filter_map(|p| TcpListener::bind(("127.0.0.1", *p)).ok())
            .collect();
        if held.len() != 14 || block.len() != 14 {
            continue;
        }
        drop(held);
        let mut fresh = true;
        for p in &block {
            fresh &= common::reserve_port(*p);
        }
        if fresh {
            return port;
        }
    }
    panic!("no free 14-port block on 127.0.0.1");
}

/// Poll until the token file exists and RESP answers PING after AUTH.
async fn wait_ready(s: &mut Standalone, secs: u64) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        s.alive("startup");
        let token = s.token();
        if !token.is_empty() {
            let r = cmd_one_shot(&s.resp(), &token, &[b"PING"]).await;
            if contains_bytes(&r, b"PONG") {
                return token;
            }
        }
        assert!(
            Instant::now() < deadline,
            "standalone not RESP-ready within {secs}s\n{}",
            s.stderr_tail()
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Minimal HTTP/1.1 request over TCP; returns `(status_line, body)`.
async fn http_req(
    addr: &str,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> (String, String) {
    let Ok(mut sock) = TcpStream::connect(addr).await else {
        return ("<CONN-ERR>".into(), String::new());
    };
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let payload = body.unwrap_or("");
    let ctype = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}{ctype}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    if sock.write_all(req.as_bytes()).await.is_err() {
        return ("<WRITE-ERR>".into(), String::new());
    }
    read_http_resp(&mut sock).await
}

async fn read_http_resp<S: tokio::io::AsyncRead + Unpin>(sock: &mut S) -> (String, String) {
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), sock.read_to_end(&mut buf)).await;
    let raw = String::from_utf8_lossy(&buf).into_owned();
    let status = raw.lines().next().unwrap_or("").to_string();
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

async fn http_status(addr: &str, path: &str, bearer: Option<&str>) -> String {
    http_req(addr, "GET", path, bearer, None).await.0
}

/// Minimal HTTP/1.1 request over Unix Domain Socket.
async fn unix_http_req(sock_path: &Path, path: &str, bearer: &str, body: &str) -> (String, String) {
    let Ok(mut sock) = UnixStream::connect(sock_path).await else {
        return ("<UDS-CONN-ERR>".into(), String::new());
    };
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {bearer}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if sock.write_all(req.as_bytes()).await.is_err() {
        return ("<UDS-WRITE-ERR>".into(), String::new());
    }
    read_http_resp(&mut sock).await
}

/// First bytes the MySQL wire front sends (greeting advertises mysql_native_password).
async fn mysql_greeting(addr: &str) -> Vec<u8> {
    let Ok(mut sock) = TcpStream::connect(addr).await else {
        return b"<CONN-ERR>".to_vec();
    };
    let mut buf = vec![0u8; 512];
    match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
        Ok(Ok(n)) => buf[..n].to_vec(),
        _ => Vec::new(),
    }
}

/// Kafka ApiVersions v0 bootstrap round; returns the raw reply.
async fn kafka_api_versions(addr: &str) -> Vec<u8> {
    let Ok(mut sock) = TcpStream::connect(addr).await else {
        return b"<CONN-ERR>".to_vec();
    };
    let corr = 0x5E2E_i32;
    let mut payload = Vec::new();
    payload.extend_from_slice(&18i16.to_be_bytes());
    payload.extend_from_slice(&0i16.to_be_bytes());
    payload.extend_from_slice(&corr.to_be_bytes());
    payload.extend_from_slice(&(-1i16).to_be_bytes());
    let mut req = (payload.len() as i32).to_be_bytes().to_vec();
    req.extend_from_slice(&payload);
    if sock.write_all(&req).await.is_err() {
        return b"<WRITE-ERR>".to_vec();
    }
    let mut buf = vec![0u8; 4096];
    match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
        Ok(Ok(n)) => buf[..n].to_vec(),
        _ => Vec::new(),
    }
}

/// PGWire v3 handshake: `SSLRequest` -> `'N'`, then `StartupMessage` -> `'R'` (MD5 auth).
async fn pgwire_handshake(addr: &str) -> (u8, Vec<u8>) {
    let Ok(mut sock) = TcpStream::connect(addr).await else {
        return (0, Vec::new());
    };
    let ssl_req: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];
    if sock.write_all(&ssl_req).await.is_err() {
        return (0, Vec::new());
    }
    let mut ssl_reply = [0u8; 1];
    if tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut ssl_reply))
        .await
        .is_err()
    {
        return (0, Vec::new());
    }
    let mut startup = Vec::new();
    let params = b"user\0root\0database\0default\0\0";
    let len = (8 + params.len()) as i32;
    startup.extend_from_slice(&len.to_be_bytes());
    startup.extend_from_slice(&196608i32.to_be_bytes());
    startup.extend_from_slice(params);
    if sock.write_all(&startup).await.is_err() {
        return (ssl_reply[0], Vec::new());
    }
    let mut buf = vec![0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    (ssl_reply[0], buf[..n].to_vec())
}

/// AMQP 0-9-1 protocol header -> server `Connection.Start` method frame.
async fn amqp_connection_start(addr: &str) -> Vec<u8> {
    let Ok(mut sock) = TcpStream::connect(addr).await else {
        return Vec::new();
    };
    if sock.write_all(b"AMQP\x00\x00\x09\x01").await.is_err() {
        return Vec::new();
    }
    let mut buf = vec![0u8; 512];
    match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await {
        Ok(Ok(n)) => buf[..n].to_vec(),
        _ => Vec::new(),
    }
}

/// Verify all 9 protocol planes + `/healthz` + `/readyz` + `/admin/backup` on one standalone node.
async fn probe_all_nine_protocols_and_control(
    s: &mut Standalone,
    token: &str,
    expected_mode: &str,
    snap_name: &str,
) {
    // 1. MySQL (+5)
    let greeting = mysql_greeting(&s.at(5)).await;
    assert!(
        contains_bytes(&greeting, b"mysql_native_password"),
        "mysql greeting: {greeting:?}\n{}",
        s.stderr_tail()
    );
    // 2. SQL-RPC (+6)
    assert!(TcpStream::connect(s.at(6)).await.is_ok(), "sql_rpc accepts");
    // 3. Kafka (+7)
    let kv = kafka_api_versions(&s.at(7)).await;
    assert!(kv.len() > 8, "kafka ApiVersions reply: {kv:?}");
    assert_eq!(kv[4..8], 0x5E2E_i32.to_be_bytes(), "corr echo: {kv:?}");
    // 4-6. RocksMQ (+8), ES (+9), S3 (+10)
    for (plane, addr) in [("es", s.at(9)), ("s3", s.at(10)), ("rocksmq", s.at(8))] {
        let anon = http_status(&addr, "/", None).await;
        assert!(anon.contains(" 401 "), "{plane} anon gate: {anon}");
        let authed = http_status(&addr, "/", Some(token)).await;
        assert!(!authed.contains(" 401 "), "{plane} token gate: {authed}");
    }
    // 7. Hrana (+11)
    let (h_st, _) = http_req(&s.at(11), "GET", "/health", None, None).await;
    assert!(h_st.contains(" 200 "), "hrana /health: {h_st}");
    let hrana_body = r#"{"requests":[{"type":"execute","stmt":{"sql":"SELECT 1"}}]}"#;
    let (h_anon, _) = http_req(&s.at(11), "POST", "/v2/pipeline", None, Some(hrana_body)).await;
    assert!(h_anon.contains(" 401 "), "hrana anon gate: {h_anon}");
    let (h_ok, h_resp) = http_req(
        &s.at(11),
        "POST",
        "/v2/pipeline",
        Some(token),
        Some(hrana_body),
    )
    .await;
    assert!(
        h_ok.contains(" 200 "),
        "hrana pipeline: {h_ok} body={h_resp}"
    );
    assert!(h_resp.contains("\"1\""), "hrana SELECT 1: {h_resp}");
    // 8. PGWire (+12)
    let (ssl_byte, pg_msg) = pgwire_handshake(&s.at(12)).await;
    assert_eq!(ssl_byte, b'N', "pgwire SSLRequest must answer N");
    assert!(
        pg_msg.len() >= 9 && pg_msg[0] == b'R' && pg_msg[5..9] == 5u32.to_be_bytes(),
        "pgwire AuthenticationMD5Password expected: {pg_msg:?}"
    );
    // 9. AMQP 0-9-1 (+13)
    let amqp = amqp_connection_start(&s.at(13)).await;
    assert!(
        amqp.len() >= 11 && amqp[0] == 1 && amqp[7..11] == [0, 10, 0, 10],
        "amqp Connection.Start expected: {amqp:?}"
    );

    // Monitor (+2): /metrics; Control plane (+3): /healthz, /readyz, /admin/backup
    let (m_st, _) = http_req(&s.at(2), "GET", "/metrics", None, None).await;
    assert!(m_st.contains(" 200 "), "/metrics: {m_st}");

    let ctrl = s.at(3);
    let (hz_st, hz_body) = http_req(&ctrl, "GET", "/healthz", None, None).await;
    assert!(hz_st.contains(" 200 "), "/healthz: {hz_st} {hz_body}");
    assert!(
        hz_body.contains("\"status\":\"ok\"") && hz_body.contains(expected_mode),
        "{hz_body}"
    );

    let (rz_st, rz_body) = http_req(&ctrl, "GET", "/readyz", None, None).await;
    assert!(rz_st.contains(" 200 "), "/readyz: {rz_st} {rz_body}");
    assert!(
        rz_body.contains("\"ready\":true") && rz_body.contains("\"watermark\""),
        "{rz_body}"
    );

    let b_url = format!("/admin/backup?dest={snap_name}");
    assert!(http_req(&ctrl, "POST", &b_url, None, None)
        .await
        .0
        .contains(" 401 "));
    for bad in ["../escape", "..%2Fescape", "/etc/passwd"] {
        let u = format!("/admin/backup?dest={bad}");
        assert!(http_req(&ctrl, "POST", &u, Some(token), None)
            .await
            .0
            .contains(" 400 "));
    }
    let (b_200, b_body) = http_req(&ctrl, "POST", &b_url, Some(token), None).await;
    assert!(b_200.contains(" 200 "), "backup ok: {b_200} {b_body}");
    let parsed: serde_json::Value = serde_json::from_str(&b_body).expect("backup json");
    assert_eq!(parsed["ok"], serde_json::Value::Bool(true));
    let dest_dir = parsed["dest_dir"].as_str().expect("dest_dir string");
    assert!(
        Path::new(dest_dir).join("wal").is_dir()
            || Path::new(dest_dir).join("MANIFEST").exists()
            || Path::new(dest_dir).join("CURRENT").exists(),
        "checkpoint manifest missing at {dest_dir}"
    );
    s.alive("protocol and control probes");
}

#[tokio::test]
async fn standalone_boots_every_protocol_and_restarts_idempotently() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path().join("data");
    let port = free_port_block();
    let mut s = spawn_standalone(&data, "127.0.0.1", port, None);
    let token = wait_ready(&mut s, 90).await;
    let resp = s.resp();

    // RESP data plane.
    assert_eq!(
        text(&cmd_one_shot(&resp, &token, &[b"SET", b"k", b"v"]).await),
        "+OK",
        "{}",
        s.stderr_tail()
    );
    assert_eq!(
        text(&cmd_one_shot(&resp, &token, &[b"GET", b"k"]).await),
        "$1\r\nv"
    );

    // Auto topology: CLUSTER INFO/NODES answer with NO manual CLUSTER INIT.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let info = text(&cmd_one_shot(&resp, &token, &[b"cluster", b"info"]).await);
        if info.contains("cluster_state:true") {
            break;
        }
        s.alive("topology seed");
        assert!(
            Instant::now() < deadline,
            "cluster never became ready\n{info}\n{}",
            s.stderr_tail()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let nodes = text(&cmd_one_shot(&resp, &token, &[b"cluster", b"nodes"]).await);
    assert!(contains_bytes(nodes.as_bytes(), b"myself,"), "{nodes}");
    assert!(contains_bytes(nodes.as_bytes(), b"0-16383"), "{nodes}");

    // All 9 protocol planes + /healthz + /readyz + /admin/backup.
    let expected_mode = if cfg!(feature = "legacy-raft") {
        "cluster"
    } else {
        "standalone_no_raft"
    };
    probe_all_nine_protocols_and_control(&mut s, &token, expected_mode, "snap1").await;

    // Restart idempotence: same dir + port -> same token, data intact.
    s.kill_now();
    let mut s2 = spawn_standalone(&data, "127.0.0.1", port, None);
    let token2 = wait_ready(&mut s2, 90).await;
    assert_eq!(token2, token, "token must survive restart");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let got = text(&cmd_one_shot(&resp, &token, &[b"GET", b"k"]).await);
        if got == "$1\r\nv" {
            break;
        }
        s2.alive("post-restart GET");
        assert!(
            Instant::now() < deadline,
            "data lost after restart\n{got}\n{}",
            s2.stderr_tail()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let info = text(&cmd_one_shot(&resp, &token, &[b"cluster", b"info"]).await);
    assert!(info.contains("cluster_state:true"), "{info}");
    s2.alive("end");
}

#[tokio::test]
async fn standalone_disable_legacy_raft_with_unix_socket_and_backup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path().join("data");
    let sock_dir = dir.path().join("run");
    let port = free_port_block();
    let sock_arg = sock_dir.to_string_lossy().into_owned();
    let extra = ["--disable-legacy-raft", "--unix-socket-dir", &sock_arg];

    let mut s = spawn_standalone_with(&data, "127.0.0.1", port, None, &extra);
    let token = wait_ready(&mut s, 30).await;
    let resp = s.resp();

    assert_eq!(
        text(&cmd_one_shot(&resp, &token, &[b"SET", b"nr_k", b"nr_v"]).await),
        "+OK"
    );
    assert_eq!(
        text(&cmd_one_shot(&resp, &token, &[b"GET", b"nr_k"]).await),
        "$4\r\nnr_v"
    );

    probe_all_nine_protocols_and_control(&mut s, &token, "standalone_no_raft", "nr_snap").await;

    // Verify 0600 Unix Domain Socket serves Hrana SQL directly without TCP.
    let sock_path = sock_dir.join("rdb.sock");
    let meta = std::fs::symlink_metadata(&sock_path).expect("rdb.sock exists");
    assert_eq!(meta.permissions().mode() & 0o777, 0o600, "UDS must be 0600");
    let uds_sql = r#"{"requests":[{"type":"execute","stmt":{"sql":"SELECT 42"}}]}"#;
    let (uds_st, uds_body) = unix_http_req(&sock_path, "/v2/pipeline", &token, uds_sql).await;
    assert!(uds_st.contains(" 200 "), "uds hrana: {uds_st} {uds_body}");
    assert!(uds_body.contains("\"42\""), "uds SELECT 42: {uds_body}");

    // Restart in zero-Raft mode: token and data persist cleanly.
    s.kill_now();
    let mut s2 = spawn_standalone_with(&data, "127.0.0.1", port, None, &extra);
    let token2 = wait_ready(&mut s2, 30).await;
    assert_eq!(token2, token);
    assert_eq!(
        text(&cmd_one_shot(&resp, &token, &[b"GET", b"nr_k"]).await),
        "$4\r\nnr_v"
    );
    s2.alive("zero-raft restart end");
}

#[cfg(feature = "legacy-raft")]
#[tokio::test]
async fn standalone_refuses_to_downgrade_a_multi_node_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut nodes, _) = common::start_cluster(dir.path(), 2).await;
    let node0_resp = nodes[0].resp.clone();
    let node0_dir = nodes[0].dir.clone();
    for n in nodes.iter_mut() {
        n.kill_now();
    }
    drop(nodes);
    let (host, port) = node0_resp.rsplit_once(':').expect("host:port");
    let port: u16 = port.parse().expect("port");

    let mut s = spawn_standalone(&node0_dir, host, port, None);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(st) = s.child.try_wait().expect("try_wait") {
            assert_eq!(st.code(), Some(1), "refuse exit code\n{}", s.stderr_tail());
            let tail = s.stderr_tail();
            assert!(tail.contains("refusing to start"), "{tail}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "standalone did not refuse the multi-node store\n{}",
            s.stderr_tail()
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[cfg(feature = "turso-engine")]
#[tokio::test]
async fn standalone_boots_turso_engine_with_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path().join("data");
    let turso_dir = dir.path().join("tursodb");
    let port = free_port_block();
    let mut s = spawn_standalone(&data, "127.0.0.1", port, Some(&turso_dir));
    let token = wait_ready(&mut s, 30).await;

    let mysql_port = s.port + 5;
    let opts = || {
        mysql_async::OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(mysql_port)
            .user(Some("root"))
            .pass(Some(token.as_str()))
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut c = loop {
        match mysql_async::Conn::new(opts()).await {
            Ok(c) => break c,
            Err(mysql_async::Error::Io(_)) if Instant::now() < deadline => {
                s.alive("mysql connect");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => panic!("mysql connect: {e}\n{}", s.stderr_tail()),
        }
    };
    common::mysql::ddl(&mut c, "CREATE DATABASE turso_flag").await;
    common::mysql::run(&mut c, "USE turso_flag").await;
    common::mysql::ddl(&mut c, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").await;
    common::mysql::run(&mut c, "INSERT INTO t VALUES (1, 'hello-turso')").await;
    assert_eq!(
        common::mysql::rows(&mut c, "SELECT v FROM t WHERE id = 1").await,
        vec![vec![common::mysql::s("hello-turso")]]
    );
    assert!(
        turso_dir.join("turso_flag.db").exists(),
        "turso library file missing\n{}",
        s.stderr_tail()
    );
    s.alive("end");
}
