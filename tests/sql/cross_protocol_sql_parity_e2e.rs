//! Four-protocol SQL interoperability & cold-restart parity E2E (`25-3`):
//! drives MySQL Wire (`mysql_async`), PGWire v3 (raw TCP Simple + Extended),
//! Hrana HTTP v3 (`/v3/pipeline`), and UDS SQLite-Proxy (`rdb_sql_client` over
//! `rdb.sock`) concurrently against ONE real `rdb standalone` OS process.

use crate::common;

use std::io::{Read as StdRead, Seek, SeekFrom};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{cmd_one_shot, contains_bytes};
use mysql_async::prelude::Queryable;
use mysql_async::OptsBuilder;
use rdb::sql::pg::types::{OID_INT8, OID_TEXT};
use rdb::sql::pg::wire::{md5_password_hash, read_cstr};
use rdb_sql_client::{params, RdbDatabase, RdbEndpoint};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct SqlProc { child: Child, dir: PathBuf, uds_dir: PathBuf, stderr_path: PathBuf, port: u16 }

impl Drop for SqlProc {
    fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}

fn addr_at(p: &SqlProc, off: u16) -> String { format!("127.0.0.1:{}", p.port + off) }

fn proc_token(p: &SqlProc) -> String {
    std::fs::read_to_string(p.dir.join("standalone_token")).unwrap_or_default().trim().to_string()
}

fn stderr_tail(p: &SqlProc) -> String {
    let Ok(mut f) = std::fs::File::open(&p.stderr_path) else { return "<no stderr>".into(); };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut s = String::new();
    let _ = f.read_to_string(&mut s);
    s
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
    panic!("no free 14-port block");
}

fn spawn_sql_proc(dir: &Path, uds_dir: &Path, port: u16) -> SqlProc {
    std::fs::create_dir_all(dir).expect("mkdir");
    std::fs::create_dir_all(uds_dir).expect("mkdir uds");
    let stderr_path = dir.join("stderr.log");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(&stderr_path).expect("log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args(["standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft"])
        .arg("--dir").arg(dir).arg("--unix-socket-dir").arg(uds_dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RDB_DEBUG_REPL", "RUST_LOG"] { cmd.env_remove(k); }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn");
    SqlProc { child, dir: dir.to_path_buf(), uds_dir: uds_dir.to_path_buf(), stderr_path, port }
}

fn restart_sql_proc(p: &mut SqlProc) {
    let _ = p.child.kill(); let _ = p.child.wait();
    *p = spawn_sql_proc(&p.dir, &p.uds_dir, p.port);
}

async fn wait_all_sql_fronts_ready(p: &mut SqlProc) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    let sock = p.uds_dir.join("rdb.sock");
    loop {
        if let Ok(Some(ex)) = p.child.try_wait() {
            panic!("rdb exited early ({ex})\n{}", stderr_tail(p));
        }
        let tok = proc_token(p);
        if !tok.is_empty() && sock.exists() {
            let pong = cmd_one_shot(&addr_at(p, 0), &tok, &[b"PING"]).await;
            if contains_bytes(&pong, b"PONG")
                && TcpStream::connect(addr_at(p, 5)).await.is_ok()
                && TcpStream::connect(addr_at(p, 11)).await.is_ok()
                && TcpStream::connect(addr_at(p, 12)).await.is_ok()
            {
                return tok;
            }
        }
        assert!(Instant::now() < deadline, "sql fronts not ready\n{}", stderr_tail(p));
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

async fn mysql_conn(port: u16, tok: &str) -> mysql_async::Conn {
    let opts = OptsBuilder::default().ip_or_hostname("127.0.0.1").tcp_port(port).user(Some("root")).pass(Some(tok));
    mysql_async::Conn::new(opts).await.expect("mysql connect")
}

async fn pg_send(s: &mut TcpStream, tag: u8, payload: &[u8]) {
    let mut b = Vec::with_capacity(5 + payload.len());
    b.push(tag);
    b.extend_from_slice(&((4 + payload.len()) as u32).to_be_bytes());
    b.extend_from_slice(payload);
    s.write_all(&b).await.expect("pg write");
}

async fn pg_recv(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut h = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut h)).await.expect("pg tmo").expect("pg h");
    let len = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    if !body.is_empty() {
        tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut body)).await.expect("pg tmo").expect("pg b");
    }
    (h[0], body)
}

