//! Full-stack operational DR, migration & RESP/RocksMQ chaos E2E (`28-3`):
//! 1. RESP real-process chaos: 16-way WATCH/MULTI/EXEC conservation, PSUBSCRIBE disconnect zero-leak,
//!    XAUTOCLAIM/XPENDING/XTRIM SIGKILL recovery, PFADD/PFMERGE + VADD/VSIM + FT.SEARCH interop
//! 2. RocksMQ real-process HTTP `/produce_batch`, `/consume`, `/ack_batch`, `/pending` + SIGKILL resume
//! 3. `/admin/backup` cold-boot restore (SQL/RESP/ES/S3 100% parity) + real `rdb-migrate-sqlite`
//!    binary migration (self-ref FK/Trigger/BLOB/JSON/`sqlite_sequence`) verified via MySQL & PGWire

use std::io::{Read as StdRead, Seek, SeekFrom};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::common::{self, cmd_one_shot, contains_bytes};
use mysql_async::prelude::Queryable;
use mysql_async::OptsBuilder;
use rdb::sql::pg::wire::md5_password_hash;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct OpsProc { child: Child, dir: PathBuf, stderr_path: PathBuf, port: u16, extent_port: Option<u16> }
impl Drop for OpsProc { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

fn p_addr(p: &OpsProc, off: u16) -> String { format!("127.0.0.1:{}", p.port + off) }
fn p_tok(p: &OpsProc) -> String { std::fs::read_to_string(p.dir.join("standalone_token")).unwrap_or_default().trim().into() }
fn p_stderr(p: &OpsProc) -> String {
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

fn spawn_ops(dir: &Path, port: u16, extent_port: Option<u16>) -> OpsProc {
    std::fs::create_dir_all(dir).expect("mkdir");
    let stderr_path = dir.join("stderr.log");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(&stderr_path).expect("log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args(["standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft"]).arg("--dir").arg(dir);
    if let Some(ep) = extent_port {
        let ep_s = format!("127.0.0.1:{ep}");
        cmd.args(["--extent-bind", &ep_s, "--extent-node-id", "1", "--extent-peers", &format!("1={ep_s}@r1")]);
    }
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RDB_DEBUG_REPL", "RUST_LOG"] { cmd.env_remove(k); }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn");
    OpsProc { child, dir: dir.to_path_buf(), stderr_path, port, extent_port }
}

fn respawn_sigkill(p: &mut OpsProc) { let _ = p.child.kill(); let _ = p.child.wait(); *p = spawn_ops(&p.dir, p.port, p.extent_port); }

async fn http_req(addr: &str, method: &str, path: &str, tok: Option<&str>, ctype: &str, body: &[u8]) -> (u16, String) {
    let Ok(mut s) = TcpStream::connect(addr).await else { return (0, String::new()); };
    let _ = s.set_nodelay(true);
    let auth = tok.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let ct = if ctype.is_empty() { String::new() } else { format!("Content-Type: {ctype}\r\n") };
    let head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}{ct}Content-Length: {}\r\n\r\n", body.len());
    if s.write_all(head.as_bytes()).await.is_err() || (!body.is_empty() && s.write_all(body).await.is_err()) { return (0, String::new()); }
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw)).await;
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { return (0, String::new()); };
    let st = String::from_utf8_lossy(&raw[..pos]).split_whitespace().nth(1).and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    (st, String::from_utf8_lossy(&raw[pos + 4..]).into_owned())
}

