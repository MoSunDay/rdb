//! Real 3-OS-process `rdb standalone --extent-bind` full-protocol boundary & SIGKILL chaos E2E (`28-2`):
//! 1. S3: SIGKILL mid-Multipart -> restart -> AbortMultipartUpload + GC, 304/412/416/400 & 8-way CAS
//! 2. Kafka <-> ExtentRuntime: SASL PLAIN, InitProducerId(22) idempotence, Join/Sync/Heartbeat/Commit/Fetch,
//!    DeleteRecords(21), 3-node `.ext` replication & `CF_KV` zero payload leak
//! 3. AMQP (`lapin` v4) <-> ExtentRuntime: basic_qos(1), basic_nack->DLX, TTL, Tx commit/rollback & SIGKILL redelivery

use std::io::{Read as StdRead, Seek, SeekFrom};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::{self, cmd_one_shot, contains_bytes};
use futures::StreamExt;
use lapin::options::*;
use lapin::types::{AMQPValue, FieldTable, LongString};
use lapin::{BasicProperties, Confirmation, Connection, ConnectionProperties, ExchangeKind};
use rdb::kafka::errors as kerr;
use rdb::kafka::frame::{put_array_len, put_bytes, put_i16, put_i32, put_i64, put_nullable_string, put_string, Reader};
use rdb::kafka::record::{build_idempotent_batch, BatchRecord};
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct ExtentProc { child: Child, dir: PathBuf, stderr_path: PathBuf, port: u16, extent_port: u16, node_id: u64, peers_arg: String }
impl Drop for ExtentProc { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

fn p_addr(p: &ExtentProc, off: u16) -> String { format!("127.0.0.1:{}", p.port + off) }
fn p_tok(p: &ExtentProc) -> String { std::fs::read_to_string(p.dir.join("standalone_token")).unwrap_or_default().trim().into() }
fn p_stderr(p: &ExtentProc) -> String {
    let Ok(mut f) = std::fs::File::open(&p.stderr_path) else { return "<no stderr>".into(); };
    let _ = f.seek(SeekFrom::Start(f.metadata().map(|m| m.len()).unwrap_or(0).saturating_sub(4096)));
    let mut s = String::new(); let _ = f.read_to_string(&mut s); s
}

fn reserve_block() -> u16 {
    for _ in 0..64 {
        let l = StdTcpListener::bind("127.0.0.1:0").expect("probe");
        let base = l.local_addr().expect("addr").port(); drop(l);
        let blk: Vec<u16> = (0u16..=13).filter_map(|o| base.checked_add(o)).collect();
        if blk.len() != 14 { continue; }
        let held: Vec<_> = blk.iter().filter_map(|p| StdTcpListener::bind(("127.0.0.1", *p)).ok()).collect();
        if held.len() != 14 { continue; }
        drop(held);
        if blk.iter().all(|p| common::reserve_port(*p)) { return base; }
    }
    panic!("no free 14-port block");
}

fn reserve_one() -> u16 {
    for _ in 0..64 {
        let p = StdTcpListener::bind("127.0.0.1:0").expect("probe").local_addr().expect("addr").port();
        if common::reserve_port(p) { return p; }
    }
    panic!("no free port");
}

fn spawn_proc(dir: &Path, port: u16, eport: u16, nid: u64, peers: &str) -> ExtentProc {
    std::fs::create_dir_all(dir).expect("mkdir");
    let stderr_path = dir.join("stderr.log");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(&stderr_path).expect("log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args([
        "standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft",
        "--extent-bind", &format!("127.0.0.1:{eport}"), "--extent-node-id", &nid.to_string(),
        "--extent-peers", peers, "--extent-gc-interval-ms", "120",
    ]).arg("--dir").arg(dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RDB_DEBUG_REPL", "RUST_LOG"] { cmd.env_remove(k); }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn");
    ExtentProc { child, dir: dir.to_path_buf(), stderr_path, port, extent_port: eport, node_id: nid, peers_arg: peers.into() }
}

