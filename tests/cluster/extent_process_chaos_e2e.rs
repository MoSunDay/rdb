//! Real OS multi-process `rdb standalone` Extent Data Plane + SIGKILL/SIGTERM chaos E2E (`25-2`).

use crate::common;

use std::io::{Read as StdRead, Seek, SeekFrom, Write as StdWrite};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{cmd_one_shot, contains_bytes};
use lapin::options::*;
use lapin::types::FieldTable;
use lapin::{BasicProperties, Confirmation, Connection, ConnectionProperties};
use rdb::kafka::frame::{put_array_len, put_bytes, put_i16, put_i32, put_i64, put_string, Reader};
use rdb::kafka::record::{build_batch, BatchRecord};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct ExtentProc {
    child: Child,
    dir: PathBuf,
    stderr_path: PathBuf,
    port: u16,
    extent_port: u16,
    node_id: u64,
    peers_arg: String,
}

impl Drop for ExtentProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn proc_addr(p: &ExtentProc, off: u16) -> String { format!("127.0.0.1:{}", p.port + off) }

fn proc_token(p: &ExtentProc) -> String {
    std::fs::read_to_string(p.dir.join("standalone_token")).unwrap_or_default().trim().to_string()
}

fn proc_stderr_tail(p: &ExtentProc) -> String {
    let Ok(mut f) = std::fs::File::open(&p.stderr_path) else { return "<no stderr>".into(); };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut s = String::new();
    let _ = f.read_to_string(&mut s);
    s
}

fn proc_kill_sigkill(p: &mut ExtentProc) {
    let _ = p.child.kill();
    let _ = p.child.wait();
}

async fn proc_sigterm_wait_zero(p: &mut ExtentProc) -> i32 {
    let pid = p.child.id();
    assert!(Command::new("kill").args(["-TERM", &pid.to_string()]).status().expect("kill").success());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(ex) = p.child.try_wait().expect("try_wait") { return ex.code().unwrap_or(-1); }
        assert!(Instant::now() < deadline, "SIGTERM timeout\n{}", proc_stderr_tail(p));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn reserve_port_block() -> u16 {
    for _ in 0..64 {
        let l = StdTcpListener::bind("127.0.0.1:0").expect("probe");
        let base = l.local_addr().expect("addr").port();
        drop(l);
        let blk: Vec<u16> = (0u16..=13).filter_map(|o| base.checked_add(o)).collect();
        if blk.len() != 14 { continue; }
        let held: Vec<_> = blk.iter().filter_map(|p| StdTcpListener::bind(("127.0.0.1", *p)).ok()).collect();
        if held.len() != 14 { continue; }
        drop(held);
        if blk.iter().all(|p| common::reserve_port(*p)) { return base; }
    }
    panic!("failed reserving 14-port block");
}

fn reserve_single_port() -> u16 {
    for _ in 0..64 {
        let l = StdTcpListener::bind("127.0.0.1:0").expect("probe");
        let p = l.local_addr().expect("addr").port();
        drop(l);
        if common::reserve_port(p) { return p; }
    }
    panic!("failed reserving extent port");
}

fn spawn_extent_proc(dir: &Path, port: u16, extent_port: u16, node_id: u64, peers_arg: &str) -> ExtentProc {
    std::fs::create_dir_all(dir).expect("mkdir node");
    let stderr_path = dir.join("stderr.log");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(&stderr_path).expect("log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args([
        "standalone", "--host", "127.0.0.1", "--port", &port.to_string(),
        "--disable-legacy-raft",
        "--extent-bind", &format!("127.0.0.1:{extent_port}"),
        "--extent-node-id", &node_id.to_string(),
        "--extent-peers", peers_arg,
        "--extent-ec-scheme", "rs4+2",
        "--extent-gc-interval-ms", "150",
    ])
    .arg("--dir").arg(dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RDB_DEBUG_REPL", "RUST_LOG"] {
        cmd.env_remove(k);
    }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn rdb");
    ExtentProc { child, dir: dir.to_path_buf(), stderr_path, port, extent_port, node_id, peers_arg: peers_arg.into() }
}

