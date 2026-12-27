//! Deep real-wire PostgreSQL v3 (`PGWire`) E2E suite (`28-1`):
//! 1. `OID=0` automatic text parameter inference, `Describe('S')` & strict `22P02` guard
//! 2. Binary Bind & Result (`int4`/`int8`/`float8`/`bool`/`bytea`/`numeric`/`NULL`) + `ON CONFLICT ... RETURNING`
//! 3. `PortalSuspended` (`max_rows > 0`) multi-page streaming pagination & `Close('P'|'S')` lifecycle
//! 4. `25P02` failed-txn recovery (`ROLLBACK` & `SAVEPOINT`/`ROLLBACK TO`/`RELEASE`) + 16-way contention & TCP drop

use std::sync::Arc;
use std::time::Duration;

use rdb::sql::pg::types::{OID_BOOL, OID_BYTEA, OID_FLOAT8, OID_INT4, OID_INT8, OID_NUMERIC, OID_TEXT};
use rdb::sql::pg::wire::{md5_password_hash, read_cstr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;

pub(crate) async fn pg_send(s: &mut TcpStream, tag: u8, payload: &[u8]) {
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(tag); buf.extend_from_slice(&((4 + payload.len()) as u32).to_be_bytes()); buf.extend_from_slice(payload);
    s.write_all(&buf).await.expect("pg write");
}

pub(crate) async fn pg_recv(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut head)).await.expect("hd to").expect("hd");
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    if !body.is_empty() {
        tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut body)).await.expect("bd to").expect("bd");
    }
    (head[0], body)
}

pub(crate) async fn pg_until_ready(s: &mut TcpStream) -> (Vec<(u8, Vec<u8>)>, u8) {
    let mut out = Vec::new();
    loop {
        let (tag, body) = pg_recv(s).await;
        if tag == b'Z' { return (out, body[0]); }
        out.push((tag, body));
    }
}

pub(crate) fn pg_sqlstate(body: &[u8]) -> String {
    let mut pos = 0;
    while pos < body.len() && body[pos] != 0 {
        let code = body[pos];
        let (val, next) = read_cstr(body, pos + 1).expect("err cstr");
        if code == b'C' { return val.to_string(); }
        pos = next;
    }
    String::new()
}

fn pg_param_desc_oids(body: &[u8]) -> Vec<i32> {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    (0..n).map(|i| i32::from_be_bytes(body[2 + i * 4..6 + i * 4].try_into().unwrap())).collect()
}

