//! 04-1 Redis RESP2/RESP3 wire protocol conformance E2E (`HELLO`, `CLIENT`,
//! `AUTH`, Map/Set/Null/Double, binary-safe bulk, sticky frames, 200-cmd pipeline).

use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, monitor, resp, state, store, topology};

pub(crate) fn ordered_shared(tag: &str) -> Arc<state::Shared> {
    let dir = std::env::temp_dir().join(format!("rdb-041-conf-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port: u16 = tag.parse().unwrap();
    let conf = conf::Config {
        bind: format!("127.0.0.1:{port}"),
        store_path: dir.to_str().unwrap().to_string(),
        raft_tcp_address: format!("127.0.0.1:{}", port + 100),
        raft_token: "test-token".to_string(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let path = store::data_path(&conf.store_path, &conf.bind);
    let st = store::open(path.to_str().unwrap()).unwrap();
    Arc::new(state::Shared {
        mode: state::Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(state::stub_raft(&conf))),
        monitor: Arc::new(monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf,
    })
}

pub(crate) fn enc(args: &[&[u8]]) -> Vec<u8> {
    let mut b = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        b.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        b.extend_from_slice(a);
        b.extend_from_slice(b"\r\n");
    }
    b
}

pub(crate) async fn read_one(s: &mut TcpStream) -> Vec<u8> {
    let mut buf = vec![0u8; 65536];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
        .await
        .expect("read timeout")
        .unwrap();
    buf.truncate(n);
    buf
}

pub(crate) async fn cmd(s: &mut TcpStream, args: &[&[u8]]) -> Vec<u8> {
    s.write_all(&enc(args)).await.unwrap();
    read_one(s).await
}

#[tokio::test]
async fn resp2_resp3_hello_client_pipeline_and_sticky_frames() {
    let sh = ordered_shared("41401");
    let listener = resp::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(resp::serve(listener, Arc::clone(&sh)));

    // 1) Pre-auth HELLO errors + valid RESP3 handshake with AUTH + SETNAME
    let mut c = TcpStream::connect(addr).await.unwrap();
    let r = cmd(&mut c, &[b"HELLO", b"3"]).await;
    assert!(r.starts_with(b"-NOAUTH "));
    let r = cmd(&mut c, &[b"HELLO", b"4"]).await;
    assert!(r.starts_with(b"-NOPROTO "));
    let r = cmd(&mut c, &[b"HELLO", b"3", b"AUTH", b"default", b"bad"]).await;
    assert!(r.starts_with(b"-WRONGPASS "));

    let hello3 = cmd(
        &mut c,
        &[
            b"HELLO",
            b"3",
            b"AUTH",
            b"default",
            b"test-token",
            b"SETNAME",
            b"conf-cli",
        ],
    )
    .await;
    assert!(hello3.starts_with(b"%7\r\n$6\r\nserver\r\n$3\r\nrdb\r\n"));
    assert!(String::from_utf8_lossy(&hello3).contains(":3\r\n"));

    // 2) CLIENT ID / GETNAME / SETNAME / INFO / LIST / SETINFO / post-auth AUTH
    let gname = cmd(&mut c, &[b"CLIENT", b"GETNAME"]).await;
    assert_eq!(gname, b"$8\r\nconf-cli\r\n");
    let cid = cmd(&mut c, &[b"CLIENT", b"ID"]).await;
    assert!(cid.starts_with(b":") && cid != b":0\r\n");
    let r = cmd(&mut c, &[b"CLIENT", b"SETNAME", b"cli-v3"]).await;
    assert_eq!(r, b"+OK\r\n");
    let r = cmd(&mut c, &[b"CLIENT", b"SETINFO", b"LIB-NAME", b"rdb-test"]).await;
    assert_eq!(r, b"+OK\r\n");
    let r = cmd(&mut c, &[b"CLIENT", b"SETINFO", b"LIB-VER", b"1.0"]).await;
    assert_eq!(r, b"+OK\r\n");
    let cinfo = String::from_utf8_lossy(&cmd(&mut c, &[b"CLIENT", b"INFO"]).await).into_owned();
    assert!(cinfo.contains("name=cli-v3") && cinfo.contains("resp=3"));
    let clist = String::from_utf8_lossy(&cmd(&mut c, &[b"CLIENT", b"LIST"]).await).into_owned();
    assert!(clist.contains("name=cli-v3"));
    let r = cmd(&mut c, &[b"AUTH", b"default", b"test-token"]).await;
    assert_eq!(r, b"+OK\r\n");

    // 3) RESP3 Null (_), Map (%), Set (~), Double (,)
    assert_eq!(cmd(&mut c, &[b"GET", b"missing_r3"]).await, b"_\r\n");
    let _ = cmd(&mut c, &[b"HSET", b"h3", b"f1", b"v1", b"f2", b"v2"]).await;
    assert!(cmd(&mut c, &[b"HGETALL", b"h3"])
        .await
        .starts_with(b"%2\r\n"));
    let _ = cmd(&mut c, &[b"SADD", b"s3", b"m1", b"m2"]).await;
    assert!(cmd(&mut c, &[b"SMEMBERS", b"s3"])
        .await
        .starts_with(b"~2\r\n"));
    let _ = cmd(&mut c, &[b"ZADD", b"z3", b"3.25", b"alice"]).await;
    assert_eq!(
        cmd(&mut c, &[b"ZSCORE", b"z3", b"alice"]).await,
        b",3.25\r\n"
    );
    assert_eq!(
        cmd(&mut c, &[b"INCRBYFLOAT", b"num3", b"1.5"]).await,
        b",1.5\r\n"
    );

    // Binary-safe bulk with embedded CRLF and NUL + sticky fragmented write
    let bin = b"hi\r\n\x00world\r\nend";
    let frame = enc(&[b"SET", b"bin_key", bin]);
    for chunk in frame.chunks(5) {
        c.write_all(chunk).await.unwrap();
    }
    assert_eq!(read_one(&mut c).await, b"+OK\r\n");
    let got_bin = cmd(&mut c, &[b"GET", b"bin_key"]).await;
    let mut want_bin = format!("${}\r\n", bin.len()).into_bytes();
    want_bin.extend_from_slice(bin);
    want_bin.extend_from_slice(b"\r\n");
    assert_eq!(got_bin, want_bin);

    // 4) Large 200-command pipeline in ONE write
    let mut pipe = Vec::new();
    for i in 0..200 {
        let k = format!("pipe:{i}");
        pipe.extend_from_slice(&enc(&[b"SET", k.as_bytes(), b"ok"]));
    }
    c.write_all(&pipe).await.unwrap();
    let expected = b"+OK\r\n".repeat(200);
    let mut acc = Vec::with_capacity(expected.len());
    while acc.len() < expected.len() {
        acc.extend_from_slice(&read_one(&mut c).await);
    }
    assert_eq!(acc, expected);

    // 5) Downgrade back to RESP2 via HELLO 2 -> *14, $-1, *4
    assert!(cmd(&mut c, &[b"HELLO", b"2"]).await.starts_with(b"*14\r\n"));
    assert_eq!(cmd(&mut c, &[b"GET", b"missing_r3"]).await, b"$-1\r\n");
    assert!(cmd(&mut c, &[b"HGETALL", b"h3"])
        .await
        .starts_with(b"*4\r\n"));
    srv.abort();
}