fn respawn_extent_proc(p: &mut ExtentProc) {
    proc_kill_sigkill(p);
    *p = spawn_extent_proc(&p.dir, p.port, p.extent_port, p.node_id, &p.peers_arg);
}

async fn http_call(addr: &str, method: &str, path: &str, bearer: Option<&str>, extra: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let Ok(mut sock) = TcpStream::connect(addr).await else { return (0, Vec::new()); };
    let _ = sock.set_nodelay(true);
    let auth = bearer.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}{extra}Content-Length: {}\r\n\r\n",
        body.len()
    );
    if sock.write_all(head.as_bytes()).await.is_err() || (!body.is_empty() && sock.write_all(body).await.is_err()) {
        return (0, Vec::new());
    }
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(8), sock.read_to_end(&mut raw)).await;
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { return (0, Vec::new()); };
    let st = String::from_utf8_lossy(&raw[..pos])
        .split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    (st, raw[pos + 4..].to_vec())
}

async fn wait_proc_ready(p: &mut ExtentProc) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(Some(ex)) = p.child.try_wait() {
            panic!("node {} exited early ({ex})\n{}", p.node_id, proc_stderr_tail(p));
        }
        let tok = proc_token(p);
        if !tok.is_empty() {
            let pong = cmd_one_shot(&proc_addr(p, 0), &tok, &[b"PING"]).await;
            let (ms, mb) = http_call(&proc_addr(p, 2), "GET", "/metrics", None, "", &[]).await;
            let (rs, rb) = http_call(&proc_addr(p, 3), "GET", "/readyz", None, "", &[]).await;
            if contains_bytes(&pong, b"PONG")
                && ms == 200 && String::from_utf8_lossy(&mb).contains("rdb_extent_total")
                && rs == 200 && String::from_utf8_lossy(&rb).contains("\"ready\":true")
                && TcpStream::connect(format!("127.0.0.1:{}", p.extent_port)).await.is_ok()
            {
                return tok;
            }
        }
        assert!(Instant::now() < deadline, "node {} not ready\n{}", p.node_id, proc_stderr_tail(p));
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

async fn hrana_sql(addr: &str, tok: &str, sql: &str) -> String {
    let payload = serde_json::json!({ "requests": [{ "type": "execute", "stmt": { "sql": sql } }] }).to_string();
    let (st, body) = http_call(addr, "POST", "/v2/pipeline", Some(tok), "Content-Type: application/json\r\n", payload.as_bytes()).await;
    let txt = String::from_utf8_lossy(&body).into_owned();
    assert!(st == 200 && !txt.contains("\"type\":\"error\""), "hrana SQL error ({sql}): {st} {txt}");
    txt
}

async fn kafka_rpc(sock: &mut TcpStream, api_key: i16, ver: i16, corr: i32, body: &[u8]) -> Vec<u8> {
    let mut req = Vec::with_capacity(body.len() + 16);
    put_i16(&mut req, api_key); put_i16(&mut req, ver); put_i32(&mut req, corr); put_string(&mut req, "e2e");
    req.extend_from_slice(body);
    sock.write_all(&(req.len() as u32).to_be_bytes()).await.expect("klen");
    sock.write_all(&req).await.expect("kreq");
    let mut lb = [0u8; 4];
    sock.read_exact(&mut lb).await.expect("krl");
    let mut resp = vec![0u8; i32::from_be_bytes(lb) as usize];
    sock.read_exact(&mut resp).await.expect("krb");
    let mut r = Reader::new(&resp);
    assert_eq!(r.i32(), Some(corr));
    resp[r.pos()..].to_vec()
}

async fn kafka_connect_auth(addr: &str, tok: &str) -> TcpStream {
    let mut sock = TcpStream::connect(addr).await.expect("connect kafka");
    let mut hs = Vec::new();
    put_string(&mut hs, "PLAIN");
    assert_eq!(Reader::new(&kafka_rpc(&mut sock, 17, 1, 1, &hs).await).i16(), Some(0));
    let mut ab = Vec::new();
    put_bytes(&mut ab, format!("authz\0user\0{tok}").as_bytes());
    assert_eq!(Reader::new(&kafka_rpc(&mut sock, 36, 1, 2, &ab).await).i16(), Some(0));
    sock
}

