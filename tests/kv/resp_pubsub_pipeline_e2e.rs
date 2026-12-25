//! End-to-end RESP2/RESP3 Pub/Sub + Pipeline-64 SET batch coalescing tests (`13-3`).

use std::sync::{Arc, RwLock};
use std::time::Duration;

use rdb::{conf, monitor, resp, state, store, topology};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TOK: &str = "pubsub-pipe-test-token";

fn build_shared(dir: &std::path::Path) -> Arc<state::Shared> {
    let c = conf::Config {
        bind: "127.0.0.1:0".to_string(),
        raft_token: TOK.to_string(),
        keyspace_layout: rdb::storage_port::keyspace::KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let st = store::open(dir.to_str().unwrap()).expect("open store");
    Arc::new(state::Shared {
        mode: state::Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(state::stub_raft(&c))),
        monitor: Arc::new(monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf: c,
    })
}

fn enc(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend_from_slice(format!("${}\r\n{}\r\n", a.len(), a).as_bytes());
    }
    out
}

async fn read_chunk(sock: &mut TcpStream) -> String {
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), sock.read(&mut buf))
        .await
        .expect("read timeout")
        .expect("read io");
    String::from_utf8_lossy(&buf[..n]).to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resp_pubsub_exact_pattern_resp3_cleanup_and_pipeline_set() {
    let dir = std::env::temp_dir().join(format!(
        "rdb-13-3-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let shared = build_shared(&dir);
    let listener = resp::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(resp::serve(listener, Arc::clone(&shared)));

    // 1. RESP2 exact subscriber + RESP3 pattern subscriber
    let mut sub2 = TcpStream::connect(addr).await.unwrap();
    sub2.write_all(&enc(&["AUTH", TOK])).await.unwrap();
    assert!(read_chunk(&mut sub2).await.contains("+OK"));
    sub2.write_all(&enc(&["SUBSCRIBE", "news.tech"])).await.unwrap();
    let ack2 = read_chunk(&mut sub2).await;
    assert!(ack2.contains("subscribe") && ack2.contains("news.tech") && ack2.contains(":1"));

    let mut sub3 = TcpStream::connect(addr).await.unwrap();
    sub3.write_all(&enc(&["HELLO", "3", "AUTH", "default", TOK])).await.unwrap();
    let _ = read_chunk(&mut sub3).await;
    sub3.write_all(&enc(&["PSUBSCRIBE", "news.*"])).await.unwrap();
    let ack3 = read_chunk(&mut sub3).await;
    assert!(ack3.starts_with(">3\r\n") && ack3.contains("psubscribe") && ack3.contains("news.*"));

    // 2. Publisher delivers to BOTH subscribers & checks PUBSUB introspection
    let mut pubc = TcpStream::connect(addr).await.unwrap();
    pubc.write_all(&enc(&["AUTH", TOK])).await.unwrap();
    assert!(read_chunk(&mut pubc).await.contains("+OK"));

    pubc.write_all(&enc(&["PUBSUB", "CHANNELS", "news.*"])).await.unwrap();
    assert!(read_chunk(&mut pubc).await.contains("news.tech"));
    pubc.write_all(&enc(&["PUBSUB", "NUMSUB", "news.tech"])).await.unwrap();
    assert!(read_chunk(&mut pubc).await.contains(":1"));
    pubc.write_all(&enc(&["PUBSUB", "NUMPAT"])).await.unwrap();
    assert!(read_chunk(&mut pubc).await.contains(":1"));

    pubc.write_all(&enc(&["PUBLISH", "news.tech", "hello-orkv"])).await.unwrap();
    assert_eq!(read_chunk(&mut pubc).await, ":2\r\n");

    let msg2 = read_chunk(&mut sub2).await;
    assert!(msg2.starts_with("*3\r\n") && msg2.contains("message") && msg2.contains("hello-orkv"));
    let msg3 = read_chunk(&mut sub3).await;
    assert!(msg3.starts_with(">4\r\n") && msg3.contains("pmessage") && msg3.contains("news.*") && msg3.contains("hello-orkv"));

    // 3. Disconnect cleanup: dropping both subscribers -> PUBLISH returns :0
    drop(sub2);
    drop(sub3);
    tokio::time::sleep(Duration::from_millis(80)).await;
    pubc.write_all(&enc(&["PUBLISH", "news.tech", "nobody"])).await.unwrap();
    assert_eq!(read_chunk(&mut pubc).await, ":0\r\n");

    // 4. Pipeline-64 SET coalescing (including duplicate-key last-write-wins + EX TTL)
    let mut pipe_req = Vec::new();
    for i in 0..64usize {
        pipe_req.extend_from_slice(&enc(&["SET", &format!("pk:{i:02}"), &format!("val_{i:02}")]));
    }
    pipe_req.extend_from_slice(&enc(&["SET", "pk:00", "val_override", "EX", "60"]));
    pubc.write_all(&pipe_req).await.unwrap();

    let mut resp_buf = Vec::new();
    let expected_oks = 65 * 5; // "+OK\r\n" x 65
    while resp_buf.len() < expected_oks {
        let mut tmp = [0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(3), pubc.read(&mut tmp))
            .await
            .unwrap()
            .unwrap();
        resp_buf.extend_from_slice(&tmp[..n]);
    }
    assert_eq!(String::from_utf8_lossy(&resp_buf).matches("+OK\r\n").count(), 65);

    // Verify last-write-wins & durable value reads
    pubc.write_all(&enc(&["GET", "pk:00"])).await.unwrap();
    assert!(read_chunk(&mut pubc).await.contains("val_override"));
    pubc.write_all(&enc(&["GET", "pk:63"])).await.unwrap();
    assert!(read_chunk(&mut pubc).await.contains("val_63"));

    srv.abort();
    drop(shared);
    let _ = std::fs::remove_dir_all(&dir);
}


#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipeline_set_clears_cross_type_families_and_triggers_watch_conflict() {
    let dir = std::env::temp_dir().join(format!(
        "rdb-14-1-pipe-xtype-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let shared = build_shared(&dir);
    let listener = resp::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(resp::serve(listener, Arc::clone(&shared)));

    let mut c1 = TcpStream::connect(addr).await.unwrap();
    c1.write_all(&enc(&["AUTH", TOK])).await.unwrap();
    assert!(read_chunk(&mut c1).await.contains("+OK"));

    let mut c2 = TcpStream::connect(addr).await.unwrap();
    c2.write_all(&enc(&["AUTH", TOK])).await.unwrap();
    assert!(read_chunk(&mut c2).await.contains("+OK"));

    // Seed non-string families + TTL string
    for cmd in [
        &["HSET", "k_hash", "f1", "v1"][..],
        &["ZADD", "k_zset", "1", "m1"][..],
        &["LPUSH", "k_list", "item1"][..],
        &["SET", "k_ttl", "old", "EX", "60"][..],
    ] {
        c1.write_all(&enc(cmd)).await.unwrap();
        let _ = read_chunk(&mut c1).await;
    }

    // c1 WATCHes k_hash and queues a MULTI/EXEC transaction
    c1.write_all(&enc(&["WATCH", "k_hash"])).await.unwrap();
    assert!(read_chunk(&mut c1).await.contains("+OK"));
    c1.write_all(&enc(&["MULTI"])).await.unwrap();
    assert!(read_chunk(&mut c1).await.contains("+OK"));
    c1.write_all(&enc(&["SET", "k_hash", "from_tx"])).await.unwrap();
    assert!(read_chunk(&mut c1).await.contains("+QUEUED"));

    // c2 overwrites all 4 keys in ONE pipelined SET burst
    let mut pipe = Vec::new();
    pipe.extend_from_slice(&enc(&["SET", "k_hash", "str1"]));
    pipe.extend_from_slice(&enc(&["SET", "k_zset", "str2"]));
    pipe.extend_from_slice(&enc(&["SET", "k_list", "str3"]));
    pipe.extend_from_slice(&enc(&["SET", "k_ttl", "str4"]));
    c2.write_all(&pipe).await.unwrap();
    let mut ack = Vec::new();
    while ack.len() < 20 {
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(3), c2.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        ack.extend_from_slice(&buf[..n]);
    }
    assert_eq!(String::from_utf8_lossy(&ack).matches("+OK\r\n").count(), 4);

    // c1 EXEC must abort due to WATCH conflict
    c1.write_all(&enc(&["EXEC"])).await.unwrap();
    assert_eq!(read_chunk(&mut c1).await, "*-1\r\n", "WATCH must detect pipeline SET");

    // Verify zero dual-type corruption and cleared TTL
    for (k, want) in [("k_hash", "str1"), ("k_zset", "str2"), ("k_list", "str3"), ("k_ttl", "str4")] {
        c2.write_all(&enc(&["TYPE", k])).await.unwrap();
        assert_eq!(read_chunk(&mut c2).await, "+string\r\n", "TYPE mismatch for {k}");
        c2.write_all(&enc(&["GET", k])).await.unwrap();
        assert!(read_chunk(&mut c2).await.contains(want), "GET mismatch for {k}");
    }
    c2.write_all(&enc(&["HGETALL", "k_hash"])).await.unwrap();
    assert!(read_chunk(&mut c2).await.contains("WRONGTYPE"));
    c2.write_all(&enc(&["ZRANGE", "k_zset", "0", "-1"])).await.unwrap();
    assert!(read_chunk(&mut c2).await.contains("WRONGTYPE"));
    c2.write_all(&enc(&["LRANGE", "k_list", "0", "-1"])).await.unwrap();
    assert!(read_chunk(&mut c2).await.contains("WRONGTYPE"));
    c2.write_all(&enc(&["TTL", "k_ttl"])).await.unwrap();
    assert_eq!(read_chunk(&mut c2).await, ":-1\r\n");

    srv.abort();
    drop(shared);
    let _ = std::fs::remove_dir_all(&dir);
}