fn respawn_sigkill(p: &mut ExtentProc) { let _ = p.child.kill(); let _ = p.child.wait(); *p = spawn_proc(&p.dir, p.port, p.extent_port, p.node_id, &p.peers_arg); }

async fn stop_sigterm(p: &mut ExtentProc) {
    assert!(Command::new("kill").args(["-TERM", &p.child.id().to_string()]).status().expect("term").success());
    let dl = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(ex) = p.child.try_wait().expect("wait") { assert_eq!(ex.code(), Some(0), "{}", p_stderr(p)); return; }
        assert!(Instant::now() < dl, "sigterm timeout");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn http_req(addr: &str, method: &str, path: &str, tok: Option<&str>, extra: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let Ok(mut s) = TcpStream::connect(addr).await else { return (0, String::new(), Vec::new()); };
    let _ = s.set_nodelay(true);
    let auth = tok.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}{extra}Content-Length: {}\r\n\r\n", body.len());
    if s.write_all(head.as_bytes()).await.is_err() || (!body.is_empty() && s.write_all(body).await.is_err()) {
        return (0, String::new(), Vec::new());
    }
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw)).await;
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { return (0, String::new(), Vec::new()); };
    let htxt = String::from_utf8_lossy(&raw[..pos]).into_owned();
    let st = htxt.split_whitespace().nth(1).and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    (st, htxt, raw[pos + 4..].to_vec())
}

fn header_val(htxt: &str, name: &str) -> String {
    htxt.lines().skip(1).find_map(|l| l.split_once(':').and_then(|(k, v)| k.trim().eq_ignore_ascii_case(name).then(|| v.trim().into()))).unwrap_or_default()
}

async fn wait_ready(p: &mut ExtentProc) -> String {
    let dl = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(Some(ex)) = p.child.try_wait() { panic!("node {} exited ({ex})\n{}", p.node_id, p_stderr(p)); }
        let tok = p_tok(p);
        if !tok.is_empty() {
            let pong = cmd_one_shot(&p_addr(p, 0), &tok, &[b"PING"]).await;
            let (rs, _, rb) = http_req(&p_addr(p, 3), "GET", "/readyz", None, "", &[]).await;
            if contains_bytes(&pong, b"PONG") && rs == 200 && String::from_utf8_lossy(&rb).contains("\"ready\":true")
                && TcpStream::connect(format!("127.0.0.1:{}", p.extent_port)).await.is_ok()
            {
                return tok;
            }
        }
        assert!(Instant::now() < dl, "node {} not ready\n{}", p.node_id, p_stderr(p));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn boot_3node(root: &Path) -> ([ExtentProc; 3], [String; 3]) {
    let (ps, eps) = ([reserve_block(), reserve_block(), reserve_block()], [reserve_one(), reserve_one(), reserve_one()]);
    let peers = format!("1=127.0.0.1:{}@r1,2=127.0.0.1:{}@r2,3=127.0.0.1:{}@r3", eps[0], eps[1], eps[2]);
    let mut ns = [spawn_proc(&root.join("n1"), ps[0], eps[0], 1, &peers), spawn_proc(&root.join("n2"), ps[1], eps[1], 2, &peers), spawn_proc(&root.join("n3"), ps[2], eps[2], 3, &peers)];
    let toks = [wait_ready(&mut ns[0]).await, wait_ready(&mut ns[1]).await, wait_ready(&mut ns[2]).await];
    (ns, toks)
}

fn ext_bytes_total(dir: &Path) -> (usize, u64) {
    std::fs::read_dir(dir.join("extents")).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
        .fold((0, 0), |(c, b), e| (c + 1, b + e.metadata().map(|m| m.len()).unwrap_or(0)))
}

fn prom_val(metrics: &str, key: &str) -> f64 {
    metrics.lines().find(|l| !l.starts_with('#') && l.starts_with(key))
        .and_then(|l| l.split_whitespace().last()).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0)
}