async fn kafka_create_and_produce(addr: &str, tok: &str, topic: &str, count: usize) {
    let mut sock = kafka_connect_auth(addr, tok).await;
    let mut ct = Vec::new();
    put_array_len(&mut ct, 1); put_string(&mut ct, topic); put_i32(&mut ct, 1); put_i16(&mut ct, 1);
    put_array_len(&mut ct, 0); put_array_len(&mut ct, 0); put_i32(&mut ct, 5_000);
    let _ = kafka_rpc(&mut sock, 19, 0, 3, &ct).await;
    for i in 0..count {
        let batch = build_batch(0, 1_700_000_000_000 + i as i64, &[
            BatchRecord { key: Some(b"k"), value: Some(format!("chaos-msg-{i}").as_bytes()), timestamp_delta: 0, headers: vec![] },
        ]);
        let mut pb = Vec::new();
        put_i16(&mut pb, -1); put_i32(&mut pb, 5_000); put_array_len(&mut pb, 1);
        put_string(&mut pb, topic); put_array_len(&mut pb, 1); put_i32(&mut pb, 0);
        put_i32(&mut pb, batch.len() as i32); pb.extend_from_slice(&batch);
        let pr = kafka_rpc(&mut sock, 0, 2, 10 + i as i32, &pb).await;
        let mut r = Reader::new(&pr);
        assert_eq!(r.array_len().flatten(), Some(1));
        assert_eq!(r.string().as_deref(), Some(topic));
        assert_eq!(r.array_len().flatten(), Some(1));
        assert_eq!(r.i32(), Some(0));
        assert_eq!(r.i16(), Some(0), "Kafka Produce error on msg {i}");
    }
}

async fn kafka_list_end_offset(addr: &str, tok: &str, topic: &str) -> i64 {
    let mut sock = kafka_connect_auth(addr, tok).await;
    let mut lb = Vec::new();
    put_i32(&mut lb, -1); put_array_len(&mut lb, 1); put_string(&mut lb, topic);
    put_array_len(&mut lb, 1); put_i32(&mut lb, 0); put_i64(&mut lb, -1);
    let resp = kafka_rpc(&mut sock, 2, 1, 99, &lb).await;
    let mut r = Reader::new(&resp);
    assert_eq!((r.array_len().flatten(), r.string().as_deref()), (Some(1), Some(topic)));
    assert_eq!((r.array_len().flatten(), r.i32(), r.i16()), (Some(1), Some(0), Some(0)));
    let _ts = r.i64().expect("ts");
    r.i64().expect("end_offset")
}