async fn pg_until_ready(s: &mut TcpStream) -> (Vec<(u8, Vec<u8>)>, u8) {
    let mut msgs = Vec::new();
    loop {
        let (t, b) = pg_recv(s).await;
        if t == b'Z' { return (msgs, b[0]); }
        msgs.push((t, b));
    }
}

async fn pg_connect(addr: &str, pw: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.expect("pg conn");
    s.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]).await.unwrap();
    let mut ssl = [0u8; 1];
    s.read_exact(&mut ssl).await.unwrap();
    assert_eq!(ssl[0], b'N');
    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"user\0root\0database\0default\0\0");
    s.write_all(&((4 + body.len()) as u32).to_be_bytes()).await.unwrap();
    s.write_all(&body).await.unwrap();
    let (tag, auth) = pg_recv(&mut s).await;
    assert_eq!(tag, b'R');
    let salt: [u8; 4] = auth[4..8].try_into().unwrap();
    let mut pw_b = md5_password_hash("root", pw, salt).into_bytes();
    pw_b.push(0);
    pg_send(&mut s, b'p', &pw_b).await;
    let (t2, _) = pg_recv(&mut s).await;
    assert_eq!(t2, b'R');
    assert_eq!(pg_until_ready(&mut s).await.1, b'I');
    s
}

async fn pg_query(s: &mut TcpStream, sql: &str) -> (Vec<Vec<Option<String>>>, bool) {
    let mut p = sql.as_bytes().to_vec();
    p.push(0);
    pg_send(s, b'Q', &p).await;
    let (msgs, _) = pg_until_ready(s).await;
    let had_err = msgs.iter().any(|(t, _)| *t == b'E');
    let mut rows = Vec::new();
    for (t, b) in msgs {
        if t == b'D' {
            let n = i16::from_be_bytes([b[0], b[1]]) as usize;
            let (mut row, mut pos) = (Vec::with_capacity(n), 2usize);
            for _ in 0..n {
                let flen = i32::from_be_bytes(b[pos..pos + 4].try_into().unwrap());
                pos += 4;
                if flen < 0 { row.push(None); }
                else {
                    let u = flen as usize;
                    row.push(Some(String::from_utf8_lossy(&b[pos..pos + u]).into_owned()));
                    pos += u;
                }
            }
            rows.push(row);
        } else if t == b'E' {
            let _ = read_cstr(&b, 1);
        }
    }
    (rows, had_err)
}

async fn pg_extended_exec(s: &mut TcpStream, sql: &str, params: &[(i32, &str)]) {
    let mut parse = b"\0".to_vec();
    parse.extend_from_slice(sql.as_bytes()); parse.push(0);
    parse.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for (oid, _) in params { parse.extend_from_slice(&oid.to_be_bytes()); }
    pg_send(s, b'P', &parse).await;
    let mut bind = b"\0\0\0\0".to_vec();
    bind.extend_from_slice(&(params.len() as i16).to_be_bytes());
    for (_, v) in params {
        bind.extend_from_slice(&(v.len() as i32).to_be_bytes());
        bind.extend_from_slice(v.as_bytes());
    }
    bind.extend_from_slice(&0i16.to_be_bytes());
    pg_send(s, b'B', &bind).await;
    let mut exec = b"\0".to_vec();
    exec.extend_from_slice(&0i32.to_be_bytes());
    pg_send(s, b'E', &exec).await;
    pg_send(s, b'S', &[]).await;
    let (msgs, _) = pg_until_ready(s).await;
    assert!(!msgs.iter().any(|(t, _)| *t == b'E'), "pg extended error on {sql}: {msgs:?}");
}

