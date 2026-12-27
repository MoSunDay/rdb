//! Deep-water SQL/S3/Backup E2E & SIGKILL chaos suite (`34-3`):
//! 1. Hrana `/v2` & `/v3/pipeline` 100-stmt autocommit DML ELR error isolation (idx 16/52/87) + `SIGKILL` `RPO=0`;
//! 2. PGWire TCP `100x(Bind+Execute)+Sync` DML pipeline + real `librdb_sqlite_proxy.so` (0 `libsqlite3`) UDS 100-stmt batch + `SIGKILL`;
//! 3. Standalone S3 `BlobPack` 1,000-key `DeleteObjects` (`<Quiet>` + `../bad` error) + 20 keepers + `SIGKILL` recovery;
//! 4. Concurrent PGWire/Hrana DML + ES `_bulk` update + S3 PUT/Delete under live `/admin/backup` (auth/traversal guards) + cold-boot restore.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb::sql::pg::wire::md5_password_hash;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{self, cmd_one_shot, contains_bytes};
use crate::pg_wire_deep_e2e::{build_bind, build_exec, build_parse, pg_data_row, pg_recv, pg_send, pg_simple, pg_until_ready};
use crate::sqlite_proxy_cabi_chaos_e2e::{spawn_standalone, wait_uds_ready, StandaloneGuard};
use crate::sqlite_proxy_cabi_deep_e2e::{hrana_post, locate_proxy_assert_zero_sqlite3, run_py_cabi, setup_dirs};

fn push_pg_frame(buf: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    buf.push(tag);
    buf.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
    buf.extend_from_slice(payload);
}

async fn pg_connect(addr: &str, pw: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.expect("pg connect");
    let _ = s.set_nodelay(true);
    let mut sp = 196_608u32.to_be_bytes().to_vec();
    sp.extend_from_slice(b"user\0postgres\0database\0rdb\0\0");
    let mut f = ((sp.len() + 4) as u32).to_be_bytes().to_vec();
    f.extend_from_slice(&sp);
    s.write_all(&f).await.expect("pg startup");
    loop {
        let (tag, body) = pg_recv(&mut s).await;
        if tag == b'R' && body.len() == 8 && u32::from_be_bytes([body[0], body[1], body[2], body[3]]) == 5 {
            let mut pb = md5_password_hash("postgres", pw, [body[4], body[5], body[6], body[7]]).into_bytes();
            pb.push(0);
            pg_send(&mut s, b'p', &pb).await;
        } else if tag == b'Z' { return s; }
    }
}

async fn http_raw(addr: &str, method: &str, path: &str, tok: Option<&str>, ctype: &str, body: &[u8]) -> (u16, String) {
    let Ok(mut s) = TcpStream::connect(addr).await else { return (0, String::new()); };
    let _ = s.set_nodelay(true);
    let auth = tok.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let ct = if ctype.is_empty() { String::new() } else { format!("Content-Type: {ctype}\r\n") };
    let head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}{ct}Content-Length: {}\r\n\r\n", body.len());
    if s.write_all(head.as_bytes()).await.is_err() || (!body.is_empty() && s.write_all(body).await.is_err()) { return (0, String::new()); }
    let mut raw = Vec::with_capacity(4096);
    let _ = tokio::time::timeout(Duration::from_secs(20), s.read_to_end(&mut raw)).await;
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { return (0, String::new()); };
    let st = String::from_utf8_lossy(&raw[..pos]).split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
    (st, String::from_utf8_lossy(&raw[pos + 4..]).into_owned())
}

