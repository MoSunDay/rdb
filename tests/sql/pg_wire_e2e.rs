//! End-to-end conformance tests for the PostgreSQL v3 Wire (`PGWire`) frontend:
//! SSLRequest and Startup v3.0, MD5 & Cleartext auth (28P01 rejection), 16 MiB
//! frame cap, Simple Query + PG OIDs, Extended Query (Parse/Bind/Describe/
//! Execute/PortalSuspended/Close/Sync) with text & binary formats, ON CONFLICT
//! with RETURNING, `I`/`T`/`E` txn states (`25P02`), and concurrent disconnect cleanup.

use std::time::{Duration, Instant};

use rdb::sql::pg::types::{OID_BOOL, OID_BYTEA, OID_FLOAT8, OID_INT8, OID_NUMERIC, OID_TEXT};
use rdb::sql::pg::wire::{md5_password_hash, read_cstr, MAX_FRAME_BYTES};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;

async fn send_frame(s: &mut TcpStream, tag: u8, payload: &[u8]) {
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(tag);
    buf.extend_from_slice(&((4 + payload.len()) as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    s.write_all(&buf).await.expect("write pg frame");
}

async fn recv_frame(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut head))
        .await
        .expect("pg recv head timeout")
        .expect("pg recv head");
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    if !body.is_empty() {
        tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut body))
            .await
            .expect("pg recv body timeout")
            .expect("pg recv body");
    }
    (head[0], body)
}

async fn recv_until_ready(s: &mut TcpStream) -> (Vec<(u8, Vec<u8>)>, u8) {
    let mut msgs = Vec::new();
    loop {
        let (tag, body) = recv_frame(s).await;
        if tag == b'Z' {
            return (msgs, body[0]);
        }
        msgs.push((tag, body));
    }
}

fn error_sqlstate(body: &[u8]) -> String {
    let mut pos = 0;
    while pos < body.len() && body[pos] != 0 {
        let code = body[pos];
        let (val, next) = read_cstr(body, pos + 1).expect("error cstr");
        if code == b'C' {
            return val.to_string();
        }
        pos = next;
    }
    String::new()
}

fn parse_row_desc_oids(body: &[u8]) -> Vec<(String, i32)> {
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let (mut out, mut pos) = (Vec::with_capacity(count), 2);
    for _ in 0..count {
        let (name, next) = read_cstr(body, pos).unwrap();
        let oid = i32::from_be_bytes(body[next + 6..next + 10].try_into().unwrap());
        out.push((name.to_string(), oid));
        pos = next + 18;
    }
    out
}