async fn kafka_rpc(sock: &mut TcpStream, api_key: i16, ver: i16, corr: i32, body: &[u8]) -> Vec<u8> {
    let mut req = Vec::with_capacity(body.len() + 16);
    put_i16(&mut req, api_key); put_i16(&mut req, ver); put_i32(&mut req, corr); put_string(&mut req, "e2e-28-2");
    req.extend_from_slice(body);
    sock.write_all(&(req.len() as u32).to_be_bytes()).await.expect("klen");
    sock.write_all(&req).await.expect("kreq");
    let mut lb = [0u8; 4]; sock.read_exact(&mut lb).await.expect("krl");
    let mut resp = vec![0u8; i32::from_be_bytes(lb) as usize]; sock.read_exact(&mut resp).await.expect("krb");
    let mut r = Reader::new(&resp); assert_eq!(r.i32(), Some(corr));
    resp[r.pos()..].to_vec()
}

async fn kafka_connect_sasl(addr: &str, tok: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.expect("connect kafka");
    let _ = s.set_nodelay(true);
    let mut hs = Vec::new(); put_string(&mut hs, "PLAIN");
    assert_eq!(Reader::new(&kafka_rpc(&mut s, 17, 1, 1, &hs).await).i16(), Some(0));
    let mut ab = Vec::new(); put_bytes(&mut ab, format!("authz\0user\0{tok}").as_bytes());
    assert_eq!(Reader::new(&kafka_rpc(&mut s, 36, 1, 2, &ab).await).i16(), Some(0));
    s
}


async fn kafka_produce(s: &mut TcpStream, corr: i32, topic: &str, batch: &[u8]) -> (i16, i64) {
    let mut pb = Vec::new();
    put_i16(&mut pb, -1); put_i32(&mut pb, 5_000); put_array_len(&mut pb, 1);
    put_string(&mut pb, topic); put_array_len(&mut pb, 1); put_i32(&mut pb, 0);
    put_i32(&mut pb, batch.len() as i32); pb.extend_from_slice(batch);
    let resp = kafka_rpc(s, 0, 2, corr, &pb).await;
    let mut r = Reader::new(&resp); let _ = (r.array_len(), r.string(), r.array_len(), r.i32());
    (r.i16().unwrap(), r.i64().unwrap())
}

async fn kafka_join(s: &mut TcpStream, corr: i32, grp: &str, mid: &str) -> (i16, i32, String) {
    let mut b = Vec::new();
    put_string(&mut b, grp); put_i32(&mut b, 30_000); put_i32(&mut b, 60_000);
    put_string(&mut b, mid); put_string(&mut b, "consumer"); put_array_len(&mut b, 1); put_string(&mut b, "range"); put_bytes(&mut b, b"sub");
    let resp = kafka_rpc(s, 11, 1, corr, &b).await;
    let mut r = Reader::new(&resp);
    let (e, g, _, _, id) = (r.i16().unwrap(), r.i32().unwrap(), r.nullable_string(), r.string(), r.string().unwrap());
    (e, g, id)
}