async fn wait_fronts(p: &mut StandaloneGuard) -> String {
    let tok = wait_uds_ready(p).await;
    let dl = Instant::now() + Duration::from_secs(20);
    loop {
        if TcpStream::connect(format!("127.0.0.1:{}", p.port + 10)).await.is_ok()
            && TcpStream::connect(format!("127.0.0.1:{}", p.port + 11)).await.is_ok()
            && TcpStream::connect(format!("127.0.0.1:{}", p.port + 12)).await.is_ok()
        { return tok; }
        assert!(Instant::now() < dl, "standalone fronts not ready");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn sigkill_restart(srv: &mut StandaloneGuard, data: &Path, uds: &Path, port: u16, tok: &str) {
    let _ = srv.child.kill();
    let _ = srv.child.wait();
    *srv = spawn_standalone(data, uds, port);
    assert_eq!(wait_fronts(srv).await, tok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn hrana_v2_v3_100_stmt_dml_elr_error_isolation_and_sigkill_e2e() {
    let port = common::reserve_port_block(14);
    let (root, data, uds, _) = setup_dirs("hrana-elr-100", port);
    let mut srv = spawn_standalone(&data, &uds, port);
    let tok = wait_fronts(&mut srv).await;
    let hrana = format!("127.0.0.1:{}", port + 11);

    assert_eq!(hrana_post(&hrana, "/v3/pipeline", &tok, "default", json!({
        "requests": [{"type": "execute", "stmt": {"sql": "CREATE TABLE h_elr (id BIGINT PRIMARY KEY, uq BIGINT UNIQUE, tag TEXT NOT NULL)"}}, {"type": "close"}]
    })).await.0, 200);

    let mut reqs: Vec<Json> = (0..100usize).map(|idx| {
        let sql = match idx {
            16 => "INSERT INTO h_elr VALUES (1, 9001, 'dup-pk')".into(),
            52 => "INSERT INTO h_elr VALUES (5002, 200, 'dup-uq')".into(),
            87 => "INSERT INTO h_elr VALUES (5003, 9003, NULL)".into(),
            k => format!("INSERT INTO h_elr VALUES ({}, {}, 'row-{}')", k + 1, (k + 1) * 100, k + 1),
        };
        json!({"type": "execute", "stmt": {"sql": sql}})
    }).collect();
    reqs.push(json!({"type": "close"}));
    let (s1, r1) = hrana_post(&hrana, "/v3/pipeline", &tok, "default", json!({"requests": reqs})).await;
    assert_eq!(s1, 200, "{r1}");
    let res = r1["results"].as_array().expect("results");
    assert_eq!(res.len(), 101);
    let ok_n = res[..100].iter().filter(|x| x["type"] == "ok").count();
    let err_idxs: Vec<usize> = res[..100].iter().enumerate().filter_map(|(i, x)| (x["type"] != "ok").then_some(i)).collect();
    assert_eq!((ok_n, err_idxs), (97, vec![16, 52, 87]));

    let (s2, r2) = hrana_post(&hrana, "/v2/pipeline", &tok, "default", json!({
        "requests": [
            {"type": "execute", "stmt": {"sql": "UPDATE h_elr SET uq = 777777 WHERE id = 10"}},
            {"type": "execute", "stmt": {"sql": "DELETE FROM h_elr WHERE id = 20"}},
            {"type": "close"}
        ]
    })).await;
    assert_eq!((s2, r2["results"][0]["type"].as_str(), r2["results"][1]["type"].as_str()), (200, Some("ok"), Some("ok")));

    sigkill_restart(&mut srv, &data, &uds, port, &tok).await;
    let (s3, r3) = hrana_post(&hrana, "/v3/pipeline", &tok, "default", json!({
        "requests": [{"type": "execute", "stmt": {"sql": "SELECT COUNT(*), SUM(uq) FROM h_elr"}}, {"type": "close"}]
    })).await;
    let exp_sum: i64 = (1..=100i64).filter(|x| ![17, 53, 88, 20].contains(x)).map(|x| if x == 10 { 777_777 } else { x * 100 }).sum();
    let row = &r3["results"][0]["response"]["result"]["rows"][0];
    assert_eq!((s3, row[0]["value"].as_str(), row[1]["value"].as_str()), (200, Some("96"), Some(exp_sum.to_string().as_str())));
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn pgwire_100_op_dml_write_pipeline_and_cabi_uds_batch_sigkill_e2e() {
    let so = locate_proxy_assert_zero_sqlite3();
    let port = common::reserve_port_block(14);
    let (root, data, uds, work) = setup_dirs("pg-cabi-100", port);
    let mut srv = spawn_standalone(&data, &uds, port);
    let tok = wait_fronts(&mut srv).await;
    let (pg_addr, hrana, uds_url) = (format!("127.0.0.1:{}", port + 12), format!("127.0.0.1:{}", port + 11), format!("unix://{}", uds.join("rdb.sock").display()));
    let db_path = work.join("pipe.db");
    std::fs::write(&db_path, format!("RDBSQLITEPROXY01\n{{\"version\":1,\"endpoint\":\"{uds_url}\",\"database_id\":\"default\",\"read_preference\":\"primary\",\"ephemeral_memory\":false}}\n")).unwrap();

    let mut pg = pg_connect(&pg_addr, &tok).await;
    assert_eq!(pg_simple(&mut pg, "CREATE TABLE pg_elr (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)").await.1, b'I');

    let mut pipe = Vec::with_capacity(8192);
    push_pg_frame(&mut pipe, b'P', &build_parse("i1", "INSERT INTO pg_elr VALUES ($1, $2)", &[20, 20]));
    push_pg_frame(&mut pipe, b'P', &build_parse("u1", "UPDATE pg_elr SET v = $2 WHERE id = $1", &[20, 20]));
    push_pg_frame(&mut pipe, b'P', &build_parse("d1", "DELETE FROM pg_elr WHERE id = $1", &[20]));
    for i in 1..=70i64 {
        let (a, b) = (i.to_string(), (i * 10).to_string());
        push_pg_frame(&mut pipe, b'B', &build_bind("", "i1", &[0, 0], &[Some(a.as_bytes()), Some(b.as_bytes())], &[]));
        push_pg_frame(&mut pipe, b'E', &build_exec("", 0));
    }
    for i in 1..=20i64 {
        let (a, b) = (i.to_string(), (i * 100).to_string());
        push_pg_frame(&mut pipe, b'B', &build_bind("", "u1", &[0, 0], &[Some(a.as_bytes()), Some(b.as_bytes())], &[]));
        push_pg_frame(&mut pipe, b'E', &build_exec("", 0));
    }
    for i in 61..=70i64 {
        let a = i.to_string();
        push_pg_frame(&mut pipe, b'B', &build_bind("", "d1", &[0], &[Some(a.as_bytes())], &[]));
        push_pg_frame(&mut pipe, b'E', &build_exec("", 0));
    }
    push_pg_frame(&mut pipe, b'S', &[]);
    pg.write_all(&pipe).await.expect("pg write 100");
    let (msgs, st) = pg_until_ready(&mut pg).await;
    assert_eq!((st, msgs.iter().filter(|(t, _)| *t == b'C').count()), (b'I', 100));
    drop(pg);

    run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
script = ";\n".join(f"INSERT INTO pg_elr VALUES ({1000 + i}, {i})" for i in range(1, 101)) + ";"
assert exec_rc(h, script) == 0
lib.sqlite3_close_v2(h)
"#, &[db_path.to_str().unwrap()]);

    sigkill_restart(&mut srv, &data, &uds, port, &tok).await;
    let exp_sum: i64 = (1..=20).map(|i| i * 100).sum::<i64>() + (21..=60).map(|i| i * 10).sum::<i64>() + (1..=100).sum::<i64>();
    let mut pg2 = pg_connect(&pg_addr, &tok).await;
    let (pm, pst) = pg_simple(&mut pg2, "SELECT COUNT(*), SUM(v) FROM pg_elr").await;
    let row = pg_data_row(&pm.iter().find(|(t, _)| *t == b'D').unwrap().1);
    assert_eq!((pst, row[0].as_deref(), row[1].as_deref()), (b'I', Some(&b"160"[..]), Some(exp_sum.to_string().as_bytes())));
    let (hs, hr) = hrana_post(&hrana, "/v3/pipeline", &tok, "default", json!({
        "requests": [{"type": "execute", "stmt": {"sql": "SELECT COUNT(*), SUM(v) FROM pg_elr"}}, {"type": "close"}]
    })).await;
    let hrow = &hr["results"][0]["response"]["result"]["rows"][0];
    assert_eq!((hs, hrow[0]["value"].as_str(), hrow[1]["value"].as_str()), (200, Some("160"), Some(exp_sum.to_string().as_str())));
    let out = run_py_cabi(&so, &uds_url, &tok, &format!(
        "h=open_db(sys.argv[2]); assert query_i64(h,'SELECT COUNT(*) FROM pg_elr')==160; assert query_i64(h,'SELECT SUM(v) FROM pg_elr')=={exp_sum}; lib.sqlite3_close_v2(h); print('CABI_OK')"
    ), &[db_path.to_str().unwrap()]);
    assert!(out.contains("CABI_OK"));
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn s3_standalone_blob_pack_1k_delete_objects_sigkill_e2e() {
    let port = common::reserve_port_block(14);
    let (root, data, uds, _) = setup_dirs("s3-pack-1k", port);
    let mut srv = spawn_standalone(&data, &uds, port);
    let tok = wait_fronts(&mut srv).await;
    let s3 = format!("127.0.0.1:{}", port + 10);
    assert_eq!(http_raw(&s3, "PUT", "/packb", Some(&tok), "", &[]).await.0, 200);

    let mut set = tokio::task::JoinSet::new();
    for w in 0..16usize {
        let (addr, tk) = (s3.clone(), tok.clone());
        set.spawn(async move {
            for i in (w..1000).step_by(16) {
                assert_eq!(http_raw(&addr, "PUT", &format!("/packb/del/k{i:04}.bin"), Some(&tk), "application/octet-stream", b"packed-del-payload").await.0, 200);
            }
        });
    }
    while let Some(r) = set.join_next().await { r.expect("put worker"); }
    for i in 0..20usize {
        assert_eq!(http_raw(&s3, "PUT", &format!("/packb/keep/obj{i:02}.txt"), Some(&tok), "text/plain", format!("keeper-exact-payload-{i:02}").as_bytes()).await.0, 200);
    }

    let mut xml = String::from("<Delete><Quiet>true</Quiet>");
    for i in 0..999usize { xml.push_str(&format!("<Object><Key>del/k{i:04}.bin</Key></Object>")); }
    xml.push_str("<Object><Key>../bad</Key></Object></Delete>");
    let (ds, db) = http_raw(&s3, "POST", "/packb?delete", Some(&tok), "application/xml", xml.as_bytes()).await;
    assert_eq!(ds, 200, "{db}");
    assert!(!db.contains("<Deleted>") && db.contains("<Error>") && db.contains("../bad"), "{db}");
    assert_eq!(http_raw(&s3, "DELETE", "/packb/del/k0999.bin", Some(&tok), "", &[]).await.0, 204);

    sigkill_restart(&mut srv, &data, &uds, port, &tok).await;
    for probe in [0usize, 42, 500, 998, 999] {
        assert_eq!(http_raw(&s3, "GET", &format!("/packb/del/k{probe:04}.bin"), Some(&tok), "", &[]).await.0, 404);
    }
    for i in 0..20usize {
        let (gs, gb) = http_raw(&s3, "GET", &format!("/packb/keep/obj{i:02}.txt"), Some(&tok), "", &[]).await;
        assert_eq!((gs, gb.as_str()), (200, format!("keeper-exact-payload-{i:02}").as_str()));
    }
    let (ls, lb) = http_raw(&s3, "GET", "/packb?list-type=2", Some(&tok), "", &[]).await;
    assert!(ls == 200 && lb.contains("<KeyCount>20</KeyCount>") && !lb.contains("del/k"), "{lb}");
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

struct ExtStandalone { child: Child, dir: PathBuf, port: u16 }
impl Drop for ExtStandalone { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

fn spawn_with_extent(dir: &Path, port: u16, eport: u16) -> ExtStandalone {
    std::fs::create_dir_all(dir).expect("mkdir");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("stderr.log")).expect("log");
    let ep = format!("127.0.0.1:{eport}");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args(["standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft", "--extent-bind", &ep, "--extent-node-id", "1", "--extent-peers", &format!("1={ep}@r1")])
        .arg("--dir").arg(dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RUST_LOG"] { cmd.env_remove(k); }
    ExtStandalone { child: cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn"), dir: dir.to_path_buf(), port }
}

async fn wait_ext_ready(p: &mut ExtStandalone) -> String {
    let dl = Instant::now() + Duration::from_secs(25);
    loop {
        if let Ok(Some(ex)) = p.child.try_wait() { panic!("ext standalone exited ({ex})"); }
        let tok = std::fs::read_to_string(p.dir.join("standalone_token")).unwrap_or_default().trim().to_string();
        if !tok.is_empty() && contains_bytes(&cmd_one_shot(&format!("127.0.0.1:{}", p.port), &tok, &[b"PING"]).await, b"PONG")
            && http_raw(&format!("127.0.0.1:{}", p.port + 3), "GET", "/readyz", None, "", &[]).await.0 == 200
        { return tok; }
        assert!(Instant::now() < dl, "ext standalone not ready");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("mkdir dst");
    for e in std::fs::read_dir(src).expect("readdir").flatten() {
        let (sp, dp) = (e.path(), dst.join(e.file_name()));
        if sp.is_dir() { copy_dir_all(&sp, &dp); } else { let _ = std::fs::copy(&sp, &dp); }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn live_hot_backup_under_concurrent_sql_es_s3_writes_and_cold_restore_e2e() {
    let tmp = tempfile::tempdir().expect("tmp");
    let p1 = common::reserve_port_block(14);
    let mut src = spawn_with_extent(&tmp.path().join("src"), p1, common::free_port());
    let tok = wait_ext_ready(&mut src).await;
    let (ctrl, es, s3, hrana) = (format!("127.0.0.1:{}", p1 + 3), format!("127.0.0.1:{}", p1 + 9), format!("127.0.0.1:{}", p1 + 10), format!("127.0.0.1:{}", p1 + 11));

    let mut seed_reqs = vec![
        json!({"type": "execute", "stmt": {"sql": "CREATE TABLE bk_t (id BIGINT PRIMARY KEY, cat BIGINT NOT NULL, note TEXT NOT NULL)"}}),
        json!({"type": "execute", "stmt": {"sql": "CREATE INDEX idx_bk_cat ON bk_t (cat)"}}),
    ];
    for i in 1..=50i64 { seed_reqs.push(json!({"type": "execute", "stmt": {"sql": format!("INSERT INTO bk_t VALUES ({i}, {}, 'seed-{i}')", i % 5)}})); }
    seed_reqs.push(json!({"type": "close"}));
    assert_eq!(hrana_post(&hrana, "/v3/pipeline", &tok, "default", json!({"requests": seed_reqs})).await.0, 200);
    assert_eq!(http_raw(&es, "PUT", "/bk_es", Some(&tok), "application/json", br#"{"mappings":{"properties":{"title":{"type":"text"},"score":{"type":"long"}}}}"#).await.0, 200);
    let es_seed: String = (0..20usize).map(|i| format!("{{\"index\":{{\"_id\":\"e{i}\"}}}}\n{{\"title\":\"backup doc {i}\",\"score\":{i}}}\n")).collect();
    assert_eq!(http_raw(&es, "POST", "/bk_es/_bulk", Some(&tok), "application/json", es_seed.as_bytes()).await.0, 200);
    assert_eq!(http_raw(&s3, "PUT", "/bk-s3", Some(&tok), "", &[]).await.0, 200);
    for i in 0..20usize { assert_eq!(http_raw(&s3, "PUT", &format!("/bk-s3/keep-{i:02}.txt"), Some(&tok), "text/plain", format!("bk-s3-{i:02}").as_bytes()).await.0, 200); }

    let stop = Arc::new(AtomicBool::new(false));
    let mut writers = tokio::task::JoinSet::new();
    let (st1, ha, tk1) = (Arc::clone(&stop), hrana.clone(), tok.clone());
    writers.spawn(async move {
        let mut id = 1000i64;
        while !st1.load(Ordering::Relaxed) {
            let reqs: Vec<Json> = (0..10).map(|_| { id += 1; json!({"type":"execute","stmt":{"sql":format!("INSERT INTO bk_t VALUES ({id}, {}, 'live-{id}')", id % 5)}}) }).chain(std::iter::once(json!({"type":"close"}))).collect();
            let _ = hrana_post(&ha, "/v3/pipeline", &tk1, "default", json!({"requests": reqs})).await;
        }
    });
    let (st2, ea, tk2) = (Arc::clone(&stop), es.clone(), tok.clone());
    writers.spawn(async move {
        let mut r = 1usize;
        while !st2.load(Ordering::Relaxed) {
            let nd: String = (0..10usize).map(|i| format!("{{\"update\":{{\"_id\":\"e{i}\"}}}}\n{{\"doc\":{{\"score\":{}}}}}\n", r * 100 + i)).collect();
            let _ = http_raw(&ea, "POST", "/bk_es/_bulk", Some(&tk2), "application/json", nd.as_bytes()).await;
            r += 1;
        }
    });
    let (st3, sa, tk3) = (Arc::clone(&stop), s3.clone(), tok.clone());
    writers.spawn(async move {
        let mut k = 0usize;
        while !st3.load(Ordering::Relaxed) {
            let _ = http_raw(&sa, "PUT", &format!("/bk-s3/churn-{}.txt", k % 8), Some(&tk3), "text/plain", b"live-churn").await;
            k += 1;
        }
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(http_raw(&ctrl, "POST", "/admin/backup?dest=snap-live", None, "", &[]).await.0, 401);
    assert_eq!(http_raw(&ctrl, "POST", "/admin/backup?dest=../escape", Some(&tok), "", &[]).await.0, 400);
    let (bs, bb) = http_raw(&ctrl, "POST", "/admin/backup?dest=snap-live", Some(&tok), "", &[]).await;
    assert_eq!(bs, 200, "live backup failed: {bb}");
    stop.store(true, Ordering::Relaxed);
    while let Some(r) = writers.join_next().await { r.expect("writer"); }

    let dest_dir = PathBuf::from(serde_json::from_str::<Json>(&bb).unwrap()["dest_dir"].as_str().unwrap());
    let p2 = common::reserve_port_block(14);
    let restore_root = tmp.path().join("restored");
    copy_dir_all(&dest_dir, &restore_root.join(format!("127.0.0.1:{p2}")));
    let mut dst = spawn_with_extent(&restore_root, p2, common::free_port());
    let tok2 = wait_ext_ready(&mut dst).await;

    let (h2, e2, s2) = (format!("127.0.0.1:{}", p2 + 11), format!("127.0.0.1:{}", p2 + 9), format!("127.0.0.1:{}", p2 + 10));
    let (qs, qr) = hrana_post(&h2, "/v3/pipeline", &tok2, "default", json!({
        "requests": [
            {"type": "execute", "stmt": {"sql": "SELECT COUNT(*) FROM bk_t"}},
            {"type": "execute", "stmt": {"sql": "SELECT COUNT(*) FROM bk_t WHERE cat = 0"}},
            {"type": "execute", "stmt": {"sql": "SELECT COUNT(*) FROM bk_t WHERE cat = 1"}},
            {"type": "execute", "stmt": {"sql": "SELECT COUNT(*) FROM bk_t WHERE cat = 2"}},
            {"type": "execute", "stmt": {"sql": "SELECT COUNT(*) FROM bk_t WHERE cat = 3"}},
            {"type": "execute", "stmt": {"sql": "SELECT COUNT(*) FROM bk_t WHERE cat = 4"}},
            {"type": "close"}
        ]
    })).await;
    assert_eq!(qs, 200, "{qr}");
    let total: i64 = qr["results"][0]["response"]["result"]["rows"][0][0]["value"].as_str().unwrap().parse().unwrap();
    let by_cat: i64 = (1..=5).map(|i| qr["results"][i]["response"]["result"]["rows"][0][0]["value"].as_str().unwrap().parse::<i64>().unwrap()).sum();
    assert!(total >= 50 && total == by_cat, "SQL primary vs secondary index count mismatch: total={total} by_cat={by_cat}");
    let (ec_s, ec_b) = http_raw(&e2, "POST", "/bk_es/_count", Some(&tok2), "application/json", b"{}").await;
    assert_eq!((ec_s, serde_json::from_str::<Json>(&ec_b).unwrap()["count"].as_u64()), (200, Some(20)));
    for i in 0..20usize {
        let (gs, gb) = http_raw(&s2, "GET", &format!("/bk-s3/keep-{i:02}.txt"), Some(&tok2), "", &[]).await;
        assert_eq!((gs, gb.as_str()), (200, format!("bk-s3-{i:02}").as_str()));
    }
    drop((dst, src));
}
