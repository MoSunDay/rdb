//! WP3 production-readiness E2E: real-process wire tests for async
//! WaitHub disconnect cancellation on blocking XREAD, length-prefixed
//! PEL group isolation on XGROUP DESTROY (`grp` vs `grp2`), and exact
//! `*8` RESP2 wire framing of `XINFO STREAM ... FULL`.

use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;
use common::lite::{boot, frame, pending_rows, resp_text};
use common::TOKEN;

#[tokio::test]
async fn blocking_xread_cancels_on_client_disconnect_and_wakes_asynchronously() {
    let (_node, a) = boot("wp3-cancel").await;

    // 1. Client 1 opens a raw TCP connection, authenticates, blocks on
    //    `XREAD BLOCK 10000`, then abruptly closes its socket.
    {
        let mut s = TcpStream::connect(&a).await.expect("connect c1");
        s.write_all(&frame(&[b"AUTH", TOKEN.as_bytes()]))
            .await
            .expect("auth");
        let mut ok = [0u8; 5];
        s.read_exact(&mut ok).await.expect("auth ok");
        assert_eq!(&ok, b"+OK\r\n");
        s.write_all(&frame(&[
            b"XREAD", b"BLOCK", b"10000", b"STREAMS", b"wp3/q0", b"0-0",
        ]))
        .await
        .expect("send blocking xread");
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Drop socket while server is parked in WaitHub.
    }

    // 2. Client 2 parks on the SAME stream; Client 3 publishes; Client 2
    //    must wake up promptly (< 2s) and receive the entry.
    let mut c2 = TcpStream::connect(&a).await.expect("connect c2");
    c2.write_all(&frame(&[b"AUTH", TOKEN.as_bytes()]))
        .await
        .expect("auth c2");
    let mut ok2 = [0u8; 5];
    c2.read_exact(&mut ok2).await.expect("auth c2 ok");
    assert_eq!(&ok2, b"+OK\r\n");
    c2.write_all(&frame(&[
        b"XREAD", b"BLOCK", b"5000", b"STREAMS", b"wp3/q0", b"0-0",
    ]))
    .await
    .expect("xread c2");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t0 = Instant::now();
    let id = resp_text(&a, &[b"XADD", b"wp3/q0", b"*", b"msg", b"hello"]).await;
    assert!(id.starts_with('$'), "xadd: {id}");
    let mut buf = [0u8; 2048];
    let n = tokio::time::timeout(Duration::from_secs(3), c2.read(&mut buf))
        .await
        .expect("c2 wake within 3s")
        .expect("c2 read");
    let reply = String::from_utf8_lossy(&buf[..n]).into_owned();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "async WaitHub wake took too long: {:?}",
        t0.elapsed()
    );
    assert!(
        reply.contains("hello"),
        "expected delivered entry after wake, got: {reply}"
    );
}

#[tokio::test]
async fn xgroup_destroy_prefix_isolation_and_xinfo_full_wire_framing() {
    let (_node, a) = boot("wp3-prefix").await;
    let s = b"wp3p/q0";

    // Seed 2 entries and two prefix-sharing groups: `grp` and `grp2`.
    assert!(resp_text(&a, &[b"XADD", s, b"1-1", b"k", b"v1"])
        .await
        .contains("1-1"));
    assert!(resp_text(&a, &[b"XADD", s, b"1-2", b"k", b"v2"])
        .await
        .contains("1-2"));
    assert_eq!(
        resp_text(&a, &[b"XGROUP", b"CREATE", s, b"grp", b"0-0"]).await,
        "+OK"
    );
    assert_eq!(
        resp_text(&a, &[b"XGROUP", b"CREATE", s, b"grp2", b"0-0"]).await,
        "+OK"
    );

    // Deliver both entries to both groups so both have PEL rows on disk.
    let _ = resp_text(
        &a,
        &[b"XREADGROUP", b"GROUP", b"grp", b"c1", b"STREAMS", s, b">"],
    )
    .await;
    let _ = resp_text(
        &a,
        &[b"XREADGROUP", b"GROUP", b"grp2", b"c2", b"STREAMS", s, b">"],
    )
    .await;
    assert_eq!(pending_rows(&a, s, b"grp", 10).await.len(), 2);
    assert_eq!(pending_rows(&a, s, b"grp2", 10).await.len(), 2);

    // Destroy `grp`: `grp2`'s PEL entries MUST survive completely intact!
    assert_eq!(
        resp_text(&a, &[b"XGROUP", b"DESTROY", s, b"grp"]).await,
        ":1"
    );
    let grp2_pel = pending_rows(&a, s, b"grp2", 10).await;
    assert_eq!(
        grp2_pel.len(),
        2,
        "destroying `grp` must NOT wipe prefix-sibling `grp2` PEL: {grp2_pel:?}"
    );

    // Pipeline `XINFO STREAM wp3p/q0 FULL` + `PING` on one persistent TCP
    // socket: verifies `*8\r\n` exact array header and zero RESP desync.
    let mut sock = TcpStream::connect(&a).await.expect("connect");
    sock.write_all(&frame(&[b"AUTH", TOKEN.as_bytes()]))
        .await
        .expect("auth");
    let mut ok = [0u8; 5];
    sock.read_exact(&mut ok).await.expect("auth ok");
    assert_eq!(&ok, b"+OK\r\n");

    let mut req = frame(&[b"XINFO", b"STREAM", s, b"FULL"]);
    req.extend_from_slice(&frame(&[b"PING"]));
    sock.write_all(&req)
        .await
        .expect("write pipelined xinfo+ping");

    let mut buf = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !buf.ends_with(b"+PONG\r\n") {
        let mut tmp = [0u8; 4096];
        match tokio::time::timeout(Duration::from_millis(200), sock.read(&mut tmp)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
            _ => {}
        }
    }
    let wire = String::from_utf8_lossy(&buf);
    assert!(
        wire.starts_with("*8\r\n"),
        "XINFO STREAM FULL must emit *8 array header: {wire:?}"
    );
    assert!(
        wire.contains("grp2") && wire.ends_with("+PONG\r\n"),
        "pipelined PING after XINFO FULL must land cleanly without framing desync: {wire:?}"
    );
}