async fn kafka_list_off(s: &mut TcpStream, corr: i32, topic: &str, ts: i64) -> i64 {
    let mut lb = Vec::new(); put_i32(&mut lb, -1); put_array_len(&mut lb, 1); put_string(&mut lb, topic); put_array_len(&mut lb, 1); put_i32(&mut lb, 0); put_i64(&mut lb, ts);
    let resp = kafka_rpc(s, 2, 1, corr, &lb).await;
    let mut r = Reader::new(&resp); let _ = (r.array_len(), r.string(), r.array_len(), r.i32(), r.i16(), r.i64()); r.i64().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn extent_full_s3_multipart_sigkill_abort_cond_range_md5_cas_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3node(root.path()).await;
    let s3_addr = p_addr(&ns[0], 10);
    assert_eq!(http_req(&s3_addr, "PUT", "/full-s3", Some(&toks[0]), "", &[]).await.0, 200);

    // 1. Multipart upload -> SIGKILL node 1 mid-upload -> restart -> AbortMultipartUpload + GC accounting
    let (st_i, _, body_i) = http_req(&s3_addr, "POST", "/full-s3/mp-abort?uploads", Some(&toks[0]), "", &[]).await;
    assert_eq!(st_i, 200);
    let xml = String::from_utf8_lossy(&body_i);
    let uid = xml.split("<UploadId>").nth(1).and_then(|s| s.split("</UploadId>").next()).expect("uploadId").to_string();
    let part1 = vec![0x5Au8; 96 * 1024];
    assert_eq!(http_req(&s3_addr, "PUT", &format!("/full-s3/mp-abort?partNumber=1&uploadId={uid}"), Some(&toks[0]), "", &part1).await.0, 200);
    for n in &ns { assert!(ext_bytes_total(&n.dir).1 >= 96 * 1024, "part1 must replicate to node {}", n.node_id); }

    respawn_sigkill(&mut ns[0]);
    let tok0 = wait_ready(&mut ns[0]).await;
    assert_eq!(tok0, toks[0]);
    assert_eq!(http_req(&s3_addr, "DELETE", &format!("/full-s3/mp-abort?uploadId={uid}"), Some(&tok0), "", &[]).await.0, 204);
    assert_eq!(http_req(&s3_addr, "DELETE", &format!("/full-s3/mp-abort?uploadId={uid}"), Some(&tok0), "", &[]).await.0, 404);
    assert_eq!(http_req(&s3_addr, "GET", "/full-s3/mp-abort", Some(&tok0), "", &[]).await.0, 404);
    tokio::time::sleep(Duration::from_millis(220)).await;
    let (_, _, m_raw) = http_req(&p_addr(&ns[0], 2), "GET", "/metrics", None, "", &[]).await;
    let m_txt = String::from_utf8_lossy(&m_raw);
    assert!(prom_val(&m_txt, "rdb_extent_dead_bytes") >= 96.0 * 1024.0 || prom_val(&m_txt, "rdb_extent_gc_reclaimed_total") >= 1.0);

    // 2. Conditional 304/412, out-of-bounds Range 416, bad Content-MD5 400
    let obj: Vec<u8> = (0..64 * 1024usize).map(|i| ((i * 29 + 7) & 0xFF) as u8).collect();
    let (sp, hp, _) = http_req(&s3_addr, "PUT", "/full-s3/cond-obj", Some(&tok0), "", &obj).await;
    let etag = header_val(&hp, "etag");
    assert!(sp == 200 && etag.len() >= 32);
    assert_eq!(http_req(&s3_addr, "GET", "/full-s3/cond-obj", Some(&tok0), &format!("If-None-Match: {etag}\r\n"), &[]).await.0, 304);
    assert_eq!(http_req(&s3_addr, "GET", "/full-s3/cond-obj", Some(&tok0), "If-Match: \"00000000000000000000000000000000\"\r\n", &[]).await.0, 412);
    let (ok_st, _, ok_b) = http_req(&s3_addr, "GET", "/full-s3/cond-obj", Some(&tok0), &format!("If-Match: {etag}\r\n"), &[]).await;
    assert!(ok_st == 200 && ok_b == obj);
    assert_eq!(http_req(&s3_addr, "GET", "/full-s3/cond-obj", Some(&tok0), "Range: bytes=999999-1000000\r\n", &[]).await.0, 416);
    assert_eq!(http_req(&s3_addr, "PUT", "/full-s3/bad-md5", Some(&tok0), "Content-MD5: AAAAAAAAAAAAAAAAAAAAAA==\r\n", b"wrong-digest-body").await.0, 400);
    assert_eq!(http_req(&s3_addr, "GET", "/full-s3/bad-md5", Some(&tok0), "", &[]).await.0, 404);

    // 3. 8-way concurrent CAS overwrite strict atomicity (zero torn/interleaved bytes)
    let hs: Vec<_> = (0..8u8).map(|wid| {
        let (a, tk) = (s3_addr.clone(), tok0.clone());
        tokio::spawn(async move { assert_eq!(http_req(&a, "PUT", "/full-s3/cas-hot", Some(&tk), "", &vec![0x20 + wid; 48 * 1024]).await.0, 200); })
    }).collect();
    for h in hs { h.await.expect("cas join"); }
    let (gst, _, gbody) = http_req(&s3_addr, "GET", "/full-s3/cas-hot", Some(&tok0), "", &[]).await;
    assert!(gst == 200 && gbody.len() == 48 * 1024 && gbody[0] >= 0x20 && gbody[0] < 0x28 && gbody.iter().all(|&b| b == gbody[0]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn extent_full_kafka_sasl_idempotent_group_delete_records_extents_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3node(root.path()).await;
    let mut s = kafka_connect_sasl(&p_addr(&ns[0], 7), &toks[0]).await;

    // 1. CreateTopics + InitProducerId(22) + Idempotent Produce (dedup + gap 45 rejection)
    let mut ct = Vec::new();
    put_array_len(&mut ct, 1); put_string(&mut ct, "ext-full-k"); put_i32(&mut ct, 1); put_i16(&mut ct, 1);
    put_array_len(&mut ct, 0); put_array_len(&mut ct, 0); put_i32(&mut ct, 5_000);
    let _ = kafka_rpc(&mut s, 19, 0, 3, &ct).await;

    let mut ip = Vec::new(); put_nullable_string(&mut ip, None); put_i32(&mut ip, -1);
    let ir = kafka_rpc(&mut s, 22, 1, 4, &ip).await;
    let mut r = Reader::new(&ir); let _th = r.i32();
    let (ie, pid, ep) = (r.i16().unwrap(), r.i64().unwrap(), r.i16().unwrap());
    assert!(ie == 0 && pid >= 1 && ep == 0);

    let mk_val = |tag: &str| { let mut v = vec![0x4Bu8; 24 * 1024]; v[..tag.len()].copy_from_slice(tag.as_bytes()); v };
    let (v0, v1, v2, v3) = (mk_val("KAFKA_EXT_MARKER_0"), mk_val("KAFKA_EXT_MARKER_1"), mk_val("KAFKA_EXT_MARKER_2"), mk_val("KAFKA_EXT_MARKER_3"));

    let b0 = build_idempotent_batch(0, 1000, pid, ep, 0, 0, &[
        BatchRecord { key: Some(b"k0"), value: Some(&v0), timestamp_delta: 0, headers: vec![] },
        BatchRecord { key: Some(b"k1"), value: Some(&v1), timestamp_delta: 1, headers: vec![] },
    ]);
    assert_eq!(kafka_produce(&mut s, 10, "ext-full-k", &b0).await, (kerr::NONE, 0));
    assert_eq!(kafka_produce(&mut s, 11, "ext-full-k", &b0).await, (kerr::NONE, 0)); // exact idempotent dedup!
    let gap = build_idempotent_batch(0, 1001, pid, ep, 5, 0, &[BatchRecord { key: None, value: Some(b"gap"), timestamp_delta: 0, headers: vec![] }]);
    assert_eq!(kafka_produce(&mut s, 12, "ext-full-k", &gap).await.0, kerr::OUT_OF_ORDER_SEQUENCE_NUMBER);
    let b2 = build_idempotent_batch(0, 1002, pid, ep, 2, 0, &[
        BatchRecord { key: Some(b"k2"), value: Some(&v2), timestamp_delta: 0, headers: vec![] },
        BatchRecord { key: Some(b"k3"), value: Some(&v3), timestamp_delta: 1, headers: vec![] },
    ]);
    assert_eq!(kafka_produce(&mut s, 13, "ext-full-k", &b2).await, (kerr::NONE, 2));

    // 2. Consumer Group closed loop: JoinGroup -> SyncGroup -> Heartbeat -> OffsetCommit -> OffsetFetch
    let (je0, _, mid) = kafka_join(&mut s, 20, "g-ext-28", "").await;
    assert_eq!(je0, kerr::MEMBER_ID_REQUIRED);
    let (je1, gen1, _) = kafka_join(&mut s, 21, "g-ext-28", &mid).await;
    assert_eq!((je1, gen1), (kerr::NONE, 1));
    let mut sb = Vec::new(); put_string(&mut sb, "g-ext-28"); put_i32(&mut sb, gen1); put_string(&mut sb, &mid);
    put_array_len(&mut sb, 1); put_string(&mut sb, &mid); put_bytes(&mut sb, b"p0");
    let sr = kafka_rpc(&mut s, 14, 1, 22, &sb).await;
    let mut r = Reader::new(&sr); let _ = r.i32(); assert_eq!((r.i16(), r.bytes()), (Some(0), Some(Some(&b"p0"[..]))));
    let mut hb = Vec::new(); put_string(&mut hb, "g-ext-28"); put_i32(&mut hb, gen1); put_string(&mut hb, &mid);
    assert_eq!(Reader::new(&kafka_rpc(&mut s, 12, 0, 23, &hb).await).i16(), Some(0));
    let mut oc = Vec::new(); put_string(&mut oc, "g-ext-28"); put_i32(&mut oc, gen1); put_string(&mut oc, &mid); put_i64(&mut oc, -1);
    put_array_len(&mut oc, 1); put_string(&mut oc, "ext-full-k"); put_array_len(&mut oc, 1); put_i32(&mut oc, 0); put_i64(&mut oc, 3); put_nullable_string(&mut oc, None);
    let ocr = kafka_rpc(&mut s, 8, 2, 24, &oc).await;
    let mut r = Reader::new(&ocr); let _ = (r.array_len(), r.string(), r.array_len(), r.i32()); assert_eq!(r.i16(), Some(0));
    let mut of = Vec::new(); put_string(&mut of, "g-ext-28"); put_array_len(&mut of, 1); put_string(&mut of, "ext-full-k"); put_array_len(&mut of, 1); put_i32(&mut of, 0);
    let ofr = kafka_rpc(&mut s, 9, 0, 25, &of).await;
    let mut r = Reader::new(&ofr); let _ = (r.array_len(), r.string(), r.array_len(), r.i32()); assert_eq!(r.i64(), Some(3));

    // 3. DeleteRecords(21) advances low_watermark to 2 + 3-process `.ext` check + CF_KV zero payload leak!
    let mut dr = Vec::new(); put_array_len(&mut dr, 1); put_string(&mut dr, "ext-full-k"); put_array_len(&mut dr, 1); put_i32(&mut dr, 0); put_i64(&mut dr, 2); put_i32(&mut dr, 5_000);
    let drr = kafka_rpc(&mut s, 21, 1, 26, &dr).await;
    let mut r = Reader::new(&drr); let _ = (r.i32(), r.array_len(), r.string(), r.array_len(), r.i32());
    assert_eq!((r.i64(), r.i16()), (Some(2), Some(0)));
    assert_eq!((kafka_list_off(&mut s, 27, "ext-full-k", -2).await, kafka_list_off(&mut s, 28, "ext-full-k", -1).await), (2, 4));
    for n in &ns { assert!(ext_bytes_total(&n.dir).1 >= 4 * 24 * 1024, "Kafka payload must replicate to .ext on node {}", n.node_id); }

    drop(s);
    stop_sigterm(&mut ns[0]).await;
    let kv_port = open_orkv_port(&ns[0].dir.join(format!("127.0.0.1:{}", ns[0].port))).expect("open n1 orkv");
    let kv_rows = storage_port::kv_scan_prefix(&kv_port, CF_KV, b"", 0).expect("scan cf_kv");
    assert!(kv_rows.iter().all(|(_, v)| v.len() < 16 * 1024 && !v.windows(16).any(|w| w == b"KAFKA_EXT_MARKER")), "CF_KV must hold zero Kafka Extent payloads");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn extent_full_amqp_lapin_qos_dlx_ttl_tx_sigkill_extents_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3node(root.path()).await;
    let uri = format!("amqp://guest:{}@{}/%2f?heartbeat=5", toks[0], p_addr(&ns[0], 13));
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin");
    let pch = conn.create_channel().await.expect("pch");
    pch.confirm_select(ConfirmSelectOptions::default()).await.expect("confirm");

    pch.exchange_declare("ex.dlx".into(), ExchangeKind::Direct, ExchangeDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();
    pch.queue_declare("q.dlq".into(), QueueDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();
    pch.queue_bind("q.dlq".into(), "ex.dlx".into(), "dlq".into(), QueueBindOptions::default(), FieldTable::default()).await.unwrap();

    let mut wargs = FieldTable::default();
    wargs.insert("x-dead-letter-exchange".into(), AMQPValue::LongString(LongString::from("ex.dlx")));
    wargs.insert("x-dead-letter-routing-key".into(), AMQPValue::LongString(LongString::from("dlq")));
    pch.queue_declare("q.work".into(), QueueDeclareOptions { durable: true, ..Default::default() }, wargs).await.unwrap();

    let mut targs = FieldTable::default();
    targs.insert("x-message-ttl".into(), AMQPValue::LongUInt(120));
    pch.queue_declare("q.ttl".into(), QueueDeclareOptions { durable: true, ..Default::default() }, targs).await.unwrap();

    // 1. Persistent publish -> basic_qos(1) -> basic_nack(requeue=false) -> DLX
    let (m1, m2) = (vec![0xA1u8; 32 * 1024], vec![0xB2u8; 32 * 1024]);
    for body in [&m1, &m2] {
        let cf = pch.basic_publish("".into(), "q.work".into(), BasicPublishOptions::default(), body, BasicProperties::default().with_delivery_mode(2)).await.unwrap().await.unwrap();
        assert_eq!(cf, Confirmation::Ack(None));
    }
    let sch = conn.create_channel().await.unwrap();
    sch.basic_qos(1, BasicQosOptions::default()).await.unwrap();
    let mut cons = sch.basic_consume("q.work".into(), "c1".into(), BasicConsumeOptions::default(), FieldTable::default()).await.unwrap();
    let d1 = tokio::time::timeout(Duration::from_secs(3), cons.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(d1.data, m1);
    assert!(tokio::time::timeout(Duration::from_millis(80), cons.next()).await.is_err(), "prefetch=1 must pause m2");
    d1.nack(BasicNackOptions { multiple: false, requeue: false }).await.unwrap();
    let d2 = tokio::time::timeout(Duration::from_secs(3), cons.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(d2.data, m2);
    d2.ack(BasicAckOptions::default()).await.unwrap();
    let dlq = pch.basic_get("q.dlq".into(), BasicGetOptions { no_ack: true }).await.unwrap().expect("dlq msg");
    assert_eq!(dlq.data, m1);

    // 2. Message TTL expiry
    let _ = pch.basic_publish("".into(), "q.ttl".into(), BasicPublishOptions::default(), b"expire-me", BasicProperties::default().with_delivery_mode(2)).await.unwrap().await.unwrap();
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert!(pch.basic_get("q.ttl".into(), BasicGetOptions { no_ack: true }).await.unwrap().is_none(), "TTL msg must expire");

    // 3. Tx rollback + commit, deliver unacked, verify 3-node `.ext`, SIGKILL node 1 -> zero-loss redelivery!
    let txch = conn.create_channel().await.unwrap();
    txch.tx_select().await.unwrap();
    txch.basic_publish("".into(), "q.work".into(), BasicPublishOptions::default(), b"tx-drop", BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    txch.tx_rollback().await.unwrap();
    txch.basic_publish("".into(), "q.work".into(), BasicPublishOptions::default(), b"tx-survive-sigkill", BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    txch.tx_commit().await.unwrap();
    let unacked = tokio::time::timeout(Duration::from_secs(3), cons.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(unacked.data, b"tx-survive-sigkill");
    for n in &ns { assert!(ext_bytes_total(&n.dir).1 >= 64 * 1024, "AMQP payloads must replicate to .ext on node {}", n.node_id); }

    // Hard SIGKILL without acking `unacked` -> restarted node must redeliver `tx-survive-sigkill`!
    respawn_sigkill(&mut ns[0]);
    let tok_re = wait_ready(&mut ns[0]).await;
    assert_eq!(tok_re, toks[0]);
    let conn2 = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin re");
    let ch2 = conn2.create_channel().await.unwrap();
    let redel = ch2.basic_get("q.work".into(), BasicGetOptions { no_ack: true }).await.unwrap().expect("unacked msg must survive SIGKILL");
    assert_eq!(redel.data, b"tx-survive-sigkill");
    assert!(ch2.basic_get("q.work".into(), BasicGetOptions { no_ack: true }).await.unwrap().is_none());
}
