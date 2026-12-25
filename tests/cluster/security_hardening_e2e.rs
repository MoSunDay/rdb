//! WP1 production-readiness E2E: real-process wire tests for
//! `allow_ip_list` across RESP/HTTP/MySQL, Raft TCP malformed/underflow
//! frame defense, SQL 2PC RPC & Raft HTTP token auth, and RESP pre-auth
//! oversized frame rejection.

use std::time::Duration;

use mysql_async::prelude::Queryable;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;
use common::mysql::{spawn_node_mysql_yaml, PASS};
use common::{
    cmd_one_shot, wait_mysql_ready, wait_resp_ready,
    TOKEN,
};

async fn http_get_raw(addr: &str, path: &str) -> String {
    let mut s = TcpStream::connect(addr).await.expect("connect http");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.expect("write http");
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// Read until EOF or timeout: an IP-rejected connection closes without
/// emitting a valid RESP/HTTP/MySQL greeting or reply.
async fn read_rejected(addr: &str, payload: &[u8]) -> Vec<u8> {
    let Ok(Ok(mut s)) =
        tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr)).await
    else {
        return Vec::new();
    };
    if !payload.is_empty() {
        let _ = s.write_all(payload).await;
    }
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut buf)).await;
    buf
}

#[tokio::test]
async fn allow_ip_list_enforces_across_resp_http_and_mysql() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Node 0 denies 127.0.0.1 (only TEST-NET-1 192.0.2.1 allowed).
    let deny_dir = dir.path().join("deny");
    std::fs::create_dir_all(&deny_dir).unwrap();
    let deny_node =
        spawn_node_mysql_yaml(&deny_dir, 0, true, None, "allow_ip_list:\n  - 192.0.2.1\n");
    // Give listeners time to bind (cannot use wait_resp_ready because 127.0.0.1 is denied!).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if TcpStream::connect(&deny_node.resp).await.is_ok()
            && TcpStream::connect(&deny_node.http).await.is_ok()
            && TcpStream::connect(&deny_node.mysql).await.is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let resp_out = read_rejected(&deny_node.resp, b"*1\r\n$4\r\nPING\r\n").await;
    assert!(
        resp_out.is_empty(),
        "RESP must close denied IP without reply, got: {:?}",
        String::from_utf8_lossy(&resp_out)
    );
    let http_out = read_rejected(
        &deny_node.http,
        format!("GET /get?key=k&raft-token={TOKEN} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes(),
    )
    .await;
    assert!(
        http_out.is_empty(),
        "Raft HTTP must close denied IP without reply, got: {:?}",
        String::from_utf8_lossy(&http_out)
    );
    let mysql_out = read_rejected(&deny_node.mysql, &[]).await;
    assert!(
        mysql_out.is_empty(),
        "MySQL must close denied IP without sending handshake greeting, got {} bytes",
        mysql_out.len()
    );

    // Node 1 explicitly allows 127.0.0.1: all three protocols succeed.
    let allow_dir = dir.path().join("allow");
    std::fs::create_dir_all(&allow_dir).unwrap();
    let mut allow_node =
        spawn_node_mysql_yaml(&allow_dir, 1, true, None, "allow_ip_list:\n  - 127.0.0.1\n");
    wait_resp_ready(&mut allow_node, 15).await;
    wait_mysql_ready(&allow_node, 15).await;
    let ping = cmd_one_shot(&allow_node.resp, TOKEN, &[b"PING"]).await;
    assert_eq!(ping, b"+PONG", "{}", allow_node.ctx());
    let http_path = if cfg!(feature = "legacy-raft") {
        format!("/get?key=x&raft-token={TOKEN}")
    } else {
        "/healthz".to_string()
    };
    let http_ok = http_get_raw(&allow_node.http, &http_path).await;
    assert!(http_ok.starts_with("HTTP/1.1 200"), "{http_ok}");
    let mut mc = common::mysql_root_conn(&allow_node, PASS).await;
    let val: Option<i64> = mc.query_first("SELECT 1").await.expect("SELECT 1");
    assert_eq!(val, Some(1));
}

#[cfg(feature = "legacy-raft")]
use common::{raw_exchange, spawn_node_sql, wait_leader};

