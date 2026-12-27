//! Round-8 deep real-wire PGWire v3, MySQL Binary Prepared & 4-protocol SQL interop E2E (`31-2`):
//! 1. PGWire 100-op single-write Extended pipeline + mid-pipeline error `skip_until_sync` & `'E'` recovery;
//! 2. PGWire `CancelRequest(57014)` + binary `DATE`/`TIMESTAMP`/`NUMERIC`/`BYTEA` + 500-key `IN` `SIGKILL`;
//! 3. MySQL Binary Prepared (`PREPARE`/`EXECUTE`/`CLOSE`) + chained CTE + `TRIGGER` + `FK CASCADE` + `SIGKILL`;
//! 4. PGWire + MySQL + Hrana v3 + real `librdb_sqlite_proxy.so` C-ABI 4-protocol `SIGKILL` convergence.

use std::path::Path;
use std::time::{Duration, Instant};

use mysql_async::prelude::*;
use mysql_async::{OptsBuilder, Params, Value as MVal};
use rdb::sql::pg::types::{OID_BYTEA, OID_DATE, OID_INT8, OID_NUMERIC, OID_TEXT, OID_TIMESTAMP};
use rdb::sql::pg::wire::md5_password_hash;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::common;
use crate::pg_wire_deep_e2e::{
    build_bind, build_exec, build_parse, pg_data_row, pg_recv, pg_send, pg_simple, pg_sqlstate,
    pg_until_ready,
};
use crate::sqlite_proxy_cabi_chaos_e2e::{
    spawn_standalone, stderr_tail, wait_uds_ready, StandaloneGuard,
};
use crate::sqlite_proxy_cabi_deep_e2e::{
    hrana_post, locate_proxy_assert_zero_sqlite3, run_py_cabi, setup_dirs,
};

async fn wait_sql_fronts_ready(p: &mut StandaloneGuard) -> String {
    let tok = wait_uds_ready(p).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if TcpStream::connect(format!("127.0.0.1:{}", p.port + 5)).await.is_ok()
            && TcpStream::connect(format!("127.0.0.1:{}", p.port + 11)).await.is_ok()
            && TcpStream::connect(format!("127.0.0.1:{}", p.port + 12)).await.is_ok()
        {
            return tok;
        }
        assert!(Instant::now() < deadline, "sql fronts not ready\n{}", stderr_tail(p));
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
}

async fn sigkill_and_restart(srv: &mut StandaloneGuard, data: &Path, uds: &Path, port: u16, tok: &str) {
    let _ = srv.child.kill();
    let _ = srv.child.wait();
    *srv = spawn_standalone(data, uds, port);
    assert_eq!(wait_sql_fronts_ready(srv).await, tok);
}

async fn pg_connect_with_key(addr: &str, pw: &str) -> (TcpStream, i32, i32) {
    let mut s = TcpStream::connect(addr).await.expect("pg connect");
    let _ = s.set_nodelay(true);
    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"user\0root\0database\0default\0\0");
    s.write_all(&((4 + body.len()) as u32).to_be_bytes()).await.unwrap();
    s.write_all(&body).await.unwrap();
    let (tag, auth) = pg_recv(&mut s).await;
    assert_eq!((tag, i32::from_be_bytes(auth[0..4].try_into().unwrap())), (b'R', 5));
    let mut pw_buf = md5_password_hash("root", pw, auth[4..8].try_into().unwrap()).into_bytes();
    pw_buf.push(0);
    pg_send(&mut s, b'p', &pw_buf).await;
    let (t2, b2) = pg_recv(&mut s).await;
    assert_eq!((t2, &b2[..]), (b'R', &0i32.to_be_bytes()[..]));
    let (msgs, ready) = pg_until_ready(&mut s).await;
    assert_eq!(ready, b'I');
    let key = msgs.iter().find_map(|(t, b)| {
        (*t == b'K' && b.len() == 8).then(|| (
            i32::from_be_bytes(b[0..4].try_into().unwrap()),
            i32::from_be_bytes(b[4..8].try_into().unwrap()),
        ))
    }).expect("BackendKeyData ('K') must be sent during startup");
    (s, key.0, key.1)
}