pub(crate) fn pg_data_row(body: &[u8]) -> Vec<Option<Vec<u8>>> {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let (mut out, mut pos) = (Vec::with_capacity(n), 2);
    for _ in 0..n {
        let len = i32::from_be_bytes(body[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if len < 0 { out.push(None); }
        else { out.push(Some(body[pos..pos + len as usize].to_vec())); pos += len as usize; }
    }
    out
}

async fn pg_connect(addr: &str, user: &str, pw: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.expect("pg connect");
    let _ = s.set_nodelay(true);
    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend_from_slice(format!("user\0{user}\0database\0rdb\0\0").as_bytes());
    s.write_all(&((4 + body.len()) as u32).to_be_bytes()).await.unwrap();
    s.write_all(&body).await.unwrap();
    let (tag, auth) = pg_recv(&mut s).await;
    assert_eq!((tag, i32::from_be_bytes(auth[0..4].try_into().unwrap())), (b'R', 5));
    let mut pw_buf = md5_password_hash(user, pw, auth[4..8].try_into().unwrap()).into_bytes();
    pw_buf.push(0);
    pg_send(&mut s, b'p', &pw_buf).await;
    let (t2, b2) = pg_recv(&mut s).await;
    assert_eq!((t2, &b2[..]), (b'R', &0i32.to_be_bytes()[..]));
    assert_eq!(pg_until_ready(&mut s).await.1, b'I');
    s
}

pub(crate) async fn pg_simple(s: &mut TcpStream, sql: &str) -> (Vec<(u8, Vec<u8>)>, u8) {
    let mut p = sql.as_bytes().to_vec(); p.push(0); pg_send(s, b'Q', &p).await; pg_until_ready(s).await
}

pub(crate) fn build_parse(name: &str, sql: &str, oids: &[i32]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(name.as_bytes()); p.push(0); p.extend_from_slice(sql.as_bytes()); p.push(0);
    p.extend_from_slice(&(oids.len() as i16).to_be_bytes());
    for &o in oids { p.extend_from_slice(&o.to_be_bytes()); }
    p
}

pub(crate) fn build_bind(portal: &str, stmt: &str, pfmts: &[i16], pvals: &[Option<&[u8]>], rfmts: &[i16]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(portal.as_bytes()); p.push(0); p.extend_from_slice(stmt.as_bytes()); p.push(0);
    p.extend_from_slice(&(pfmts.len() as i16).to_be_bytes());
    for &f in pfmts { p.extend_from_slice(&f.to_be_bytes()); }
    p.extend_from_slice(&(pvals.len() as i16).to_be_bytes());
    for v in pvals {
        match v {
            None => p.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(b) => { p.extend_from_slice(&(b.len() as i32).to_be_bytes()); p.extend_from_slice(b); }
        }
    }
    p.extend_from_slice(&(rfmts.len() as i16).to_be_bytes());
    for &f in rfmts { p.extend_from_slice(&f.to_be_bytes()); }
    p
}

pub(crate) fn build_exec(portal: &str, max_rows: i32) -> Vec<u8> {
    let mut p = portal.as_bytes().to_vec(); p.push(0); p.extend_from_slice(&max_rows.to_be_bytes()); p
}

async fn boot_pg_node(tag: &str) -> (common::ProcNode, String, String, std::path::PathBuf) {
    let pg_addr = common::free_addr();
    let dir = std::env::temp_dir().join(format!("rdb-pg-deep-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let extra = format!("keyspace_layout: ordered_native\npg_bind: {pg_addr}\n");
    let mut node = common::spawn_node_yaml(&dir, 0, true, None, &extra);
    common::wait_resp_ready(&mut node, 25).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while TcpStream::connect(&pg_addr).await.is_err() {
        assert!(std::time::Instant::now() < deadline, "pg not ready on {pg_addr}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (node, pg_addr, common::TOKEN.to_string(), dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_wire_deep_oid0_infer_describe_and_strict_22p02_e2e() {
    let (mut node, addr, token, dir) = boot_pg_node("oid0").await;
    let mut c = pg_connect(&addr, "postgres", &token).await;
    assert_eq!(pg_simple(&mut c, "CREATE TABLE t_oid0 (id BIGINT PRIMARY KEY, i4 BIGINT, name TEXT, score DOUBLE, flag BOOLEAN, raw BLOB, price DECIMAL(10,2))").await.1, b'I');

    let p_oid0 = build_parse("ins_oid0", "INSERT INTO t_oid0 (id, i4, name, score, flag, raw, price) VALUES ($1, $2, $3, $4, $5, $6, $7)", &[]);
    pg_send(&mut c, b'P', &p_oid0).await;
    pg_send(&mut c, b'D', b"Sins_oid0\0").await;
    pg_send(&mut c, b'S', &[]).await;
    let (dm, dr) = pg_until_ready(&mut c).await;
    assert_eq!((dr, dm[0].0, dm[1].0), (b'I', b'1', b't'));
    assert_eq!(pg_param_desc_oids(&dm[1].1), vec![OID_INT8, OID_INT8, OID_TEXT, OID_FLOAT8, OID_BOOL, OID_BYTEA, OID_NUMERIC]);

    let b_ok = build_bind("p0", "ins_oid0", &[], &[Some(b"1"), Some(b"42"), Some(b"alice"), Some(b"9.25"), Some(b"t"), Some(b"\\xdeadbeef"), Some(b"123.45")], &[]);
    pg_send(&mut c, b'B', &b_ok).await;
    pg_send(&mut c, b'E', &build_exec("p0", 0)).await;
    pg_send(&mut c, b'C', b"Pp0\0").await;
    pg_send(&mut c, b'S', &[]).await;
    let (bm, br) = pg_until_ready(&mut c).await;
    assert_eq!((br, bm[0].0, bm[1].0, bm[2].0), (b'I', b'2', b'C', b'3'));

    // Invalid int literal under OID=0 must fail strictly with 22P02
    let b_bad = build_bind("pb", "ins_oid0", &[], &[Some(b"not_int"), Some(b"1"), Some(b"x"), Some(b"1.0"), Some(b"f"), Some(b"\\x00"), Some(b"1.00")], &[]);
    pg_send(&mut c, b'B', &b_bad).await;
    pg_send(&mut c, b'S', &[]).await;
    let (em, er) = pg_until_ready(&mut c).await;
    assert_eq!((er, pg_sqlstate(&em[0].1).as_str()), (b'I', "22P02"));

    // Explicit OID_TEXT into INT column must remain strictly rejected with 22P02
    pg_send(&mut c, b'P', &build_parse("strict_txt", "INSERT INTO t_oid0 (id, name) VALUES ($1, $2)", &[OID_TEXT, OID_TEXT])).await;
    pg_send(&mut c, b'B', &build_bind("ps", "strict_txt", &[], &[Some(b"99"), Some(b"bad")], &[])).await;
    pg_send(&mut c, b'E', &build_exec("ps", 0)).await;
    pg_send(&mut c, b'S', &[]).await;
    let (sm, _) = pg_until_ready(&mut c).await;
    assert_eq!(pg_sqlstate(&sm.iter().find(|(t, _)| *t == b'E').expect("22P02").1), "22P02");

    pg_send(&mut c, b'X', &[]).await;
    node.kill_now();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_wire_deep_binary_bind_result_and_upsert_returning_e2e() {
    let (mut node, addr, token, dir) = boot_pg_node("bin").await;
    let mut c = pg_connect(&addr, "postgres", &token).await;
    assert_eq!(pg_simple(&mut c, "CREATE TABLE t_bin (id BIGINT PRIMARY KEY, i4 BIGINT, name TEXT, score DOUBLE, flag BOOLEAN, raw BLOB, price DECIMAL(10,2))").await.1, b'I');

    let p_bin = build_parse(
        "upsert_bin",
        "INSERT INTO t_bin (id, i4, name, score, flag, raw, price) VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (id) DO UPDATE SET i4 = EXCLUDED.i4, name = EXCLUDED.name, score = EXCLUDED.score, flag = EXCLUDED.flag, raw = EXCLUDED.raw, price = EXCLUDED.price \
         RETURNING id, i4, name, score, flag, raw, price",
        &[OID_INT8, OID_INT4, OID_TEXT, OID_FLOAT8, OID_BOOL, OID_BYTEA, OID_NUMERIC],
    );
    pg_send(&mut c, b'P', &p_bin).await;
    pg_send(&mut c, b'S', &[]).await;
    assert_eq!(pg_until_ready(&mut c).await.1, b'I');

    let (id2, i4v, sc2, raw_b) = (2i64, -777i32, -3.625f64, &[0x00u8, 0xFF, 0xAB, 0xCD, 0x00][..]);
    let b1 = build_bind("p1", "upsert_bin", &[1, 1, 0, 1, 1, 1, 1], &[Some(&id2.to_be_bytes()), Some(&i4v.to_be_bytes()), None, Some(&sc2.to_be_bytes()), Some(&[1u8]), Some(raw_b), Some(b"9876.54")], &[1, 1, 0, 1, 1, 1, 1]);
    pg_send(&mut c, b'B', &b1).await; pg_send(&mut c, b'E', &build_exec("p1", 0)).await; pg_send(&mut c, b'C', b"Pp1\0").await; pg_send(&mut c, b'S', &[]).await;
    let (rm, rr) = pg_until_ready(&mut c).await;
    assert_eq!(rr, b'I');
    let row = pg_data_row(&rm.iter().find(|(t, _)| *t == b'D').expect("row").1);
    assert_eq!(row[0].as_deref(), Some(id2.to_be_bytes().as_slice()));
    assert_eq!(row[1].as_deref(), Some(i64::from(i4v).to_be_bytes().as_slice()));
    assert_eq!(row[2], None);
    assert_eq!(row[3].as_deref(), Some(sc2.to_be_bytes().as_slice()));
    assert_eq!(row[4].as_deref(), Some([1u8].as_slice()));
    assert_eq!(row[5].as_deref(), Some(raw_b));
    assert_eq!(row[6].as_deref(), Some(b"9876.54".as_slice()));

    let (i4u, scu) = (888i32, 42.5f64);
    let b2 = build_bind("p2", "upsert_bin", &[1, 1, 0, 1, 1, 1, 1], &[Some(&id2.to_be_bytes()), Some(&i4u.to_be_bytes()), Some(b"bob-v2"), Some(&scu.to_be_bytes()), Some(&[0u8]), Some(&[0x11, 0x22]), Some(b"10.00")], &[1, 1, 0, 1, 1, 1, 1]);
    pg_send(&mut c, b'B', &b2).await; pg_send(&mut c, b'E', &build_exec("p2", 0)).await; pg_send(&mut c, b'C', b"Pp2\0").await; pg_send(&mut c, b'S', &[]).await;
    let (um, _) = pg_until_ready(&mut c).await;
    let urow = pg_data_row(&um.iter().find(|(t, _)| *t == b'D').expect("upd").1);
    assert_eq!(urow[1].as_deref(), Some(i64::from(i4u).to_be_bytes().as_slice()));
    assert_eq!(urow[2].as_deref(), Some(b"bob-v2".as_slice()));
    assert_eq!(urow[4].as_deref(), Some([0u8].as_slice()));

    pg_send(&mut c, b'X', &[]).await;
    node.kill_now();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_wire_deep_portal_suspended_cursor_and_close_lifecycle_e2e() {
    let (mut node, addr, token, dir) = boot_pg_node("cur").await;
    let mut c = pg_connect(&addr, "postgres", &token).await;
    assert_eq!(pg_simple(&mut c, "CREATE TABLE t_cur (id BIGINT PRIMARY KEY, name TEXT)").await.1, b'I');
    for k in 1..=7 { assert_eq!(pg_simple(&mut c, &format!("INSERT INTO t_cur (id, name) VALUES ({k}, 'r{k}')")).await.1, b'I'); }

    pg_send(&mut c, b'P', &build_parse("sel_cur", "SELECT id FROM t_cur ORDER BY id", &[])).await;
    pg_send(&mut c, b'B', &build_bind("p_cur", "sel_cur", &[], &[], &[1])).await;
    pg_send(&mut c, b'D', b"Pp_cur\0").await;
    for _ in 0..3 { pg_send(&mut c, b'E', &build_exec("p_cur", 2)).await; }
    pg_send(&mut c, b'E', &build_exec("p_cur", 5)).await;
    pg_send(&mut c, b'C', b"Pp_cur\0").await;
    pg_send(&mut c, b'C', b"Ssel_cur\0").await;
    pg_send(&mut c, b'S', &[]).await;
    let (cm, cr) = pg_until_ready(&mut c).await;
    assert_eq!(cr, b'I');
    assert_eq!(cm.iter().filter(|(t, _)| *t == b's').count(), 3, "expected 3 PortalSuspended frames");
    assert_eq!(cm.iter().filter(|(t, _)| *t == b'C').count(), 1, "final page must emit CommandComplete");
    let ids: Vec<i64> = cm.iter().filter(|(t, _)| *t == b'D')
        .map(|(_, b)| i64::from_be_bytes(pg_data_row(b)[0].as_deref().unwrap().try_into().unwrap())).collect();
    assert_eq!(ids, vec![1, 2, 3, 4, 5, 6, 7]);

    pg_send(&mut c, b'B', &build_bind("p_dead", "sel_cur", &[], &[], &[])).await;
    pg_send(&mut c, b'S', &[]).await;
    let (clm, clr) = pg_until_ready(&mut c).await;
    assert!(clr == b'I' && clm.iter().any(|(t, _)| *t == b'E'), "closed statement must reject Bind");

    pg_send(&mut c, b'X', &[]).await;
    node.kill_now();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn pg_wire_deep_txn_savepoint_25p02_and_16way_concurrency_e2e() {
    let (mut node, addr, token, dir) = boot_pg_node("txn16").await;
    let mut c = pg_connect(&addr, "postgres", &token).await;
    assert_eq!(pg_simple(&mut c, "CREATE TABLE accts (id BIGINT PRIMARY KEY, bal BIGINT)").await.1, b'I');
    assert_eq!(pg_simple(&mut c, "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amt BIGINT CHECK (amt > 0))").await.1, b'I');
    assert_eq!(pg_simple(&mut c, "INSERT INTO accts (id, bal) VALUES (1, 1000)").await.1, b'I');

    assert_eq!(pg_simple(&mut c, "BEGIN").await.1, b'T');
    assert_eq!(pg_simple(&mut c, "INSERT INTO ledger (id, amt) VALUES (900, 99)").await.1, b'T');
    let (e1, r1) = pg_simple(&mut c, "SELECT * FROM missing_tbl_pg").await;
    assert_eq!((r1, pg_sqlstate(&e1[0].1).as_str()), (b'E', "42P01"));
    let (e2, r2) = pg_simple(&mut c, "SELECT 1").await;
    assert_eq!((r2, pg_sqlstate(&e2[0].1).as_str()), (b'E', "25P02"));
    assert_eq!(pg_simple(&mut c, "ROLLBACK").await.1, b'I');

    assert_eq!(pg_simple(&mut c, "BEGIN").await.1, b'T');
    assert_eq!(pg_simple(&mut c, "INSERT INTO ledger (id, amt) VALUES (1, 10)").await.1, b'T');
    assert_eq!(pg_simple(&mut c, "SAVEPOINT sp1").await.1, b'T');
    assert_eq!(pg_simple(&mut c, "INSERT INTO ledger (id, amt) VALUES (2, 20)").await.1, b'T');
    let (es, rs) = pg_simple(&mut c, "INSERT INTO ledger (id, amt) VALUES (2, -5)").await;
    assert!(rs == b'E' && !pg_sqlstate(&es[0].1).is_empty());
    let (eb, rb) = pg_simple(&mut c, "SELECT 1").await;
    assert_eq!((rb, pg_sqlstate(&eb[0].1).as_str()), (b'E', "25P02"));
    assert_eq!(pg_simple(&mut c, "ROLLBACK TO SAVEPOINT sp1").await.1, b'T');
    assert_eq!(pg_simple(&mut c, "INSERT INTO ledger (id, amt) VALUES (3, 30)").await.1, b'T');
    assert_eq!(pg_simple(&mut c, "RELEASE SAVEPOINT sp1").await.1, b'T');
    assert_eq!(pg_simple(&mut c, "COMMIT").await.1, b'I');
    let (msp, _) = pg_simple(&mut c, "SELECT id FROM ledger ORDER BY id").await;
    let sp_ids: Vec<String> = msp.iter().filter(|(t, _)| *t == b'D').map(|(_, b)| String::from_utf8(pg_data_row(b)[0].clone().unwrap()).unwrap()).collect();
    assert_eq!(sp_ids, vec!["1", "3"]);

    let (addr_arc, tok_arc) = (Arc::new(addr.clone()), Arc::new(token.clone()));
    let mut handles = Vec::with_capacity(16);
    for wid in 0..16i64 {
        let (a, tk) = (Arc::clone(&addr_arc), Arc::clone(&tok_arc));
        handles.push(tokio::spawn(async move {
            if wid < 12 {
                let mut cli = pg_connect(&a, "postgres", &tk).await;
                let mut ok = false;
                for _ in 0..64 {
                    assert_eq!(pg_simple(&mut cli, "BEGIN").await.1, b'T');
                    let (m1, r1) = pg_simple(&mut cli, "UPDATE accts SET bal = bal + 10 WHERE id = 1").await;
                    if r1 == b'E' || m1.iter().any(|(t, _)| *t == b'E') {
                        assert_eq!(pg_simple(&mut cli, "ROLLBACK").await.1, b'I');
                        tokio::time::sleep(Duration::from_millis(5)).await; continue;
                    }
                    let (m2, r2) = pg_simple(&mut cli, &format!("INSERT INTO ledger (id, amt) VALUES ({}, 10)", 100 + wid)).await;
                    if r2 == b'E' || m2.iter().any(|(t, _)| *t == b'E') {
                        assert_eq!(pg_simple(&mut cli, "ROLLBACK").await.1, b'I');
                        tokio::time::sleep(Duration::from_millis(5)).await; continue;
                    }
                    let (mc, rc) = pg_simple(&mut cli, "COMMIT").await;
                    if rc == b'I' && !mc.iter().any(|(t, _)| *t == b'E') { ok = true; break; }
                    let _ = pg_simple(&mut cli, "ROLLBACK").await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(ok, "worker {wid} failed to commit");
                pg_send(&mut cli, b'X', &[]).await;
            } else {
                let mut chaos = pg_connect(&a, "postgres", &tk).await;
                assert_eq!(pg_simple(&mut chaos, "BEGIN").await.1, b'T');
                let _ = pg_simple(&mut chaos, &format!("INSERT INTO ledger (id, amt) VALUES ({}, 9999)", 500 + wid)).await;
                let _ = pg_simple(&mut chaos, "UPDATE accts SET bal = bal + 9999 WHERE id = 1").await;
                drop(chaos);
            }
        }));
    }
    for h in handles { h.await.expect("join"); }
    tokio::time::sleep(Duration::from_millis(120)).await;

    let (mb, _) = pg_simple(&mut c, "SELECT bal FROM accts WHERE id = 1").await;
    assert_eq!(String::from_utf8(pg_data_row(&mb[1].1)[0].clone().unwrap()).unwrap(), "1120");
    let (ml, _) = pg_simple(&mut c, "SELECT count(*) FROM ledger WHERE id >= 500").await;
    assert_eq!(pg_data_row(&ml[1].1)[0].as_deref(), Some(b"0".as_slice()));
    let (mt, _) = pg_simple(&mut c, "SELECT count(*) FROM ledger").await;
    assert_eq!(pg_data_row(&mt[1].1)[0].as_deref(), Some(b"14".as_slice()));

    pg_send(&mut c, b'X', &[]).await;
    node.kill_now();
    let _ = std::fs::remove_dir_all(&dir);
}