#[cfg(feature = "legacy-raft")]
#[tokio::test]
async fn raft_tcp_sql_rpc_http_and_resp_reject_unauth_and_malformed_frames() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut node = spawn_node_sql(dir.path(), 0, true, None);
    wait_resp_ready(&mut node, 15).await;
    wait_mysql_ready(&node, 15).await;
    let nodes = [node];
    wait_leader(&nodes, 15).await;
    let node = &nodes[0];

    // 1. Raft TCP framing hardening: zero-length frame (formerly len-1
    //    underflow!) and oversized length prefix must close cleanly without
    //    crashing the Raft server.
    for payload in [
        &[0u8, 0, 0, 0][..],
        &[0xffu8, 0xff, 0xff, 0xff][..],
        &[0u8, 0, 0, 4, 0x01, 0xde, 0xad, 0xbe][..],
    ] {
        let mut s = TcpStream::connect(&node.raft).await.expect("connect raft");
        let _ = s.write_all(payload).await;
        let _ = s.shutdown().await;
        let mut reply = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut reply)).await;
    }

    // 2. SQL 2PC RPC authentication: unauthenticated non-Auth request and
    //    wrong-token Auth must both be closed without Ack.
    for bad_req in [
        rdb::sql::dist::proto::Req::Auth {
            token: "wrong-token".to_string(),
        },
        rdb::sql::dist::proto::Req::Auth {
            token: format!("{TOKEN}-extra"),
        },
        rdb::sql::dist::proto::Req::Ping,
    ] {
        let mut s = TcpStream::connect(&node.sql_rpc)
            .await
            .expect("connect sql_rpc");
        let _ = rdb::sql::dist::proto::send(&mut s, &bad_req).await;
        let resp = tokio::time::timeout(
            Duration::from_secs(2),
            rdb::sql::dist::proto::recv::<_, rdb::sql::dist::proto::Resp>(&mut s),
        )
        .await;
        assert!(
            !matches!(resp, Ok(Ok(rdb::sql::dist::proto::Resp::Ack))),
            "unauth/bad-token sql_rpc request must never receive Ack: {resp:?}"
        );
    }

    // 3. Raft HTTP token auth: `/get` hides values on missing/prefix token
    //    (Go-compatible empty body); `/join`, `/depart`, `/sql/ts`,
    //    `/sql/nodes`, `/sql2pc/status` all return 401.
    assert_eq!(
        cmd_one_shot(
            &node.resp,
            TOKEN,
            &[b"RAFT", b"SET", b"sec_k", b"topsecret"]
        )
        .await,
        b"+OK"
    );
    let prefix_tok = &TOKEN[..TOKEN.len() - 1];
    for path in [
        "/get?key=sec_k".to_string(),
        format!("/get?key=sec_k&raft-token={prefix_tok}"),
    ] {
        let resp = http_get_raw(&node.http, &path).await;
        assert!(
            !resp.contains("topsecret"),
            "unauth /get leaked secret for {path}: {resp}"
        );
    }
    let authed_get = http_get_raw(&node.http, &format!("/get?key=sec_k&raft-token={TOKEN}")).await;
    assert!(authed_get.contains("topsecret"), "{authed_get}");

    for path in [
        "/join?peerAddress=127.0.0.1:9".to_string(),
        format!("/join?peerAddress=127.0.0.1:9&raft-token={prefix_tok}"),
        "/depart?peerAddress=127.0.0.1:9".to_string(),
        format!("/depart?peerAddress=127.0.0.1:9&raft-token={prefix_tok}"),
        "/sql/ts?n=1".to_string(),
        format!("/sql/ts?n=1&raft-token={prefix_tok}"),
        "/sql/nodes?raft=127.0.0.1:1&http=127.0.0.1:2".to_string(),
        format!("/sql/nodes?raft=127.0.0.1:1&http=127.0.0.1:2&raft-token={prefix_tok}"),
        "/sql2pc/status?txn=1".to_string(),
        format!("/sql2pc/status?txn=1&raft-token={prefix_tok}"),
    ] {
        let resp = http_get_raw(&node.http, &path).await;
        assert!(
            resp.starts_with("HTTP/1.1 401"),
            "expected 401 for {path}, got: {resp}"
        );
    }

    // 4. RESP pre-auth oversized telnet line (> 64 KiB) must be rejected
    //    cleanly without stalling or crashing the server.
    let mut big_line = vec![b'A'; 70 * 1024];
    big_line.extend_from_slice(b"\r\n");
    let _ = raw_exchange(&node.resp, &big_line).await;

    // 5. After all adversarial traffic, the node's Raft + RESP + MySQL
    //    planes remain 100% healthy.
    let set = cmd_one_shot(&node.resp, TOKEN, &[b"RAFT", b"SET", b"wp1_k", b"alive"]).await;
    assert_eq!(set, b"+OK", "{}", node.ctx());
    let get = cmd_one_shot(&node.resp, TOKEN, &[b"RAFT", b"GET", b"wp1_k"]).await;
    assert_eq!(get, b"$5\r\nalive", "{}", node.ctx());
}