fn parse_data_row(body: &[u8]) -> Vec<Option<Vec<u8>>> {
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let (mut out, mut pos) = (Vec::with_capacity(count), 2);
    for _ in 0..count {
        let len = i32::from_be_bytes(body[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if len < 0 {
            out.push(None);
        } else {
            let end = pos + len as usize;
            out.push(Some(body[pos..end].to_vec()));
            pos = end;
        }
    }
    out
}

async fn pg_connect(addr: &str, user: &str, pw: &str, use_md5: bool) -> Result<TcpStream, String> {
    let mut s = TcpStream::connect(addr).await.expect("connect pg");
    // SSLRequest -> 'N'
    s.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
        .await
        .unwrap();
    let mut ssl_rep = [0u8; 1];
    s.read_exact(&mut ssl_rep).await.unwrap();
    assert_eq!(ssl_rep[0], b'N');

    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend_from_slice(format!("user\0{user}\0database\0rdb\0\0").as_bytes());
    s.write_all(&((4 + body.len()) as u32).to_be_bytes())
        .await
        .unwrap();
    s.write_all(&body).await.unwrap();

    let (tag, auth) = recv_frame(&mut s).await;
    assert_eq!(tag, b'R');
    assert_eq!(i32::from_be_bytes(auth[0..4].try_into().unwrap()), 5);
    let salt: [u8; 4] = auth[4..8].try_into().unwrap();
    let secret = if use_md5 {
        md5_password_hash(user, pw, salt)
    } else {
        pw.to_string()
    };
    let mut pw_buf = secret.into_bytes();
    pw_buf.push(0);
    send_frame(&mut s, b'p', &pw_buf).await;

    let (tag2, body2) = recv_frame(&mut s).await;
    if tag2 == b'E' {
        return Err(error_sqlstate(&body2));
    }
    assert_eq!((tag2, &body2[..]), (b'R', &0i32.to_be_bytes()[..]));
    let (startup_msgs, ready) = recv_until_ready(&mut s).await;
    assert_eq!(ready, b'I');
    assert!(startup_msgs.iter().any(|(t, _)| *t == b'S'));
    assert!(startup_msgs.iter().any(|(t, _)| *t == b'K'));
    Ok(s)
}

async fn simple_query(s: &mut TcpStream, sql: &str) -> (Vec<(u8, Vec<u8>)>, u8) {
    let mut p = sql.as_bytes().to_vec();
    p.push(0);
    send_frame(s, b'Q', &p).await;
    recv_until_ready(s).await
}

async fn wait_pg_ready(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    panic!("pg endpoint {addr} did not become ready within 25s");
}

async fn wait_leader_ddl(s: &mut TcpStream, sql: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (msgs, ready) = simple_query(s, sql).await;
        assert_eq!(ready, b'I');
        if msgs.iter().all(|(t, _)| *t != b'E') {
            return;
        }
        let err = String::from_utf8_lossy(&msgs[0].1);
        assert!(
            Instant::now() < deadline && err.contains("leader"),
            "ddl failed: {err}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn pgwire_v3_full_conformance_end_to_end() {
    let dir = std::env::temp_dir().join(format!("rdb-pgwire-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pg_addr = common::free_addr();
    let extra = format!("keyspace_layout: ordered_native\npg_bind: {pg_addr}\n");
    let mut node = common::spawn_node_yaml(&dir, 0, true, None, &extra);
    common::wait_resp_ready(&mut node, 25).await;
    wait_pg_ready(&pg_addr).await;

    // 1. Startup log, auth rejection (28P01), MD5 + Cleartext auth, and 16 MiB frame cap.
    let stderr_log = std::fs::read_to_string(&node.stderr_path).unwrap_or_default();
    assert!(stderr_log.contains(&format!("[pg] listening on {pg_addr}")));
    assert_eq!(
        pg_connect(&pg_addr, "postgres", "wrong-pw", true)
            .await
            .unwrap_err(),
        "28P01"
    );
    let mut c1 = pg_connect(&pg_addr, "postgres", common::TOKEN, true)
        .await
        .expect("md5 auth");
    let mut c2 = pg_connect(&pg_addr, "reader", common::TOKEN, false)
        .await
        .expect("cleartext auth");

    let mut bad_sock = pg_connect(&pg_addr, "postgres", common::TOKEN, true)
        .await
        .unwrap();
    let mut oversized = vec![b'Q'];
    oversized.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes());
    bad_sock.write_all(&oversized).await.unwrap();
    let (err_tag, err_body) = recv_frame(&mut bad_sock).await;
    assert_eq!(
        (err_tag, error_sqlstate(&err_body).as_str()),
        (b'E', "08P01")
    );
    drop(bad_sock);

    // 2. Simple Query: EmptyQuery, multi-stmt DDL + DML + OID check + error SQLSTATEs.
    let (empty_msgs, ready) = simple_query(&mut c1, "  ; -- comment").await;
    assert_eq!((ready, empty_msgs[0].0), (b'I', b'I'));
    wait_leader_ddl(
        &mut c1,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL, score DOUBLE, price DECIMAL(10,2), raw BLOB, active BOOLEAN, UNIQUE KEY uq_name (name))",
    )
    .await;
    let (m, ready) = simple_query(
        &mut c1,
        "INSERT INTO items VALUES (1, 'alpha', 9.25, 12.34, 'ab', true);
         SELECT id, name, score, price, raw, active FROM items WHERE id = 1",
    )
    .await;
    assert_eq!(ready, b'I');
    assert_eq!(m[0].0, b'C');
    let cols = parse_row_desc_oids(&m[1].1);
    assert_eq!(
        cols,
        vec![
            ("id".into(), OID_INT8),
            ("name".into(), OID_TEXT),
            ("score".into(), OID_FLOAT8),
            ("price".into(), OID_NUMERIC),
            ("raw".into(), OID_BYTEA),
            ("active".into(), OID_BOOL),
        ]
    );
    let row = parse_data_row(&m[2].1);
    assert_eq!(row[0].as_deref(), Some(b"1".as_slice()));
    assert_eq!(row[1].as_deref(), Some(b"alpha".as_slice()));
    assert_eq!(row[3].as_deref(), Some(b"12.34".as_slice()));
    assert_eq!(row[4].as_deref(), Some(b"\\x6162".as_slice()));
    assert_eq!(row[5].as_deref(), Some(b"t".as_slice()));

    assert_eq!(
        error_sqlstate(&simple_query(&mut c1, "SELEC BAD").await.0[0].1),
        "42601"
    );
    assert_eq!(
        error_sqlstate(&simple_query(&mut c1, "SELECT * FROM no_such_tbl").await.0[0].1),
        "42P01"
    );
    assert_eq!(
        error_sqlstate(
            &simple_query(&mut c1, "INSERT INTO items (id, name) VALUES (2, 'alpha')")
                .await
                .0[0]
                .1
        ),
        "23505"
    );
    assert_eq!(
        error_sqlstate(
            &simple_query(&mut c1, "INSERT INTO items (id, name) VALUES (2, NULL)")
                .await
                .0[0]
                .1
        ),
        "23502"
    );

    // 3. Extended Query: Parse + Bind (binary params & binary results) + Describe + Execute + ON CONFLICT RETURNING.
    let mut parse_p = b"upsert_item\0INSERT INTO items (id, name, score, raw, active) VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, score = EXCLUDED.score RETURNING id, name, score\0".to_vec();
    parse_p.extend_from_slice(&5i16.to_be_bytes());
    for oid in [OID_INT8, OID_TEXT, OID_FLOAT8, OID_BYTEA, OID_BOOL] {
        parse_p.extend_from_slice(&oid.to_be_bytes());
    }
    send_frame(&mut c1, b'P', &parse_p).await;
    send_frame(&mut c1, b'D', b"Supsert_item\0").await;
    send_frame(&mut c1, b'S', &[]).await;
    let (pmsgs, ready) = recv_until_ready(&mut c1).await;
    assert_eq!(
        (ready, pmsgs[0].0, pmsgs[1].0, pmsgs[2].0),
        (b'I', b'1', b't', b'T')
    );

    for (id, name, score) in [(1i64, "alpha-v2", 19.5f64), (2i64, "beta", 2.25f64)] {
        let mut bind = b"p1\0upsert_item\0".to_vec();
        bind.extend_from_slice(&5i16.to_be_bytes());
        for f in [1i16, 0, 1, 1, 1] {
            bind.extend_from_slice(&f.to_be_bytes());
        }
        bind.extend_from_slice(&5i16.to_be_bytes());
        let p_vals: [&[u8]; 5] = [
            &id.to_be_bytes(),
            name.as_bytes(),
            &score.to_be_bytes(),
            &[0xde, 0xad],
            &[1u8],
        ];
        for v in p_vals {
            bind.extend_from_slice(&(v.len() as i32).to_be_bytes());
            bind.extend_from_slice(v);
        }
        // Result formats: binary INT8, text TEXT, binary FLOAT8.
        bind.extend_from_slice(&3i16.to_be_bytes());
        for f in [1i16, 0, 1] {
            bind.extend_from_slice(&f.to_be_bytes());
        }
        send_frame(&mut c1, b'B', &bind).await;
        send_frame(&mut c1, b'E', b"p1\0\0\0\0\0").await;
        send_frame(&mut c1, b'C', b"Pp1\0").await;
        send_frame(&mut c1, b'S', &[]).await;
        let (bmsgs, ready) = recv_until_ready(&mut c1).await;
        assert_eq!(
            (ready, bmsgs[0].0, bmsgs[1].0, bmsgs[2].0, bmsgs[3].0),
            (b'I', b'2', b'D', b'C', b'3')
        );
        let r = parse_data_row(&bmsgs[1].1);
        assert_eq!(r[0].as_deref(), Some(id.to_be_bytes().as_slice()));
        assert_eq!(r[1].as_deref(), Some(name.as_bytes()));
        assert_eq!(r[2].as_deref(), Some(score.to_be_bytes().as_slice()));
    }

    // Cursor pagination (`max_rows = 1` -> PortalSuspended 's', then remainder -> CommandComplete 'C').
    send_frame(&mut c1, b'P', b"\0SELECT id FROM items ORDER BY id\0\0\0").await;
    send_frame(&mut c1, b'B', b"\0\0\0\0\0\0\0\0").await;
    send_frame(&mut c1, b'D', b"P\0").await;
    send_frame(&mut c1, b'E', b"\0\0\0\0\x01").await;
    send_frame(&mut c1, b'E', b"\0\0\0\0\x05").await;
    send_frame(&mut c1, b'C', b"Supsert_item\0").await;
    send_frame(&mut c1, b'S', &[]).await;
    let (cmsgs, ready) = recv_until_ready(&mut c1).await;
    assert_eq!(ready, b'I');
    assert!(
        cmsgs.iter().any(|(t, _)| *t == b's'),
        "expected PortalSuspended"
    );
    assert_eq!(cmsgs.iter().filter(|(t, _)| *t == b'D').count(), 2);

    // 4. Txn state machine (`I` -> `T` -> `E` -> `25P02` -> ROLLBACK -> `I`) + disconnect MVCC cleanup.
    assert_eq!(simple_query(&mut c1, "BEGIN").await.1, b'T');
    assert_eq!(
        simple_query(
            &mut c1,
            "INSERT INTO items (id, name) VALUES (100, 'rolled-back')"
        )
        .await
        .1,
        b'T'
    );
    let (err_m, ready_e) = simple_query(&mut c1, "SELECT * FROM no_such_tbl").await;
    assert_eq!(
        (ready_e, error_sqlstate(&err_m[0].1).as_str()),
        (b'E', "42P01")
    );
    let (ign_m, ready_e2) = simple_query(&mut c1, "SELECT 1").await;
    assert_eq!(
        (ready_e2, error_sqlstate(&ign_m[0].1).as_str()),
        (b'E', "25P02")
    );
    assert_eq!(simple_query(&mut c1, "ROLLBACK").await.1, b'I');

    // Concurrent c2 starts txn + inserts 200, c1 cannot see it, c2 drops TCP -> rolled back.
    assert_eq!(simple_query(&mut c2, "BEGIN").await.1, b'T');
    assert_eq!(
        simple_query(
            &mut c2,
            "INSERT INTO items (id, name) VALUES (200, 'dropped')"
        )
        .await
        .1,
        b'T'
    );
    let (cnt_before, _) =
        simple_query(&mut c1, "SELECT count(*) FROM items WHERE id IN (100, 200)").await;
    assert_eq!(
        parse_data_row(&cnt_before[1].1)[0].as_deref(),
        Some(b"0".as_slice())
    );
    drop(c2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (cnt_after, _) =
        simple_query(&mut c1, "SELECT count(*) FROM items WHERE id IN (100, 200)").await;
    assert_eq!(
        parse_data_row(&cnt_after[1].1)[0].as_deref(),
        Some(b"0".as_slice())
    );

    send_frame(&mut c1, b'X', &[]).await;
    node.kill_now();
    let _ = std::fs::remove_dir_all(&dir);
}
