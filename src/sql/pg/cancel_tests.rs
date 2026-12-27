//! Live TCP PGWire v3 `BackendKeyData` & `CancelRequest` (SQLSTATE `57014`) regression tests (`29-1`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::cancel::{new_cancel_registry, register_cancel, trigger_cancel, try_parse_pg_sleep};
use super::serve::{bind, serve};
use super::wire::md5_password_hash;

async fn read_frame(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    s.read_exact(&mut hdr).await.unwrap();
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    s.read_exact(&mut body).await.unwrap();
    (hdr[0], body)
}

async fn startup_and_get_backend_key(
    addr: std::net::SocketAddr,
    pw: &str,
) -> (TcpStream, i32, i32) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut payload = Vec::new();
    payload.extend_from_slice(&196_608u32.to_be_bytes());
    payload.extend_from_slice(b"user\0postgres\0database\0rdb\0\0");
    let mut frame = ((payload.len() + 4) as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&payload);
    s.write_all(&frame).await.unwrap();
    let mut key = None;
    loop {
        let (tag, body) = read_frame(&mut s).await;
        if tag == b'R' && body.len() == 8 && u32::from_be_bytes([body[0], body[1], body[2], body[3]]) == 5 {
            let salt = [body[4], body[5], body[6], body[7]];
            let hash = md5_password_hash("postgres", pw, salt);
            let mut pw_body = hash.into_bytes();
            pw_body.push(0);
            let mut pf = vec![b'p'];
            pf.extend_from_slice(&((pw_body.len() + 4) as u32).to_be_bytes());
            pf.extend_from_slice(&pw_body);
            s.write_all(&pf).await.unwrap();
        } else if tag == b'K' && body.len() == 8 {
            let pid = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            let secret = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
            key = Some((pid, secret));
        } else if tag == b'Z' {
            break;
        } else if tag == b'E' {
            panic!("unexpected startup error: {}", String::from_utf8_lossy(&body));
        }
    }
    let (pid, secret) = key.expect("BackendKeyData ('K') must be sent during startup");
    (s, pid, secret)
}

async fn send_cancel_request(addr: std::net::SocketAddr, pid: i32, secret: i32) {
    let mut c = TcpStream::connect(addr).await.unwrap();
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(&16u32.to_be_bytes());
    buf.extend_from_slice(&80_877_102u32.to_be_bytes());
    buf.extend_from_slice(&pid.to_be_bytes());
    buf.extend_from_slice(&secret.to_be_bytes());
    c.write_all(&buf).await.unwrap();
    let _ = c.flush().await;
}

async fn send_simple_query(s: &mut TcpStream, sql: &str) {
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    let mut frame = vec![b'Q'];
    frame.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    s.write_all(&frame).await.unwrap();
}

#[test]
fn cancel_registry_guard_and_pg_sleep_parser_boundaries() {
    let reg = new_cancel_registry();
    {
        let (h, _guard) = register_cancel(&reg, 7, 999);
        assert!(!trigger_cancel(&reg, 7, 998), "wrong secret must not trigger");
        assert!(!h.is_cancelled());
        assert!(trigger_cancel(&reg, 7, 999));
        assert!(h.take_cancelled());
        assert!(!h.take_cancelled());
    }
    assert!(!trigger_cancel(&reg, 7, 999), "guard drop must remove entry");
    assert_eq!(try_parse_pg_sleep("SELECT pg_sleep(0.25);").unwrap(), Some(Duration::from_millis(250)));
    assert_eq!(try_parse_pg_sleep("SELECT 1").unwrap(), None);
    assert_eq!(try_parse_pg_sleep("SELECT pg_sleep(-1)").unwrap_err().0, "22023");
    assert_eq!(try_parse_pg_sleep("SELECT pg_sleep(999)").unwrap_err().0, "22023");
}

#[tokio::test]
async fn pgwire_cancel_request_cancels_inflight_query_57014_and_recovers() {
    let (mut shared_arc, _dir) = super::fast_wire_tests::open_test_shared("pg_cancel").await;
    let pw = "pg_test_pass_29_1";
    Arc::get_mut(&mut shared_arc).unwrap().conf.pg_password = pw.to_string();
    let listener = bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(serve(listener, Arc::clone(&shared_arc)));

    let (mut client, pid, secret) = startup_and_get_backend_key(addr, pw).await;
    assert_ne!(secret, 0);

    // 1. Start a 5-second sleep query on Client A.
    let t0 = Instant::now();
    send_simple_query(&mut client, "SELECT pg_sleep(5)").await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 2. Wrong secret CancelRequest must NOT cancel Client A.
    send_cancel_request(addr, pid, secret ^ 0x5555).await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 3. Authentic CancelRequest must abort immediately with SQLSTATE 57014!
    send_cancel_request(addr, pid, secret).await;
    let mut got_57014 = false;
    loop {
        let (tag, body) = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client))
            .await
            .expect("canceled query must reply well before 5s sleep");
        if tag == b'E' {
            let txt = String::from_utf8_lossy(&body);
            if txt.contains("57014") && txt.contains("canceling statement due to user request") {
                got_57014 = true;
            }
        } else if tag == b'Z' {
            assert_eq!(body, vec![b'I']);
            break;
        }
    }
    assert!(got_57014, "expected PG ErrorResponse with SQLSTATE 57014");
    assert!(t0.elapsed() < Duration::from_secs(2), "cancel took too long: {:?}", t0.elapsed());

    // 4. Connection stays healthy and executes subsequent queries cleanly.
    send_simple_query(&mut client, "SELECT 42").await;
    let mut saw_42 = false;
    loop {
        let (tag, body) = read_frame(&mut client).await;
        if tag == b'D' && body.windows(2).any(|w| w == b"42") {
            saw_42 = true;
        } else if tag == b'Z' {
            break;
        }
    }
    assert!(saw_42, "subsequent SELECT 42 after cancel must succeed");
    drop(client);
    srv.abort();
}