async fn pg_send_cancel(addr: &str, pid: i32, secret: i32) {
    let mut c = TcpStream::connect(addr).await.expect("cancel tcp");
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(&16u32.to_be_bytes());
    buf.extend_from_slice(&80_877_102u32.to_be_bytes());
    buf.extend_from_slice(&pid.to_be_bytes());
    buf.extend_from_slice(&secret.to_be_bytes());
    c.write_all(&buf).await.expect("write cancel");
    let _ = c.flush().await;
}

fn push_pg_frame(buf: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    buf.push(tag);
    buf.extend_from_slice(&((4 + payload.len()) as u32).to_be_bytes());
    buf.extend_from_slice(payload);
}

async fn mysql_conn(port: u16, tok: &str) -> mysql_async::Conn {
    let opts = OptsBuilder::default().ip_or_hostname("127.0.0.1").tcp_port(port).user(Some("root")).pass(Some(tok));
    mysql_async::Conn::new(opts).await.expect("mysql connect")
}

#[tokio::test]
async fn pgwire_extended_pipeline_100_ops_and_skip_until_sync_recovery() {
    let port = common::reserve_port_block(14);
    let (root, data, uds, _) = setup_dirs("31-2-pgpipe", port);
    let mut srv = spawn_standalone(&data, &uds, port);
    let tok = wait_sql_fronts_ready(&mut srv).await;
    let (mut pg, _, _) = pg_connect_with_key(&format!("127.0.0.1:{}", port + 12), &tok).await;

    assert_eq!(pg_simple(&mut pg, "CREATE TABLE pipe_t (id BIGINT PRIMARY KEY, val INT NOT NULL)").await.1, b'I');
    let vals: Vec<String> = (1..=100).map(|i| format!("({i}, {})", i * 10)).collect();
    assert_eq!(pg_simple(&mut pg, &format!("INSERT INTO pipe_t VALUES {}", vals.join(","))).await.1, b'I');

    let mut prep = Vec::new();
    push_pg_frame(&mut prep, b'P', &build_parse("p_get", "SELECT id, val FROM pipe_t WHERE id = $1", &[OID_INT8]));
    push_pg_frame(&mut prep, b'S', &[]);
    pg.write_all(&prep).await.unwrap();
    let (pm, st) = pg_until_ready(&mut pg).await;
    assert_eq!(st, b'I');
    assert!(pm.iter().any(|(t, _)| *t == b'1'));

    let mut wave = Vec::with_capacity(8192);
    for i in 1..=100i64 {
        let key = if i == 100 { 9999i64 } else { i };
        if i % 2 == 0 {
            let b = key.to_be_bytes();
            push_pg_frame(&mut wave, b'B', &build_bind("", "p_get", &[1], &[Some(&b)], &[0]));
        } else {
            let s = key.to_string();
            push_pg_frame(&mut wave, b'B', &build_bind("", "p_get", &[0], &[Some(s.as_bytes())], &[0]));
        }
        push_pg_frame(&mut wave, b'E', &build_exec("", 0));
    }
    push_pg_frame(&mut wave, b'S', &[]);
    pg.write_all(&wave).await.unwrap();
    let (msgs, st) = pg_until_ready(&mut pg).await;
    assert_eq!(st, b'I');
    let binds = msgs.iter().filter(|(t, _)| *t == b'2').count();
    let rows: Vec<(i64, i64)> = msgs.iter().filter(|(t, _)| *t == b'D').map(|(_, b)| {
        let c = pg_data_row(b);
        (std::str::from_utf8(c[0].as_ref().unwrap()).unwrap().parse().unwrap(),
         std::str::from_utf8(c[1].as_ref().unwrap()).unwrap().parse().unwrap())
    }).collect();
    let completes: Vec<&str> = msgs.iter().filter(|(t, _)| *t == b'C')
        .map(|(_, b)| std::str::from_utf8(&b[..b.len() - 1]).unwrap()).collect();
    assert_eq!((binds, rows.len(), completes.len()), (100, 99, 100));
    assert_eq!(rows, (1..=99i64).map(|i| (i, i * 10)).collect::<Vec<_>>());
    assert_eq!(completes[99], "SELECT 0");

    assert_eq!(pg_simple(&mut pg, "BEGIN").await.1, b'T');
    let mut bad = Vec::new();
    push_pg_frame(&mut bad, b'P', &build_parse("p_ins", "INSERT INTO pipe_t VALUES ($1, $2)", &[OID_INT8, OID_INT8]));
    push_pg_frame(&mut bad, b'B', &build_bind("", "p_ins", &[0, 0], &[Some(b"201"), Some(b"1")], &[]));
    push_pg_frame(&mut bad, b'E', &build_exec("", 0));
    push_pg_frame(&mut bad, b'B', &build_bind("", "p_ins", &[0, 0], &[Some(b"202"), None], &[]));
    push_pg_frame(&mut bad, b'E', &build_exec("", 0));
    for k in 203..=210i64 {
        let ks = k.to_string();
        push_pg_frame(&mut bad, b'B', &build_bind("", "p_ins", &[0, 0], &[Some(ks.as_bytes()), Some(b"9")], &[]));
        push_pg_frame(&mut bad, b'E', &build_exec("", 0));
    }
    push_pg_frame(&mut bad, b'S', &[]);
    pg.write_all(&bad).await.unwrap();
    let (em, est) = pg_until_ready(&mut pg).await;
    assert_eq!((est, em.iter().filter(|(t, _)| *t == b'C').count(), em.iter().filter(|(t, _)| *t == b'E').count()), (b'E', 1, 1));
    assert_eq!(pg_simple(&mut pg, "ROLLBACK").await.1, b'I');
    let (chk, cst) = pg_simple(&mut pg, "SELECT COUNT(*) FROM pipe_t").await;
    assert_eq!(cst, b'I');
    assert_eq!(pg_data_row(&chk.iter().find(|(t, _)| *t == b'D').unwrap().1)[0].as_deref(), Some(&b"100"[..]));
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn pgwire_cancel_request_57014_binary_temporal_and_sql_in_fast() {
    let port = common::reserve_port_block(14);
    let (root, data, uds, _) = setup_dirs("31-2-pgcancel", port);
    let mut srv = spawn_standalone(&data, &uds, port);
    let tok = wait_sql_fronts_ready(&mut srv).await;
    let pg_addr = format!("127.0.0.1:{}", port + 12);
    let (mut pg, pid, secret) = pg_connect_with_key(&pg_addr, &tok).await;

    let t0 = Instant::now();
    pg_send(&mut pg, b'Q', b"SELECT pg_sleep(5)\0").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    pg_send_cancel(&pg_addr, pid, secret ^ 0x5555).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    pg_send_cancel(&pg_addr, pid, secret).await;
    let (cm, cst) = pg_until_ready(&mut pg).await;
    assert_eq!(cst, b'I');
    assert!(t0.elapsed() < Duration::from_secs(2), "cancel took {:?}", t0.elapsed());
    assert_eq!(pg_sqlstate(&cm.iter().find(|(t, _)| *t == b'E').expect("57014 err").1), "57014");

    assert_eq!(pg_simple(&mut pg, "CREATE TABLE wire_types (id BIGINT PRIMARY KEY, d DATE, ts DATETIME, dec_v DECIMAL(12,2), raw BLOB)").await.1, b'I');
    let pg_days: i32 = 9_857;
    let pg_us: i64 = i64::from(pg_days) * 86_400 * 1_000_000 + 3_661_123_456;
    let raw_bin = b"\x00\x01\xfe\xffpg-bin";
    let mut bmsg = Vec::new();
    push_pg_frame(&mut bmsg, b'P', &build_parse("ins_t", "INSERT INTO wire_types VALUES ($1,$2,$3,$4,$5)", &[OID_INT8, OID_DATE, OID_TIMESTAMP, OID_NUMERIC, OID_BYTEA]));
    push_pg_frame(&mut bmsg, b'B', &build_bind("", "ins_t", &[1, 1, 1, 1, 1], &[
        Some(&1i64.to_be_bytes()), Some(&pg_days.to_be_bytes()), Some(&pg_us.to_be_bytes()), Some(b"12345.67"), Some(raw_bin),
    ], &[]));
    push_pg_frame(&mut bmsg, b'E', &build_exec("", 0));
    push_pg_frame(&mut bmsg, b'P', &build_parse("sel_t", "SELECT id, d, ts, dec_v, raw FROM wire_types WHERE id = $1", &[OID_INT8]));
    push_pg_frame(&mut bmsg, b'B', &build_bind("", "sel_t", &[1], &[Some(&1i64.to_be_bytes())], &[1]));
    push_pg_frame(&mut bmsg, b'E', &build_exec("", 0));
    push_pg_frame(&mut bmsg, b'S', &[]);
    pg.write_all(&bmsg).await.unwrap();
    let (bm, bst) = pg_until_ready(&mut pg).await;
    assert_eq!(bst, b'I');
    let dr = pg_data_row(&bm.iter().find(|(t, _)| *t == b'D').expect("wire_types row").1);
    assert_eq!(
        (dr[0].as_deref(), dr[1].as_deref(), dr[2].as_deref(), dr[3].as_deref(), dr[4].as_deref()),
        (Some(&1i64.to_be_bytes()[..]), Some(&pg_days.to_be_bytes()[..]), Some(&pg_us.to_be_bytes()[..]), Some(&b"12345.67"[..]), Some(&raw_bin[..]))
    );

    assert_eq!(pg_simple(&mut pg, "CREATE TABLE in_t (id BIGINT PRIMARY KEY, cat INT NOT NULL, v INT NOT NULL)").await.1, b'I');
    assert_eq!(pg_simple(&mut pg, "CREATE INDEX idx_in_cat ON in_t (cat)").await.1, b'I');
    let vals: Vec<String> = (1..=600).map(|i| format!("({i}, {}, {i})", i % 10)).collect();
    assert_eq!(pg_simple(&mut pg, &format!("INSERT INTO in_t VALUES {}", vals.join(","))).await.1, b'I');
    let in500 = (1..=500).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let in100 = (501..=600).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    assert_eq!(pg_simple(&mut pg, &format!("UPDATE in_t SET cat = 77, v = v + 10 WHERE id IN ({in500})")).await.1, b'I');
    assert_eq!(pg_simple(&mut pg, &format!("DELETE FROM in_t WHERE id IN ({in100})")).await.1, b'I');
    drop(pg);

    sigkill_and_restart(&mut srv, &data, &uds, port, &tok).await;
    let (mut pg2, _, _) = pg_connect_with_key(&pg_addr, &tok).await;
    let (rm, rst) = pg_simple(&mut pg2, "SELECT COUNT(*), SUM(v) FROM in_t WHERE cat = 77").await;
    assert_eq!(rst, b'I');
    let cols = pg_data_row(&rm.iter().find(|(t, _)| *t == b'D').unwrap().1);
    assert_eq!((cols[0].as_deref(), cols[1].as_deref()), (Some(&b"500"[..]), Some(&b"130250"[..])));
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mysql_binary_prepared_cte_trigger_fk_sigkill_recovery() {
    let port = common::reserve_port_block(14);
    let (root, data, uds, _) = setup_dirs("31-2-mysql", port);
    let mut srv = spawn_standalone(&data, &uds, port);
    let tok = wait_sql_fronts_ready(&mut srv).await;
    let mut conn = mysql_conn(port + 5, &tok).await;

    conn.ping().await.unwrap();
    conn.query_drop("CREATE TABLE depts (id INT PRIMARY KEY, name TEXT, emp_cnt INT NOT NULL, locked INT NOT NULL)").await.unwrap();
    conn.query_drop("CREATE TABLE emps (id INT PRIMARY KEY, dept_id INT NOT NULL REFERENCES depts(id) ON DELETE CASCADE, salary INT NOT NULL)").await.unwrap();
    conn.query_drop("CREATE INDEX idx_emp_dept ON emps (dept_id)").await.unwrap();
    conn.query_drop("CREATE TRIGGER trg_emp_ins AFTER INSERT ON emps FOR EACH ROW BEGIN UPDATE depts SET emp_cnt = emp_cnt + 1 WHERE id = NEW.dept_id; END").await.unwrap();
    conn.query_drop("CREATE TRIGGER trg_dept_lock BEFORE UPDATE ON depts FOR EACH ROW WHEN OLD.locked = 1 BEGIN SELECT RAISE(ABORT, 'dept locked'); END").await.unwrap();

    let p_dept = conn.prep("INSERT INTO depts (id, name, emp_cnt, locked) VALUES (?, ?, ?, ?)").await.unwrap();
    for (id, nm, lck) in [(1i64, "eng", 0i64), (2, "ops", 0), (3, "frozen", 1)] {
        conn.exec_drop(&p_dept, (id, nm, 0i64, lck)).await.unwrap();
    }
    conn.close(p_dept).await.unwrap();

    let p_emp = conn.prep("INSERT INTO emps (id, dept_id, salary) VALUES (?, ?, ?)").await.unwrap();
    for (id, d, sal) in [(10i64, 1i64, 100i64), (11, 1, 200), (12, 1, 300), (20, 2, 150), (21, 2, 250)] {
        conn.exec_drop(&p_emp, (id, d, sal)).await.unwrap();
    }
    assert!(conn.exec_drop(&p_emp, (30i64, 3i64, 999i64)).await.is_err());
    conn.close(p_emp).await.unwrap();

    let cte_rows: Vec<(i64, i64, i64)> = conn.query(
        "WITH d_sal AS (SELECT dept_id, SUM(salary) AS tot, COUNT(*) AS cnt FROM emps GROUP BY dept_id), \
         hi AS (SELECT dept_id, tot, cnt FROM d_sal WHERE tot >= 400) \
         SELECT dept_id, tot, cnt FROM hi ORDER BY dept_id"
    ).await.unwrap();
    assert_eq!(cte_rows, vec![(1, 600, 3), (2, 400, 2)]);
    assert!(conn.query_drop("WITH RECURSIVE r (n) AS (SELECT 1) SELECT n FROM r").await.is_err());

    let p_del = conn.prep("DELETE FROM depts WHERE id = ?").await.unwrap();
    conn.exec_drop(&p_del, Params::Positional(vec![MVal::Int(2)])).await.unwrap();
    conn.close(p_del).await.unwrap();
    let _ = conn.disconnect().await;

    sigkill_and_restart(&mut srv, &data, &uds, port, &tok).await;
    let mut c2 = mysql_conn(port + 5, &tok).await;
    let p_sel = c2.prep("SELECT d.emp_cnt, COUNT(e.id), SUM(e.salary) FROM depts d JOIN emps e ON d.id = e.dept_id WHERE d.id = ? GROUP BY d.emp_cnt").await.unwrap();
    let res: Vec<(i64, i64, i64)> = c2.exec(&p_sel, (1i64,)).await.unwrap();
    assert_eq!(res, vec![(3, 3, 600)]);
    c2.close(p_sel).await.unwrap();
    let rem_emp: Vec<i64> = c2.query("SELECT COUNT(*) FROM emps").await.unwrap();
    let trgs: Vec<i64> = c2.query("SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'").await.unwrap();
    assert_eq!((rem_emp, trgs), (vec![3], vec![2]));
    let _ = c2.disconnect().await;
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn four_sql_protocols_strong_consistency_interop_e2e() {
    let so = locate_proxy_assert_zero_sqlite3();
    let port = common::reserve_port_block(14);
    let (root, data, uds, work) = setup_dirs("31-2-4proto", port);
    let mut srv = spawn_standalone(&data, &uds, port);
    let tok = wait_sql_fronts_ready(&mut srv).await;
    let (pg_addr, hrana_addr) = (format!("127.0.0.1:{}", port + 12), format!("127.0.0.1:{}", port + 11));
    let uds_url = format!("unix://{}", uds.join("rdb.sock").display());
    let db_path = work.join("shared_default.db");
    std::fs::write(&db_path, format!(
        "RDBSQLITEPROXY01\n{{\"version\":1,\"endpoint\":\"{uds_url}\",\"database_id\":\"default\",\"read_preference\":\"primary\",\"ephemeral_memory\":false}}\n"
    )).unwrap();

    let (mut pg, _, _) = pg_connect_with_key(&pg_addr, &tok).await;
    assert_eq!(pg_simple(&mut pg, "CREATE TABLE interop_bank (id BIGINT PRIMARY KEY, owner TEXT NOT NULL, bal BIGINT NOT NULL)").await.1, b'I');
    assert_eq!(pg_simple(&mut pg, "CREATE INDEX idx_ib_owner ON interop_bank (owner)").await.1, b'I');
    let mut ins = Vec::new();
    push_pg_frame(&mut ins, b'P', &build_parse("ib_ins", "INSERT INTO interop_bank VALUES ($1, $2, $3)", &[OID_INT8, OID_TEXT, OID_INT8]));
    for i in 1..=300i64 {
        let (is, ow, bs) = (i.to_string(), format!("u{}", i % 5), (i * 100).to_string());
        push_pg_frame(&mut ins, b'B', &build_bind("", "ib_ins", &[0, 0, 0], &[Some(is.as_bytes()), Some(ow.as_bytes()), Some(bs.as_bytes())], &[]));
        push_pg_frame(&mut ins, b'E', &build_exec("", 0));
    }
    push_pg_frame(&mut ins, b'S', &[]);
    pg.write_all(&ins).await.unwrap();
    assert_eq!(pg_until_ready(&mut pg).await.1, b'I');
    drop(pg);

    let mut mc = mysql_conn(port + 5, &tok).await;
    let st_cnt = mc.prep("SELECT COUNT(*), SUM(bal) FROM interop_bank").await.unwrap();
    assert_eq!(mc.exec::<(i64, i64), _, _>(&st_cnt, ()).await.unwrap(), vec![(300, 4_515_000)]);
    mc.close(st_cnt).await.unwrap();
    for q in [
        "START TRANSACTION", "UPDATE interop_bank SET bal = bal + 500 WHERE id = 1", "COMMIT",
        "START TRANSACTION", "INSERT INTO interop_bank VALUES (9999, 'dirty', 999999)", "ROLLBACK",
    ] { mc.query_drop(q).await.unwrap(); }
    let _ = mc.disconnect().await;

    let in200 = (1..=200).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let in50 = (251..=300).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let (hs, hr) = hrana_post(&hrana_addr, "/v3/pipeline", &tok, "default", json!({
        "requests": [
            { "type": "execute", "stmt": { "sql": format!("UPDATE interop_bank SET bal = bal + 10 WHERE id IN ({in200})") } },
            { "type": "execute", "stmt": { "sql": format!("DELETE FROM interop_bank WHERE id IN ({in50})") } },
            { "type": "close" }
        ]
    })).await;
    assert_eq!((hs, hr["results"][0]["response"]["result"]["affected_row_count"].as_u64(), hr["results"][1]["response"]["result"]["affected_row_count"].as_u64()), (200, Some(200), Some(50)));

    run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
assert query_i64(h, "SELECT COUNT(*) FROM interop_bank") == 250
assert query_i64(h, "SELECT SUM(bal) FROM interop_bank") == 3140000
assert exec_rc(h, "BEGIN IMMEDIATE") == 0
assert exec_rc(h, "INSERT INTO interop_bank VALUES (500, 'cabi', 7777)") == 0
assert exec_rc(h, "COMMIT") == 0
lib.sqlite3_close_v2(h)
"#, &[db_path.to_str().unwrap()]);

    sigkill_and_restart(&mut srv, &data, &uds, port, &tok).await;
    let (mut pg2, _, _) = pg_connect_with_key(&pg_addr, &tok).await;
    let (pm, pst) = pg_simple(&mut pg2, "SELECT COUNT(*), SUM(bal) FROM interop_bank").await;
    assert_eq!(pst, b'I');
    let pc = pg_data_row(&pm.iter().find(|(t, _)| *t == b'D').unwrap().1);
    assert_eq!((pc[0].as_deref(), pc[1].as_deref()), (Some(&b"251"[..]), Some(&b"3147777"[..])));

    let mut mc2 = mysql_conn(port + 5, &tok).await;
    assert_eq!(mc2.query::<(i64, i64), _>("SELECT COUNT(*), SUM(bal) FROM interop_bank").await.unwrap(), vec![(251, 3_147_777)]);
    let _ = mc2.disconnect().await;

    let (hs2, hr2) = hrana_post(&hrana_addr, "/v3/pipeline", &tok, "default", json!({
        "requests": [{ "type": "execute", "stmt": { "sql": "SELECT COUNT(*), SUM(bal) FROM interop_bank" } }, { "type": "close" }]
    })).await;
    let hrow = &hr2["results"][0]["response"]["result"]["rows"][0];
    assert_eq!((hs2, hrow[0]["value"].as_str(), hrow[1]["value"].as_str()), (200, Some("251"), Some("3147777")));

    run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
assert query_i64(h, "SELECT COUNT(*) FROM interop_bank") == 251
assert query_i64(h, "SELECT SUM(bal) FROM interop_bank") == 3147777
assert query_i64(h, "SELECT bal FROM interop_bank WHERE id = 1") == 610
assert query_i64(h, "SELECT bal FROM interop_bank WHERE id = 500") == 7777
lib.sqlite3_close_v2(h)
"#, &[db_path.to_str().unwrap()]);
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}
