//! WP4 production-readiness E2E: real-process proof that an unreachable
//! `/join` times out on learner catch-up, rolls back without poisoning
//! leader quorum (subsequent `RAFT SET` commits immediately!), exits 0
//! cleanly on SIGTERM, and persists both pre- and post-join Raft writes
//! durably across restart.

use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;
use common::{cmd_one_shot, free_addr, spawn_node, wait_leader, wait_resp_ready, ProcNode, TOKEN};

async fn http_get_long(addr: &str, path: &str, timeout: Duration) -> String {
    let mut s = TcpStream::connect(addr).await.expect("connect http");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.expect("write http");
    let mut buf = Vec::new();
    tokio::time::timeout(timeout, s.read_to_end(&mut buf))
        .await
        .expect("http response within timeout")
        .expect("read http");
    String::from_utf8_lossy(&buf).into_owned()
}

async fn sigterm_exit_code(node: &mut ProcNode) -> i32 {
    let pid = node.child.id();
    let st = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill -TERM");
    assert!(st.success(), "kill -TERM failed: {st}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(code) = node.child.try_wait().expect("try_wait") {
            return code.code().unwrap_or(-1);
        }
        assert!(
            Instant::now() < deadline,
            "node did not exit within 10s of SIGTERM\n{}",
            node.ctx()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn unreachable_join_rolls_back_and_leader_keeps_committing_across_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut node = spawn_node(dir.path(), 0, true, None);
    wait_resp_ready(&mut node, 15).await;
    let mut nodes = vec![node];
    wait_leader(&nodes, 15).await;

    // 1. Pre-join Raft commit succeeds.
    assert_eq!(
        cmd_one_shot(&nodes[0].resp, TOKEN, &[b"RAFT", b"SET", b"pre", b"v1"]).await,
        b"+OK",
        "{}",
        nodes[0].ctx()
    );

    // 2. Join an unreachable peer: must time out after ~15s learner
    //    catch-up window and roll back cleanly instead of promoting to
    //    voter and poisoning quorum.
    let dead_peer = free_addr();
    let t0 = Instant::now();
    let resp = http_get_long(
        &nodes[0].http,
        &format!("/join?peerAddress={dead_peer}&raft-token={TOKEN}"),
        Duration::from_secs(30),
    )
    .await;
    let elapsed = t0.elapsed();
    assert!(
        resp.contains("internal error"),
        "unreachable join must report error: {resp}"
    );
    assert!(
        elapsed >= Duration::from_secs(14) && elapsed < Duration::from_secs(28),
        "expected ~15s learner catch-up timeout, got {elapsed:?}"
    );

    // 3. Membership contains ONLY self (no lingering learner or joint voter).
    let raw_nodes = cmd_one_shot(&nodes[0].resp, TOKEN, &[b"RAFT", b"NODES"]).await;
    let nodes_str = String::from_utf8_lossy(&raw_nodes);
    assert!(
        !nodes_str.contains(&dead_peer),
        "dead peer leaked into RAFT NODES after failed join: {nodes_str}"
    );

    // 4. Critical quorum proof: subsequent Raft writes commit immediately!
    //    (With openraft's blocking add_learner bug, this hung forever.)
    assert_eq!(
        cmd_one_shot(&nodes[0].resp, TOKEN, &[b"RAFT", b"SET", b"post", b"v2"]).await,
        b"+OK",
        "leader quorum was poisoned after failed join!\n{}",
        nodes[0].ctx()
    );

    // 5. Graceful SIGTERM exits 0 (no RocksDB atexit pthread abort).
    let code = sigterm_exit_code(&mut nodes[0]).await;
    assert_eq!(code, 0, "SIGTERM must exit 0\n{}", nodes[0].ctx());

    // 6. Respawn same node from disk: both pre- and post-join Raft writes survive.
    nodes[0].respawn();
    wait_resp_ready(&mut nodes[0], 15).await;
    wait_leader(&nodes, 15).await;
    assert_eq!(
        cmd_one_shot(&nodes[0].resp, TOKEN, &[b"RAFT", b"GET", b"pre"]).await,
        b"$2\r\nv1",
        "{}",
        nodes[0].ctx()
    );
    assert_eq!(
        cmd_one_shot(&nodes[0].resp, TOKEN, &[b"RAFT", b"GET", b"post"]).await,
        b"$2\r\nv2",
        "{}",
        nodes[0].ctx()
    );
}