async fn hrana_v3(addr: &str, tok: &str, payload: serde_json::Value) -> serde_json::Value {
    let body = payload.to_string();
    let mut sock = TcpStream::connect(addr).await.expect("hrana conn");
    let req = format!(
        "POST /v3/pipeline HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(req.as_bytes()).await.expect("hw");
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.expect("hr");
    let pos = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("hdr");
    assert!(String::from_utf8_lossy(&raw[..pos]).contains(" 200 "));
    serde_json::from_slice(&raw[pos + 4..]).expect("hrana json")
}

async fn verify_four_protocol_parity(
    p: &SqlProc, tok: &str, expected_bal: i64, expected_orders: i64, expected_sum: i64, expected_audit: i64,
) {
    let q_summary = "SELECT a.id, a.name, a.balance, json_extract(a.meta, '$.tier'), COUNT(o.id), SUM(o.amount) \
                     FROM accounts a JOIN orders o ON o.acct_id = a.id \
                     GROUP BY a.id, a.name, a.balance, a.meta ORDER BY a.id";

    // 1. MySQL Wire
    let mut mc = mysql_conn(p.port + 5, tok).await;
    let m_rows: Vec<(i64, String, i64, String, i64, i64)> = mc.query(q_summary).await.expect("mysql sum");
    assert_eq!(m_rows, vec![(1, "alice".into(), expected_bal, "gold".into(), expected_orders, expected_sum)]);
    let m_aud: Vec<i64> = mc.query("SELECT COUNT(*) FROM audit_log").await.expect("mysql aud");
    assert_eq!(m_aud, vec![expected_audit]);
    let m_accts: Vec<i64> = mc.query("SELECT id FROM accounts ORDER BY id").await.expect("mysql accts");
    assert_eq!(m_accts, vec![1]);

    // 2. PGWire v3
    let mut pg = pg_connect(&addr_at(p, 12), tok).await;
    let (pg_rows, err) = pg_query(&mut pg, q_summary).await;
    assert!(!err && pg_rows.len() == 1);
    assert_eq!(pg_rows[0], vec![
        Some("1".into()), Some("alice".into()), Some(expected_bal.to_string()),
        Some("gold".into()), Some(expected_orders.to_string()), Some(expected_sum.to_string()),
    ]);
    let (pg_aud, _) = pg_query(&mut pg, "SELECT COUNT(*) FROM audit_log").await;
    assert_eq!(pg_aud[0][0].as_deref(), Some(expected_audit.to_string().as_str()));

    // 3. Hrana HTTP v3
    let hr = hrana_v3(&addr_at(p, 11), tok, serde_json::json!({
        "requests": [
            {"type": "execute", "stmt": {"sql": q_summary}},
            {"type": "execute", "stmt": {"sql": "SELECT COUNT(*) FROM audit_log"}},
            {"type": "close"}
        ]
    })).await;
    let hrow = &hr["results"][0]["response"]["result"]["rows"][0];
    assert_eq!((&hrow[0]["value"], &hrow[1]["value"], &hrow[3]["value"]), (&serde_json::json!("1"), &serde_json::json!("alice"), &serde_json::json!("gold")));
    assert_eq!((&hrow[2]["value"], &hrow[4]["value"], &hrow[5]["value"]), (&serde_json::json!(expected_bal.to_string()), &serde_json::json!(expected_orders.to_string()), &serde_json::json!(expected_sum.to_string())));
    assert_eq!(hr["results"][1]["response"]["result"]["rows"][0][0]["value"], expected_audit.to_string());

    // 4. UDS SQLite-Proxy (`rdb_sql_client` over `rdb.sock`)
    let db = RdbDatabase::open(RdbEndpoint::UnixSocket { path: p.uds_dir.join("rdb.sock"), token: tok.to_string() }).expect("uds db");
    let conn = db.connect().expect("uds conn");
    let row = conn.query_row(q_summary, ()).await.expect("uds sum");
    assert_eq!((row.get::<i64>(0).unwrap(), row.get::<String>(1).unwrap(), row.get::<i64>(2).unwrap()), (1, "alice".into(), expected_bal));
    assert_eq!((row.get::<String>(3).unwrap(), row.get::<i64>(4).unwrap(), row.get::<i64>(5).unwrap()), ("gold".into(), expected_orders, expected_sum));
    assert_eq!(conn.query_row("SELECT COUNT(*) FROM audit_log", ()).await.expect("uds aud").get::<i64>(0).unwrap(), expected_audit);
}

#[tokio::test]
async fn cross_protocol_sql_parity_and_cold_restart_e2e() {
    let root = tempfile::tempdir().expect("tempdir");
    let port = reserve_port_block();
    let mut proc = spawn_sql_proc(&root.path().join("data"), &root.path().join("uds"), port);
    let tok = wait_all_sql_fronts_ready(&mut proc).await;

    // Phase 1: MySQL Wire creates schema (FK ON DELETE CASCADE + CHECK + DEFAULT + TRIGGER + JSON1).
    {
        let mut mc = mysql_conn(port + 5, &tok).await;
        mc.query_drop("CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT NOT NULL, balance INTEGER NOT NULL DEFAULT 0 CHECK (balance >= 0), meta TEXT NOT NULL DEFAULT '{}')").await.expect("t1");
        mc.query_drop("CREATE TABLE orders (id INTEGER PRIMARY KEY, acct_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE, amount INTEGER NOT NULL, tag TEXT NOT NULL)").await.expect("t2");
        mc.query_drop("CREATE TABLE audit_log (id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT NOT NULL)").await.expect("t3");
        mc.query_drop("CREATE TRIGGER trg_order_audit AFTER INSERT ON orders BEGIN INSERT INTO audit_log(msg) VALUES (NEW.tag); END").await.expect("trg");
    }

    // Phase 2: Interleaved parameterized DML & explicit txns across PGWire, Hrana v3, UDS Proxy & MySQL.
    {
        let mut pg = pg_connect(&addr_at(&proc, 12), &tok).await;
        pg_extended_exec(&mut pg, "INSERT INTO accounts (id, name, balance, meta) VALUES ($1, $2, $3, $4)", &[(OID_INT8, "1"), (OID_TEXT, "alice"), (OID_INT8, "500"), (OID_TEXT, r#"{"tier":"gold","score":95}"#)]).await;
        assert!(!pg_query(&mut pg, "BEGIN").await.1);
        pg_extended_exec(&mut pg, "INSERT INTO orders (id, acct_id, amount, tag) VALUES ($1, $2, $3, $4)", &[(OID_INT8, "10"), (OID_INT8, "1"), (OID_INT8, "120"), (OID_TEXT, "pg-order")]).await;
        assert!(!pg_query(&mut pg, "COMMIT").await.1);
        // CHECK violation must be rejected across PGWire.
        assert!(pg_query(&mut pg, "INSERT INTO accounts (id, name, balance) VALUES (77, 'neg', -5)").await.1);
    }
    {
        let r_ok = hrana_v3(&addr_at(&proc, 11), &tok, serde_json::json!({
            "requests": [
                {"type": "execute", "stmt": {"sql": "BEGIN"}},
                {"type": "execute", "stmt": {"sql": "INSERT INTO accounts (id, name, balance, meta) VALUES (?, ?, ?, ?)",
                    "args": [{"type":"integer","value":"2"},{"type":"text","value":"bob"},{"type":"integer","value":"300"},{"type":"text","value":"{\"tier\":\"silver\"}"}]}},
                {"type": "execute", "stmt": {"sql": "INSERT INTO orders (id, acct_id, amount, tag) VALUES (20, 2, 75, 'hrana-order')"}},
                {"type": "execute", "stmt": {"sql": "COMMIT"}},
                {"type": "close"}
            ]
        })).await;
        assert_eq!(r_ok["results"][3]["type"], "ok");
        // Explicit Hrana v3 ROLLBACK leaves zero ghost rows.
        let r_rb = hrana_v3(&addr_at(&proc, 11), &tok, serde_json::json!({
            "requests": [
                {"type": "execute", "stmt": {"sql": "BEGIN"}},
                {"type": "execute", "stmt": {"sql": "INSERT INTO accounts (id, name, balance) VALUES (99, 'rb', 1)"}},
                {"type": "execute", "stmt": {"sql": "ROLLBACK"}},
                {"type": "close"}
            ]
        })).await;
        assert_eq!(r_rb["results"][2]["type"], "ok");
    }
    {
        let db = RdbDatabase::open(RdbEndpoint::UnixSocket {
            path: proc.uds_dir.join("rdb.sock"), token: tok.clone(),
        }).expect("uds");
        let conn = db.connect().expect("uds conn");
        conn.execute("INSERT INTO orders (id, acct_id, amount, tag) VALUES (?, ?, ?, ?)", params![30i64, 1i64, 50i64, "uds-order"]).await.expect("uds ins");
        let tx = conn.transaction().await.expect("uds tx");
        tx.execute("UPDATE accounts SET balance = balance - ? WHERE id = ?", params![170i64, 1i64]).await.expect("uds upd");
        tx.commit().await.expect("uds commit");
        // Uncommitted UDS transaction dropped -> auto-rollback.
        {
            let tx_drop = conn.transaction().await.expect("uds tx2");
            tx_drop.execute("INSERT INTO accounts (id, name, balance) VALUES (98, 'uds-drop', 1)", ()).await.expect("ins drop");
        }
        // Separate X-Rdb-Database namespace over UDS stays isolated from default DB.
        let iso = RdbDatabase::open_with_database(
            RdbEndpoint::UnixSocket { path: proc.uds_dir.join("rdb.sock"), token: tok.clone() },
            Some("proxy-iso-e2e".into()),
        ).expect("iso");
        let ic = iso.connect().expect("iso conn");
        assert!(ic.query("SELECT * FROM accounts", ()).await.is_err(), "isolated proxy DB must not see default tables");
    }
    // Abrupt TCP disconnect auto-rollback on BOTH MySQL & PGWire!
    {
        let mut mc_drop = mysql_conn(port + 5, &tok).await;
        mc_drop.query_drop("BEGIN").await.expect("m begin");
        mc_drop.query_drop("INSERT INTO accounts (id, name, balance) VALUES (888, 'ghost-my', 10)").await.expect("m ghost");
        drop(mc_drop);

        let mut pg_drop = pg_connect(&addr_at(&proc, 12), &tok).await;
        assert!(!pg_query(&mut pg_drop, "BEGIN").await.1);
        assert!(!pg_query(&mut pg_drop, "INSERT INTO accounts (id, name, balance) VALUES (889, 'ghost-pg', 10)").await.1);
        drop(pg_drop);
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    // Cross-protocol FK ON DELETE CASCADE via MySQL deletes Bob + Bob's order(20).
    {
        let mut mc = mysql_conn(port + 5, &tok).await;
        mc.query_drop("DELETE FROM accounts WHERE id = 2").await.expect("del bob");
    }

    // Phase 3: Verify 100% 4-protocol parity BEFORE restart (alice bal=330, 2 orders sum=170, 3 audit rows).
    verify_four_protocol_parity(&proc, &tok, 330, 2, 170, 3).await;

    // Phase 4: Cold OS restart (kill + respawn same --dir) -> verify 100% RPO=0 across all 4 protocols!
    restart_sql_proc(&mut proc);
    let tok_re = wait_all_sql_fronts_ready(&mut proc).await;
    assert_eq!(tok_re, tok);
    verify_four_protocol_parity(&proc, &tok_re, 330, 2, 170, 3).await;

    // Post-restart write via Hrana v3 immediately visible across MySQL, PGWire, and UDS SQLite-Proxy!
    let r_post = hrana_v3(&addr_at(&proc, 11), &tok_re, serde_json::json!({
        "requests": [
            {"type": "execute", "stmt": {"sql": "INSERT INTO orders (id, acct_id, amount, tag) VALUES (40, 1, 30, 'post-restart')"}},
            {"type": "close"}
        ]
    })).await;
    assert_eq!(r_post["results"][0]["type"], "ok");
    verify_four_protocol_parity(&proc, &tok_re, 330, 3, 200, 4).await;
}