async fn wait_ready(p: &mut OpsProc) -> String {
    let dl = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(Some(ex)) = p.child.try_wait() { panic!("rdb exited ({ex})\n{}", p_stderr(p)); }
        let tok = p_tok(p);
        if !tok.is_empty() {
            let pong = cmd_one_shot(&p_addr(p, 0), &tok, &[b"PING"]).await;
            let (rs, rb) = http_req(&p_addr(p, 3), "GET", "/readyz", None, "", &[]).await;
            if contains_bytes(&pong, b"PONG") && rs == 200 && rb.contains("\"ready\":true") { return tok; }
        }
        assert!(Instant::now() < dl, "rdb not ready\n{}", p_stderr(p));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn resp_conn(addr: &str, tok: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.expect("resp connect");
    let _ = s.set_nodelay(true);
    let r = resp_cmd(&mut s, &[b"AUTH", tok.as_bytes()]).await;
    assert!(r.starts_with("+OK"), "auth failed: {r:?}");
    s
}

async fn resp_cmd(s: &mut TcpStream, args: &[&[u8]]) -> String {
    let mut enc = format!("*{}\r\n", args.len()).into_bytes();
    for a in args { enc.extend_from_slice(format!("${}\r\n", a.len()).as_bytes()); enc.extend_from_slice(a); enc.extend_from_slice(b"\r\n"); }
    s.write_all(&enc).await.expect("resp w");
    let mut buf = vec![0u8; 8192];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await.expect("resp to").expect("resp r");
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("mkdir dst");
    for entry in std::fs::read_dir(src).expect("readdir src").flatten() {
        let (sp, dp) = (entry.path(), dst.join(entry.file_name()));
        if sp.is_dir() { copy_dir_recursive(&sp, &dp); } else { std::fs::copy(&sp, &dp).expect("copy"); }
    }
}

fn locate_migrate_bin() -> PathBuf {
    let root = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"));
    let (p1, p2) = if cfg!(debug_assertions) { ("debug", "release") } else { ("release", "debug") };
    for prof in [p1, p2] {
        let cand = root.join(prof).join("rdb-migrate-sqlite");
        if cand.is_file() { return cand; }
    }
    panic!("missing rdb-migrate-sqlite; run `cargo build -p rdb-migrate` first");
}

async fn pg_recv(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut h = [0u8; 5]; s.read_exact(&mut h).await.unwrap();
    let len = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    let mut b = vec![0u8; len - 4]; if !b.is_empty() { s.read_exact(&mut b).await.unwrap(); }
    (h[0], b)
}
async fn pg_query_single(addr: &str, tok: &str, sql: &str) -> String {
    let mut s = TcpStream::connect(addr).await.expect("pg");
    let _ = s.set_nodelay(true);
    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"user\0postgres\0database\0rdb\0\0");
    s.write_all(&((4 + body.len()) as u32).to_be_bytes()).await.unwrap();
    s.write_all(&body).await.unwrap();
    let (t, auth) = pg_recv(&mut s).await; assert_eq!(t, b'R');
    let mut pw = md5_password_hash("postgres", tok, auth[4..8].try_into().unwrap()).into_bytes(); pw.push(0);
    let mut fr = vec![b'p']; fr.extend_from_slice(&((4 + pw.len()) as u32).to_be_bytes()); fr.extend_from_slice(&pw);
    s.write_all(&fr).await.unwrap();
    loop { if pg_recv(&mut s).await.0 == b'Z' { break; } }
    let mut q = vec![b'Q']; q.extend_from_slice(&((5 + sql.len()) as u32).to_be_bytes()); q.extend_from_slice(sql.as_bytes()); q.push(0);
    s.write_all(&q).await.unwrap();
    let mut val = String::new();
    loop {
        let (tag, b) = pg_recv(&mut s).await;
        if tag == b'D' {
            let flen = i32::from_be_bytes([b[2], b[3], b[4], b[5]]);
            if flen >= 0 { val = String::from_utf8_lossy(&b[6..6 + flen as usize]).into_owned(); }
        } else if tag == b'E' { panic!("PG error on `{sql}`: {}", String::from_utf8_lossy(&b)); }
        else if tag == b'Z' { break; }
    }
    val
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn full_ops_resp_watch_pubsub_streams_hll_vsim_chaos_e2e() {
    let dir = tempfile::tempdir().expect("tmp");
    let mut srv = spawn_ops(&dir.path().join("resp"), reserve_block(), None);
    let tok = wait_ready(&mut srv).await;
    let addr = p_addr(&srv, 0);
    let mut ctl = resp_conn(&addr, &tok).await;

    // 1. 16-way concurrent WATCH/MULTI/EXEC optimistic locking conservation
    assert!(resp_cmd(&mut ctl, &[b"SET", b"vault", b"0"]).await.starts_with("+OK"));
    let (a_arc, t_arc) = (Arc::new(addr.clone()), Arc::new(tok.clone()));
    let hs: Vec<_> = (0..16usize).map(|_| {
        let (a, tk) = (Arc::clone(&a_arc), Arc::clone(&t_arc));
        tokio::spawn(async move {
            let mut c = resp_conn(&a, &tk).await;
            for _ in 0..96 {
                assert!(resp_cmd(&mut c, &[b"WATCH", b"vault"]).await.starts_with("+OK"));
                let gr = resp_cmd(&mut c, &[b"GET", b"vault"]).await;
                let cur: i64 = gr.lines().nth(1).expect("val").parse().expect("i64");
                assert!(resp_cmd(&mut c, &[b"MULTI"]).await.starts_with("+OK"));
                let nxt = (cur + 1).to_string();
                assert!(resp_cmd(&mut c, &[b"SET", b"vault", nxt.as_bytes()]).await.starts_with("+QUEUED"));
                let er = resp_cmd(&mut c, &[b"EXEC"]).await;
                if er.contains("+OK") { return; }
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
            panic!("WATCH/MULTI/EXEC worker failed to commit");
        })
    }).collect();
    for h in hs { h.await.expect("watch join"); }
    assert!(resp_cmd(&mut ctl, &[b"GET", b"vault"]).await.contains("\r\n16\r\n"));

    // 2. PSUBSCRIBE fanout + abrupt subscriber disconnect zero-leak
    let mut sub1 = resp_conn(&addr, &tok).await;
    let mut sub2 = resp_conn(&addr, &tok).await;
    assert!(resp_cmd(&mut sub1, &[b"PSUBSCRIBE", b"ops.*"]).await.contains("psubscribe"));
    assert!(resp_cmd(&mut sub2, &[b"PSUBSCRIBE", b"ops.*"]).await.contains("psubscribe"));
    drop(sub2);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let p1 = resp_cmd(&mut ctl, &[b"PUBLISH", b"ops.alert", b"msg-one"]).await;
    let p2 = resp_cmd(&mut ctl, &[b"PUBLISH", b"ops.alert", b"msg-two"]).await;
    assert!(p1.contains(":1\r\n") && p2.contains(":1\r\n"), "dead subscriber must be reaped: {p1:?} {p2:?}");
    let mut sbuf = vec![0u8; 4096];
    let mut acc = String::new();
    let dl = Instant::now() + Duration::from_secs(3);
    while (!acc.contains("msg-one") || !acc.contains("msg-two")) && Instant::now() < dl {
        let n = tokio::time::timeout(Duration::from_secs(2), sub1.read(&mut sbuf)).await.unwrap().unwrap();
        acc.push_str(&String::from_utf8_lossy(&sbuf[..n]));
    }
    assert!(acc.contains("pmessage") && acc.contains("msg-one") && acc.contains("msg-two"));
    drop(sub1);

    // 3. XAUTOCLAIM / XPENDING / XTRIM across hard SIGKILL restart
    for v in [b"j1".as_slice(), b"j2", b"j3"] { assert!(resp_cmd(&mut ctl, &[b"XADD", b"st/jobs", b"*", b"job", v]).await.starts_with('$')); }
    assert!(resp_cmd(&mut ctl, &[b"XGROUP", b"CREATE", b"st/jobs", b"cg", b"0"]).await.starts_with("+OK"));
    let rd = resp_cmd(&mut ctl, &[b"XREADGROUP", b"GROUP", b"cg", b"c-dead", b"COUNT", b"2", b"STREAMS", b"st/jobs", b">"]).await;
    assert!(rd.contains("j1") && rd.contains("j2"));
    assert!(resp_cmd(&mut ctl, &[b"XPENDING", b"st/jobs", b"cg"]).await.contains(":2\r\n"));

    drop(ctl);
    respawn_sigkill(&mut srv);
    let tok2 = wait_ready(&mut srv).await;
    assert_eq!(tok2, tok);
    let mut ctl2 = resp_conn(&addr, &tok2).await;
    assert!(resp_cmd(&mut ctl2, &[b"XPENDING", b"st/jobs", b"cg"]).await.contains(":2\r\n"), "PEL must survive SIGKILL");
    let claimed = resp_cmd(&mut ctl2, &[b"XAUTOCLAIM", b"st/jobs", b"cg", b"c-alive", b"0", b"0-0", b"COUNT", b"10"]).await;
    assert!(claimed.contains("j1") && claimed.contains("j2"), "XAUTOCLAIM failed: {claimed}");
    assert!(resp_cmd(&mut ctl2, &[b"XTRIM", b"st/jobs", b"MAXLEN", b"1"]).await.starts_with(':'));
    assert_eq!(resp_cmd(&mut ctl2, &[b"XLEN", b"st/jobs"]).await, ":1\r\n");

    // 4. PFADD/PFMERGE + VADD/VSIM + FT.SEARCH interop
    assert_eq!(resp_cmd(&mut ctl2, &[b"PFADD", b"hll:a", b"u1", b"u2", b"u3"]).await, ":1\r\n");
    assert_eq!(resp_cmd(&mut ctl2, &[b"PFADD", b"hll:b", b"u3", b"u4", b"u5"]).await, ":1\r\n");
    assert!(resp_cmd(&mut ctl2, &[b"PFMERGE", b"hll:ab", b"hll:a", b"hll:b"]).await.starts_with("+OK"));
    assert_eq!(resp_cmd(&mut ctl2, &[b"PFCOUNT", b"hll:ab"]).await, ":5\r\n");
    assert_eq!(resp_cmd(&mut ctl2, &[b"VADD", b"v:ops", b"VALUES", b"2", b"doc1", b"1", b"0"]).await, ":1\r\n");
    assert_eq!(resp_cmd(&mut ctl2, &[b"VADD", b"v:ops", b"VALUES", b"2", b"doc2", b"0", b"1"]).await, ":1\r\n");
    let vs = resp_cmd(&mut ctl2, &[b"VSIM", b"v:ops", b"VALUES", b"1", b"0"]).await;
    assert!(vs.find("doc1").unwrap_or(999) < vs.find("doc2").unwrap_or(999));
    assert!(resp_cmd(&mut ctl2, &[b"FT.CREATE", b"idx:ops", b"SCHEMA", b"body", b"TEXT"]).await.starts_with("+OK"));
    assert_eq!(resp_cmd(&mut ctl2, &[b"FT.ADD", b"idx:ops", b"doc1", b"{\"body\":\"hyperloglog vector search\"}"]).await, ":1\r\n");
    assert!(resp_cmd(&mut ctl2, &[b"FT.SEARCH", b"idx:ops", b"vector"]).await.contains("doc1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_ops_rocksmq_batch_group_ack_sigkill_resume_e2e() {
    let dir = tempfile::tempdir().expect("tmp");
    let mut srv = spawn_ops(&dir.path().join("rmq"), reserve_block(), None);
    let tok = wait_ready(&mut srv).await;
    let mq = p_addr(&srv, 8);
    let b64 = |s: &str| common::mq::b64(s.as_bytes());

    let items: Vec<_> = (0..6).map(|i| serde_json::json!({"channel": "ops-q", "body": b64(&format!("rmq-{i}"))})).collect();
    let (sp, bp) = http_req(&mq, "POST", "/produce_batch", Some(&tok), "application/json", serde_json::to_string(&items).unwrap().as_bytes()).await;
    assert_eq!(sp, 200, "{bp}");
    let prod_arr: Vec<serde_json::Value> = serde_json::from_str(&bp).expect("prod json");
    assert_eq!(prod_arr.len(), 6);

    let (sc, bc) = http_req(&mq, "POST", "/consume?channel=ops-q&group=workers&n=3", Some(&tok), "", &[]).await;
    assert_eq!(sc, 200, "{bc}");
    let got1 = common::mq::msgs_of(&bc);
    assert_eq!(got1.len(), 3);
    let acks1 = serde_json::json!([
        {"channel": "ops-q", "group": "workers", "id": got1[0].0},
        {"channel": "ops-q", "group": "workers", "id": got1[1].0}
    ]);
    assert_eq!(http_req(&mq, "POST", "/ack_batch", Some(&tok), "application/json", acks1.to_string().as_bytes()).await.0, 200);
    let (_, bpend) = http_req(&mq, "POST", "/pending?channel=ops-q&group=workers", Some(&tok), "", &[]).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&bpend).unwrap()["pending"].as_u64(), Some(1));

    respawn_sigkill(&mut srv);
    let tok2 = wait_ready(&mut srv).await;
    let (_, bpend2) = http_req(&mq, "POST", "/pending?channel=ops-q&group=workers", Some(&tok2), "", &[]).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&bpend2).unwrap()["pending"].as_u64(), Some(1));
    let (sc2, bc2) = http_req(&mq, "POST", "/consume?channel=ops-q&group=workers&n=5", Some(&tok2), "", &[]).await;
    assert_eq!(sc2, 200, "{bc2}");
    let got2 = common::mq::msgs_of(&bc2);
    let bodies2: Vec<&str> = got2.iter().map(|(_, b)| b.as_str()).collect();
    assert_eq!(bodies2, vec![b64("rmq-2"), b64("rmq-3"), b64("rmq-4"), b64("rmq-5")]);
    let acks_rest: Vec<_> = got2.iter().map(|(id, _)| serde_json::json!({"channel": "ops-q", "group": "workers", "id": id})).collect();
    assert_eq!(http_req(&mq, "POST", "/ack_batch", Some(&tok2), "application/json", serde_json::to_string(&acks_rest).unwrap().as_bytes()).await.0, 200);
    let (_, bpend3) = http_req(&mq, "POST", "/pending?channel=ops-q&group=workers", Some(&tok2), "", &[]).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&bpend3).unwrap()["pending"].as_u64(), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn full_ops_admin_backup_cold_restore_and_rdb_migrate_mysql_pg_interop_e2e() {
    let mig_bin = locate_migrate_bin();
    let dir = tempfile::tempdir().expect("tmp");

    // Part A: /admin/backup atomic ORkv snapshot -> cold-boot brand new rdb standalone -> 100% SQL/RESP/ES/S3 parity
    let mut src = spawn_ops(&dir.path().join("src"), reserve_block(), Some(reserve_one()));
    let tok = wait_ready(&mut src).await;
    let mut mc = mysql_async::Conn::new(OptsBuilder::default().ip_or_hostname("127.0.0.1").tcp_port(src.port + 5).user(Some("root")).pass(Some(tok.as_str()))).await.expect("mysql");
    mc.query_drop("CREATE TABLE dr_items (id BIGINT PRIMARY KEY, note TEXT)").await.unwrap();
    mc.query_drop("INSERT INTO dr_items VALUES (1, 'backup-sql-ok'), (2, 'second-row')").await.unwrap();
    drop(mc);
    assert!(contains_bytes(&cmd_one_shot(&p_addr(&src, 0), &tok, &[b"SET", b"dr:kv", b"backup-resp-ok"]).await, b"OK"));
    assert_eq!(http_req(&p_addr(&src, 9), "PUT", "/dr_idx", Some(&tok), "application/json", br#"{"mappings":{"properties":{"title":{"type":"text"}}}}"#).await.0, 200);
    assert!(matches!(http_req(&p_addr(&src, 9), "PUT", "/dr_idx/_doc/1", Some(&tok), "application/json", br#"{"title":"backup-es-ok"}"#).await.0, 200 | 201));
    assert_eq!(http_req(&p_addr(&src, 9), "POST", "/dr_idx/_refresh", Some(&tok), "", &[]).await.0, 200);
    assert_eq!(http_req(&p_addr(&src, 10), "PUT", "/dr-bkt", Some(&tok), "", &[]).await.0, 200);
    assert_eq!(http_req(&p_addr(&src, 10), "PUT", "/dr-bkt/hello.txt", Some(&tok), "", b"backup-s3-inline-ok").await.0, 200);

    assert_eq!(http_req(&p_addr(&src, 3), "POST", "/admin/backup?dest=snap-dr", None, "", &[]).await.0, 401);
    assert_eq!(http_req(&p_addr(&src, 3), "POST", "/admin/backup?dest=../escape", Some(&tok), "", &[]).await.0, 400);
    let (bs, bb) = http_req(&p_addr(&src, 3), "POST", "/admin/backup?dest=snap-dr", Some(&tok), "", &[]).await;
    assert_eq!(bs, 200, "{bb}");
    let dest_dir = PathBuf::from(serde_json::from_str::<serde_json::Value>(&bb).unwrap()["dest_dir"].as_str().unwrap());

    let p2 = reserve_block();
    let restore_root = dir.path().join("restored");
    copy_dir_recursive(&dest_dir, &restore_root.join(format!("127.0.0.1:{p2}")));
    let mut dst = spawn_ops(&restore_root, p2, Some(reserve_one()));
    let tok_d = wait_ready(&mut dst).await;

    let mut mc2 = mysql_async::Conn::new(OptsBuilder::default().ip_or_hostname("127.0.0.1").tcp_port(dst.port + 5).user(Some("root")).pass(Some(tok_d.as_str()))).await.expect("mysql2");
    let sql_rows: Vec<(i64, String)> = mc2.query("SELECT id, note FROM dr_items ORDER BY id").await.unwrap();
    assert_eq!(sql_rows, vec![(1, "backup-sql-ok".into()), (2, "second-row".into())]);
    assert!(contains_bytes(&cmd_one_shot(&p_addr(&dst, 0), &tok_d, &[b"GET", b"dr:kv"]).await, b"backup-resp-ok"));
    let (es_s, es_b) = http_req(&p_addr(&dst, 9), "GET", "/dr_idx/_doc/1", Some(&tok_d), "", &[]).await;
    assert!(es_s == 200 && es_b.contains("backup-es-ok"), "{es_s} {es_b}");
    let (s3_s, s3_b) = http_req(&p_addr(&dst, 10), "GET", "/dr-bkt/hello.txt", Some(&tok_d), "", &[]).await;
    assert_eq!((s3_s, s3_b.as_str()), (200, "backup-s3-inline-ok"));

    // Part B: Real `rdb-migrate-sqlite` binary (self-ref FK + Trigger + BLOB + JSON + sqlite_sequence) -> MySQL & PGWire 0-diff!
    let sqlite_file = dir.path().join("sample_src.db");
    let py_seed = r#"
import sqlite3, sys
con = sqlite3.connect(sys.argv[1])
con.executescript('''
PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON;
CREATE TABLE org_nodes (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES org_nodes(id), title TEXT NOT NULL, meta TEXT NOT NULL, raw BLOB NOT NULL);
CREATE TABLE org_events (id INTEGER PRIMARY KEY AUTOINCREMENT, node_id INTEGER NOT NULL REFERENCES org_nodes(id), kind TEXT NOT NULL);
CREATE TABLE org_audit (id INTEGER PRIMARY KEY AUTOINCREMENT, evt_id INTEGER NOT NULL, note TEXT NOT NULL);
CREATE TRIGGER trg_evt AFTER INSERT ON org_events BEGIN INSERT INTO org_audit (evt_id, note) VALUES (NEW.id, 'audited:' || NEW.kind); END;
''')
for i in range(1, 51):
    raw = b'' if i % 7 == 0 else (b'\x00\xff\xab\x00' if i % 5 == 0 else f'blob_{i}'.encode())
    con.execute("INSERT INTO org_nodes VALUES (?, ?, ?, ?, ?)", (i, None if i == 1 else i // 2, f"node_{i}", f'{{"lvl":{i % 4}}}', raw))
for i in range(1, 21):
    con.execute("INSERT INTO org_events (node_id, kind) VALUES (?, ?)", ((i % 50) + 1, f"ev_{i}"))
con.execute("DELETE FROM org_events WHERE id > 15")
con.commit(); con.close()
"#;
    assert!(Command::new("python3").args(["-c", py_seed]).arg(&sqlite_file).status().expect("seed sqlite").success());

    let rep_json = dir.path().join("migrate_report.json");
    let hrana_url = format!("http://{}", p_addr(&dst, 11));
    let m_out = Command::new(&mig_bin)
        .args(["--source"]).arg(&sqlite_file)
        .args(["--target", &hrana_url, "--token", &tok_d, "--batch-size", "20", "--report-json"]).arg(&rep_json)
        .output().expect("run rdb-migrate-sqlite");
    assert!(m_out.status.success(), "migrate failed: {}", String::from_utf8_lossy(&m_out.stderr));
    let rep: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&rep_json).unwrap()).unwrap();
    assert!(rep["tables"].as_array().unwrap().iter().all(|t| t["matched"].as_bool() == Some(true)), "{rep}");
    assert!(Command::new(&mig_bin).args(["--source"]).arg(&sqlite_file).args(["--target", &hrana_url, "--token", &tok_d, "--verify-only"]).status().unwrap().success());

    // Cross-verify migrated data + BLOB + JSON + Trigger + sqlite_sequence floor via BOTH MySQL & PGWire!
    let my_cnt: i64 = mc2.query_first("SELECT count(*) FROM org_nodes").await.unwrap().unwrap();
    let pg_cnt = pg_query_single(&p_addr(&dst, 12), &tok_d, "SELECT count(*) FROM org_nodes").await;
    assert_eq!((my_cnt, pg_cnt.as_str()), (50, "50"));
    let my_blob: Vec<u8> = mc2.query_first("SELECT raw FROM org_nodes WHERE id = 5").await.unwrap().unwrap();
    assert_eq!(my_blob, vec![0x00, 0xFF, 0xAB, 0x00]);
    let pg_json = pg_query_single(&p_addr(&dst, 12), &tok_d, "SELECT json_extract(meta, '$.lvl') FROM org_nodes WHERE id = 6").await;
    assert_eq!(pg_json, "2");
    mc2.query_drop("INSERT INTO org_events (node_id, kind) VALUES (1, 'live-post-mig')").await.unwrap();
    let max_eid: i64 = mc2.query_first("SELECT max(id) FROM org_events").await.unwrap().unwrap();
    let pg_aud = pg_query_single(&p_addr(&dst, 12), &tok_d, "SELECT count(*) FROM org_audit WHERE note = 'audited:live-post-mig'").await;
    assert!(max_eid >= 21 && pg_aud == "1", "sqlite_sequence floor={max_eid}, trigger audit={pg_aud}");
}