fn ext_files(dir: &Path) -> Vec<(PathBuf, u64)> {
    let mut out: Vec<_> = std::fs::read_dir(dir.join("extents")).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
        .filter_map(|e| e.metadata().ok().map(|m| (e.path(), m.len()))).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn parse_prom_metric(metrics: &str, key: &str) -> Option<f64> {
    metrics.lines().find(|l| !l.starts_with('#') && l.starts_with(key))
        .and_then(|l| l.split_whitespace().last()).and_then(|v| v.parse::<f64>().ok())
}

#[tokio::test]
async fn extent_process_chaos_e2e_sigkill_torn_tail_sigterm_and_metrics() {
    let root = tempfile::tempdir().expect("tempdir");
    let ports = [reserve_port_block(), reserve_port_block(), reserve_port_block()];
    let eports = [reserve_single_port(), reserve_single_port(), reserve_single_port()];
    let peers = format!(
        "1=127.0.0.1:{}@rack-1,2=127.0.0.1:{}@rack-2,3=127.0.0.1:{}@rack-3",
        eports[0], eports[1], eports[2]
    );
    let mut n1 = spawn_extent_proc(&root.path().join("n1"), ports[0], eports[0], 1, &peers);
    let mut n2 = spawn_extent_proc(&root.path().join("n2"), ports[1], eports[1], 2, &peers);
    let mut n3 = spawn_extent_proc(&root.path().join("n3"), ports[2], eports[2], 3, &peers);
    let (tok1, tok2, tok3) = (
        wait_proc_ready(&mut n1).await, wait_proc_ready(&mut n2).await, wait_proc_ready(&mut n3).await,
    );

    // 1. Real TCP writes across S3 (Inline + 96 KiB 3-replica Extent), Kafka, AMQP, SQL, RESP.
    assert_eq!(http_call(&proc_addr(&n1, 10), "PUT", "/chaos-bkt", Some(&tok1), "", &[]).await.0, 200);
    let inl = vec![0x33u8; 4096];
    assert_eq!(http_call(&proc_addr(&n1, 10), "PUT", "/chaos-bkt/inl-1", Some(&tok1), "", &inl).await.0, 200);
    let big_pre: Vec<u8> = (0..96 * 1024usize).map(|i| ((i * 29 + 7) % 251) as u8).collect();
    assert_eq!(http_call(&proc_addr(&n1, 10), "PUT", "/chaos-bkt/big-pre", Some(&tok1), "", &big_pre).await.0, 200);
    let (e1_pre, e2_pre, e3_pre) = (ext_files(&n1.dir), ext_files(&n2.dir), ext_files(&n3.dir));
    assert!(!e1_pre.is_empty() && !e2_pre.is_empty() && !e3_pre.is_empty(), "all 3 OS processes must hold .ext replicas");

    kafka_create_and_produce(&proc_addr(&n2, 7), &tok2, "chaos-events", 3).await;
    {
        let uri = format!("amqp://guest:{tok2}@{}/%2f?heartbeat=5", proc_addr(&n2, 13));
        let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin conn");
        let ch = conn.create_channel().await.expect("ch");
        ch.confirm_select(ConfirmSelectOptions::default()).await.expect("confirm");
        ch.queue_declare("q.chaos".into(), QueueDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.expect("qdecl");
        for i in 0..4u8 {
            let ack = ch.basic_publish("".into(), "q.chaos".into(), BasicPublishOptions::default(), format!("amqp-dur-{i}").as_bytes(), BasicProperties::default().with_delivery_mode(2)).await.expect("pub").await.expect("ack");
            assert_eq!(ack, Confirmation::Ack(None));
        }
    }
    hrana_sql(&proc_addr(&n1, 11), &tok1, "CREATE TABLE chaos_t (id INTEGER PRIMARY KEY, v TEXT)").await;
    hrana_sql(&proc_addr(&n1, 11), &tok1, "INSERT INTO chaos_t VALUES (1, 'n1-pre')").await;
    hrana_sql(&proc_addr(&n2, 11), &tok2, "CREATE TABLE chaos_t (id INTEGER PRIMARY KEY, v TEXT)").await;
    hrana_sql(&proc_addr(&n2, 11), &tok2, "INSERT INTO chaos_t VALUES (2, 'n2-pre-kill')").await;
    assert!(contains_bytes(&cmd_one_shot(&proc_addr(&n2, 0), &tok2, &[b"SET", b"rk", b"rv-pre"]).await, b"OK"));

    // ES dense_vector + knn on node 1 persists RDBHNSW2 SQ8 snapshot directly onto 3-replica Extent Store!
    let es_map = br#"{"mappings":{"properties":{"t":{"type":"text"},"v":{"type":"dense_vector","dims":4,"similarity":"cosine"}}}}"#;
    assert_eq!(http_call(&proc_addr(&n1, 9), "PUT", "/es-ext", Some(&tok1), "Content-Type: application/json\r\n", es_map).await.0, 200);
    for chunk in 0..2usize {
        let mut bulk = String::with_capacity(140_000);
        for i in 0..2048usize {
            let id = chunk * 2048 + i;
            let (a, b) = if id == 0 { (1.0, 0.0) } else { (0.01, (id % 97) as f32 + 1.0) };
            bulk.push_str(&format!("{{\"index\":{{\"_index\":\"es-ext\",\"_id\":\"d{id}\"}}}}\n{{\"t\":\"x\",\"v\":[{a},{b},0,0]}}\n"));
        }
        assert_eq!(http_call(&proc_addr(&n1, 9), "POST", "/_bulk", Some(&tok1), "Content-Type: application/x-ndjson\r\n", bulk.as_bytes()).await.0, 200);
    }
    let es_knn = br#"{"knn":{"field":"v","query_vector":[1,0,0,0],"k":1,"num_candidates":4}}"#;
    let (ks, kb) = http_call(&proc_addr(&n1, 9), "POST", "/es-ext/_search", Some(&tok1), "Content-Type: application/json\r\n", es_knn).await;
    assert!(ks == 200 && String::from_utf8_lossy(&kb).contains("d0"), "es knn via ExtentRuntime failed: {ks}");
    let (e1_all, e2_all, e3_all) = (ext_files(&n1.dir), ext_files(&n2.dir), ext_files(&n3.dir));
    assert!(e1_all.len() >= 4 && e2_all.len() >= 4 && e3_all.len() >= 4, "S3+Kafka+AMQP+HNSW must each create distinct .ext replicas: n1={} n2={} n3={}", e1_all.len(), e2_all.len(), e3_all.len());

    // 2. Real OS SIGKILL on node 2 -> nodes 1 & 3 keep serving RPO=0 quorum reads & writes!
    proc_kill_sigkill(&mut n2);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(http_call(&proc_addr(&n1, 10), "GET", "/chaos-bkt/inl-1", Some(&tok1), "", &[]).await, (200, inl.clone()));
    assert_eq!(http_call(&proc_addr(&n1, 10), "GET", "/chaos-bkt/big-pre", Some(&tok1), "", &[]).await, (200, big_pre.clone()));
    assert_eq!(http_call(&proc_addr(&n1, 10), "GET", "/chaos-bkt/big-pre", Some(&tok1), "Range: bytes=4096-12287\r\n", &[]).await, (206, big_pre[4096..=12287].to_vec()));
    let big_outage: Vec<u8> = (0..96 * 1024usize).map(|i| ((i * 53 + 11) % 251) as u8).collect();
    assert_eq!(http_call(&proc_addr(&n1, 10), "PUT", "/chaos-bkt/big-outage", Some(&tok1), "", &big_outage).await.0, 200);
    assert_eq!(http_call(&proc_addr(&n1, 10), "GET", "/chaos-bkt/big-outage", Some(&tok1), "", &[]).await, (200, big_outage.clone()));
    hrana_sql(&proc_addr(&n3, 11), &tok3, "CREATE TABLE alive_t (id INTEGER PRIMARY KEY)").await;
    hrana_sql(&proc_addr(&n3, 11), &tok3, "INSERT INTO alive_t VALUES (3)").await;

    // 3. Inject 23B torn tail on node 2's .ext, respawn node 2 -> verify truncation + RPO=0 recovery!
    let (torn_path, clean_len) = e2_pre[0].clone();
    std::fs::OpenOptions::new().append(true).open(&torn_path).expect("torn").write_all(&[0xDEu8; 23]).expect("w");
    assert_eq!(std::fs::metadata(&torn_path).unwrap().len(), clean_len + 23);

    respawn_extent_proc(&mut n2);
    let tok2_re = wait_proc_ready(&mut n2).await;
    assert_eq!(tok2_re, tok2);
    assert_eq!(std::fs::metadata(&torn_path).unwrap().len(), clean_len, "torn .ext tail must truncate on restart");
    assert!(hrana_sql(&proc_addr(&n2, 11), &tok2_re, "SELECT v FROM chaos_t WHERE id=2").await.contains("n2-pre-kill"));
    assert!(contains_bytes(&cmd_one_shot(&proc_addr(&n2, 0), &tok2_re, &[b"GET", b"rk"]).await, b"rv-pre"));
    assert_eq!(kafka_list_end_offset(&proc_addr(&n2, 7), &tok2_re, "chaos-events").await, 3);
    {
        let uri = format!("amqp://guest:{tok2_re}@{}/%2f?heartbeat=5", proc_addr(&n2, 13));
        let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin re");
        let ch = conn.create_channel().await.expect("ch re");
        for i in 0..4u8 {
            let msg = ch.basic_get("q.chaos".into(), BasicGetOptions { no_ack: true }).await.expect("get").expect("some");
            assert_eq!(msg.data, format!("amqp-dur-{i}").as_bytes());
        }
    }
    tokio::time::sleep(Duration::from_millis(260)).await;
    let n2_b0: u64 = ext_files(&n2.dir).iter().map(|(_, l)| *l).sum();
    let big_post: Vec<u8> = (0..96 * 1024usize).map(|i| ((i * 71 + 19) % 251) as u8).collect();
    assert_eq!(http_call(&proc_addr(&n1, 10), "PUT", "/chaos-bkt/big-post", Some(&tok1), "", &big_post).await.0, 200);
    assert_eq!(http_call(&proc_addr(&n1, 10), "GET", "/chaos-bkt/big-post", Some(&tok1), "", &[]).await, (200, big_post.clone()));
    let n2_b1: u64 = ext_files(&n2.dir).iter().map(|(_, l)| *l).sum();
    assert!(n2_b1 > n2_b0, "restarted node 2 must resume receiving Extent replicas");

    // 4. Real OS SIGTERM on node 3 -> graceful exit code 0!
    let n3_exit = proc_sigterm_wait_zero(&mut n3).await;
    assert_eq!(n3_exit, 0, "node 3 must exit 0 on SIGTERM\n{}", proc_stderr_tail(&n3));

    // 5. Verify Prometheus /metrics (rdb_extent_*) + /healthz + /readyz on node 1 & restarted node 2.
    tokio::time::sleep(Duration::from_millis(220)).await;
    let (m1_st, m1_b) = http_call(&proc_addr(&n1, 2), "GET", "/metrics", None, "", &[]).await;
    let m1 = String::from_utf8_lossy(&m1_b);
    assert_eq!(m1_st, 200);
    for k in [
        "rdb_extent_total{state=\"open\"}", "rdb_extent_total{state=\"sealed\"}",
        "rdb_extent_ec_striped_total", "rdb_extent_live_bytes", "rdb_extent_dead_bytes",
        "rdb_extent_gc_runs_total", "rdb_extent_gc_reclaimed_total",
    ] {
        assert!(m1.contains(k), "missing Prometheus metric {k}");
    }
    let live_b = parse_prom_metric(&m1, "rdb_extent_live_bytes").unwrap_or(0.0);
    let gc_runs = parse_prom_metric(&m1, "rdb_extent_gc_runs_total").unwrap_or(0.0);
    assert!(live_b >= (3 * 96 * 1024) as f64 && gc_runs >= 1.0, "live={live_b}, gc_runs={gc_runs}");
    let (hz_st, hz_b) = http_call(&proc_addr(&n1, 3), "GET", "/healthz", None, "", &[]).await;
    let (rz_st, rz_b) = http_call(&proc_addr(&n1, 3), "GET", "/readyz", None, "", &[]).await;
    assert!(hz_st == 200 && String::from_utf8_lossy(&hz_b).contains("\"status\":\"ok\""));
    assert!(rz_st == 200 && String::from_utf8_lossy(&rz_b).contains("\"ready\":true"));

    if let Ok(path) = std::env::var("RDB_25_2_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "25-2", "ok": true, "nodes_spawned": 3, "ec_scheme": "rs4+2",
            "sigkill_outage_quorum_write_ok": true, "torn_tail_truncated_bytes": 23,
            "node2_restart_rpo_zero": {
                "sql_recovered": true, "resp_recovered": true, "kafka_end_offset": 3,
                "amqp_durable_recovered": 4, "extent_replication_resumed": true,
                "n2_ext_bytes_before": n2_b0, "n2_ext_bytes_after": n2_b1
            },
            "node3_sigterm_exit_code": n3_exit,
            "metrics": { "rdb_extent_live_bytes": live_b, "rdb_extent_gc_runs_total": gc_runs },
            "healthz_ok": true, "readyz_ok": true
        });
        if let Some(par) = Path::new(&path).parent() { let _ = std::fs::create_dir_all(par); }
        std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&ev).unwrap())).expect("ev");
    }
}
