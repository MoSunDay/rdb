//! 3-node OS-process `ExtentRuntime` + official `lapin` v4 AMQP 0-9-1 deep E2E & SIGKILL chaos (`34-2`):
//! 1. `Tx.Select -> 100x Basic.Publish -> Tx.Commit` SIGKILL durability + `CF_KV == 0` + invalid settle tag rollback;
//! 2. `basic_nack(multiple=true, requeue=true)` FIFO `[0..20]` order + `basic_nack(multiple=true, requeue=false)` 100->DLX SIGKILL;
//! 3. 4 competing `lapin` channels (`basic_qos(25)`) with `basic_ack(multiple=true)` + mid-consumption `SIGKILL` exact union `0..200`;
//! 4. `Queue.Purge` / `Queue.Delete` 3-node Extent orphan GC reclamation + surviving queue `SIGKILL` integrity.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use lapin::options::*;
use lapin::types::{AMQPValue, FieldTable, LongString};
use lapin::{BasicProperties, Connection, ConnectionProperties, ExchangeKind};
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{self, cmd_one_shot, contains_bytes};

struct ExtNode {
    child: Child,
    dir: PathBuf,
    port: u16,
    eport: u16,
    nid: u64,
    peers: String,
}

impl ExtNode {
    fn at(&self, off: u16) -> String { format!("127.0.0.1:{}", self.port + off) }
    fn tok(&self) -> String { std::fs::read_to_string(self.dir.join("standalone_token")).unwrap_or_default().trim().into() }
    fn kill_now(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}

impl Drop for ExtNode { fn drop(&mut self) { self.kill_now(); } }

fn spawn_ext(dir: &Path, port: u16, eport: u16, nid: u64, peers: &str) -> ExtNode {
    std::fs::create_dir_all(dir).expect("mkdir");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("stderr.log")).expect("log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args([
        "standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft",
        "--extent-bind", &format!("127.0.0.1:{eport}"), "--extent-node-id", &nid.to_string(),
        "--extent-peers", peers, "--extent-gc-interval-ms", "120",
    ]).arg("--dir").arg(dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RDB_DEBUG_REPL", "RUST_LOG"] { cmd.env_remove(k); }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn");
    ExtNode { child, dir: dir.to_path_buf(), port, eport, nid, peers: peers.into() }
}

fn sigkill_respawn(n: &mut ExtNode) {
    n.kill_now();
    *n = spawn_ext(&n.dir, n.port, n.eport, n.nid, &n.peers);
}

async fn readyz_ok(addr: &str) -> bool {
    let Ok(mut s) = TcpStream::connect(addr).await else { return false };
    let req = b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    if s.write_all(req).await.is_err() { return false; }
    let mut b = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut b)).await;
    String::from_utf8_lossy(&b).contains("\"ready\":true")
}

async fn wait_node(n: &mut ExtNode) -> String {
    let dl = Instant::now() + Duration::from_secs(25);
    loop {
        if let Ok(Some(ex)) = n.child.try_wait() {
            let log = std::fs::read_to_string(n.dir.join("stderr.log")).unwrap_or_default();
            panic!("node {} exited ({ex}): {log}", n.nid);
        }
        let tok = n.tok();
        if !tok.is_empty() && contains_bytes(&cmd_one_shot(&n.at(0), &tok, &[b"PING"]).await, b"PONG")
            && readyz_ok(&n.at(3)).await
            && TcpStream::connect(format!("127.0.0.1:{}", n.eport)).await.is_ok()
            && TcpStream::connect(n.at(13)).await.is_ok()
        {
            return tok;
        }
        assert!(Instant::now() < dl, "node {} not ready", n.nid);
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

async fn boot_3(root: &Path) -> ([ExtNode; 3], [String; 3]) {
    let ps = [common::reserve_port_block(14), common::reserve_port_block(14), common::reserve_port_block(14)];
    let eps = [common::free_port(), common::free_port(), common::free_port()];
    let peers = format!("1=127.0.0.1:{}@r1,2=127.0.0.1:{}@r2,3=127.0.0.1:{}@r3", eps[0], eps[1], eps[2]);
    let mut ns = [
        spawn_ext(&root.join("n1"), ps[0], eps[0], 1, &peers),
        spawn_ext(&root.join("n2"), ps[1], eps[1], 2, &peers),
        spawn_ext(&root.join("n3"), ps[2], eps[2], 3, &peers),
    ];
    let toks = [wait_node(&mut ns[0]).await, wait_node(&mut ns[1]).await, wait_node(&mut ns[2]).await];
    (ns, toks)
}

fn amqp_uri(n: &ExtNode, tok: &str) -> String { format!("amqp://guest:{tok}@{}/%2f?heartbeat=5", n.at(13)) }

fn ext_stats(dir: &Path) -> (usize, u64) {
    std::fs::read_dir(dir.join("extents")).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
        .fold((0, 0), |(c, b), e| (c + 1, b + e.metadata().map(|m| m.len()).unwrap_or(0)))
}

fn assert_zero_amqp_cf_kv(node_dir: &Path) {
    let port = open_orkv_port(&node_dir.join("data")).expect("open orkv store");
    let leaked = storage_port::kv_scan_prefix(&port, CF_KV, b"__amqp:", 16).expect("scan CF_KV");
    assert!(leaked.is_empty(), "CF_KV must hold 0 __amqp: payload keys, found {}", leaked.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn amqp_tx_commit_100_atomic_sigkill_and_invalid_tag_rollback_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3(root.path()).await;
    let uri = amqp_uri(&ns[0], &toks[0]);
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin");
    let ch = conn.create_channel().await.expect("ch");
    ch.queue_declare("q.tx100".into(), QueueDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();
    ch.tx_select().await.unwrap();
    for i in 0..100usize {
        ch.basic_publish("".into(), "q.tx100".into(), BasicPublishOptions::default(), format!("tx100-{i:03}").as_bytes(), BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    }
    ch.tx_commit().await.unwrap();
    for n in &ns { assert!(ext_stats(&n.dir).0 >= 1, "node {} must have .ext replica", n.nid); }

    // Invalid settle tag inside a new Tx must return PRECONDITION_FAILED and leak 0 publishes!
    let ch_bad = conn.create_channel().await.expect("ch_bad");
    ch_bad.tx_select().await.unwrap();
    for i in 0..5usize {
        ch_bad.basic_publish("".into(), "q.tx100".into(), BasicPublishOptions::default(), format!("leak-{i}").as_bytes(), BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    }
    ch_bad.basic_ack(999_999, BasicAckOptions::default()).await.unwrap();
    assert!(ch_bad.tx_commit().await.is_err(), "tx_commit with bogus delivery tag must fail");
    let _ = conn.close(200, "done".into()).await;

    // SIGKILL node 1 and restart -> verify exact 100/100 messages & 0 leaked messages!
    sigkill_respawn(&mut ns[0]);
    assert_eq!(wait_node(&mut ns[0]).await, toks[0]);
    let conn2 = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin2");
    let ch2 = conn2.create_channel().await.unwrap();
    let mut got = Vec::with_capacity(100);
    while let Some(g) = ch2.basic_get("q.tx100".into(), BasicGetOptions { no_ack: true }).await.unwrap() {
        got.push(String::from_utf8_lossy(&g.data).into_owned());
    }
    let expected: Vec<String> = (0..100).map(|i| format!("tx100-{i:03}")).collect();
    assert_eq!(got, expected, "100/100 Tx.Commit messages must survive SIGKILL with 0 leaked rollback publishes");
    let _ = conn2.close(200, "bye".into()).await;
    for n in &mut ns { n.kill_now(); }
    assert_zero_amqp_cf_kv(&ns[0].dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn amqp_multiple_nack_requeue_fifo_order_and_batch_dlx_sigkill_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3(root.path()).await;
    let uri = amqp_uri(&ns[0], &toks[0]);
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin");
    let ch = conn.create_channel().await.unwrap();
    ch.exchange_declare("ex.dlx".into(), ExchangeKind::Direct, ExchangeDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();
    ch.queue_declare("q.dlx".into(), QueueDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();
    ch.queue_bind("q.dlx".into(), "ex.dlx".into(), "dead".into(), QueueBindOptions::default(), FieldTable::default()).await.unwrap();
    let mut args = FieldTable::default();
    args.insert("x-dead-letter-exchange".into(), AMQPValue::LongString(LongString::from("ex.dlx")));
    args.insert("x-dead-letter-routing-key".into(), AMQPValue::LongString(LongString::from("dead")));
    ch.queue_declare("q.src".into(), QueueDeclareOptions { durable: true, ..Default::default() }, args).await.unwrap();

    // 1) 20 messages -> basic_nack(multiple=true, requeue=true) preserves strict FIFO [0..20]
    ch.tx_select().await.unwrap();
    for i in 0..20usize {
        ch.basic_publish("".into(), "q.src".into(), BasicPublishOptions::default(), format!("fifo-{i:02}").as_bytes(), BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    }
    ch.tx_commit().await.unwrap();
    let c2 = conn.create_channel().await.unwrap();
    let mut last_tag = 0u64;
    for _ in 0..20 { last_tag = c2.basic_get("q.src".into(), BasicGetOptions { no_ack: false }).await.unwrap().expect("m").delivery_tag; }
    c2.basic_nack(last_tag, BasicNackOptions { multiple: true, requeue: true }).await.unwrap();
    let mut fifo = Vec::with_capacity(20);
    for _ in 0..20 {
        let g = c2.basic_get("q.src".into(), BasicGetOptions { no_ack: false }).await.unwrap().expect("requeued");
        assert!(g.redelivered);
        last_tag = g.delivery_tag;
        fifo.push(String::from_utf8_lossy(&g.data).into_owned());
    }
    assert_eq!(fifo, (0..20).map(|i| format!("fifo-{i:02}")).collect::<Vec<_>>());
    c2.basic_ack(last_tag, BasicAckOptions { multiple: true }).await.unwrap();

    // 2) 100 messages -> basic_nack(multiple=true, requeue=false) -> DLX + SIGKILL
    for i in 0..100usize {
        ch.basic_publish("".into(), "q.src".into(), BasicPublishOptions::default(), format!("dlx-{i:03}").as_bytes(), BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    }
    ch.tx_commit().await.unwrap();
    for _ in 0..100 { last_tag = c2.basic_get("q.src".into(), BasicGetOptions { no_ack: false }).await.unwrap().expect("src").delivery_tag; }
    c2.basic_nack(last_tag, BasicNackOptions { multiple: true, requeue: false }).await.unwrap();
    let _ = conn.close(200, "done".into()).await;

    sigkill_respawn(&mut ns[0]);
    assert_eq!(wait_node(&mut ns[0]).await, toks[0]);
    let conn2 = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin2");
    let ch2 = conn2.create_channel().await.unwrap();
    assert!(ch2.basic_get("q.src".into(), BasicGetOptions { no_ack: true }).await.unwrap().is_none(), "q.src must have 0 redeliveries");
    let mut dlx = Vec::with_capacity(100);
    while let Some(g) = ch2.basic_get("q.dlx".into(), BasicGetOptions { no_ack: true }).await.unwrap() {
        dlx.push(String::from_utf8_lossy(&g.data).into_owned());
    }
    assert_eq!(dlx, (0..100).map(|i| format!("dlx-{i:03}")).collect::<Vec<_>>());
    let _ = conn2.close(200, "bye".into()).await;
    for n in &mut ns { n.kill_now(); }
    assert_zero_amqp_cf_kv(&ns[0].dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn amqp_4_competing_channels_multiple_ack_qos_sigkill_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3(root.path()).await;
    let uri = amqp_uri(&ns[0], &toks[0]);
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin");
    let pch = conn.create_channel().await.unwrap();
    pch.queue_declare("q.comp".into(), QueueDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();
    pch.tx_select().await.unwrap();
    let pad = vec![b'A'; 16 * 1024 - 8];
    for i in 0..200usize {
        let mut body = format!("m{i:03}:000").into_bytes();
        body.extend_from_slice(&pad);
        pch.basic_publish("".into(), "q.comp".into(), BasicPublishOptions::default(), &body, BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    }
    pch.tx_commit().await.unwrap();
    for n in &ns { assert!(ext_stats(&n.dir).1 >= 200 * 16 * 1024, "3 nodes must replicate 200x16KiB .ext"); }

    // 4 competing channels with basic_qos(25), each acking 1 batch of 25 (= 100 total) via multiple=true, leaving 100 unacked!
    let acked: Arc<Mutex<HashSet<usize>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut workers = tokio::task::JoinSet::new();
    for w in 0..4usize {
        let u = uri.clone();
        let ack_c = Arc::clone(&acked);
        workers.spawn(async move {
            let c = Connection::connect(&u, ConnectionProperties::default()).await.expect("wc");
            let ch = c.create_channel().await.unwrap();
            ch.basic_qos(25, BasicQosOptions::default()).await.unwrap();
            let mut cons = ch.basic_consume("q.comp".into(), format!("c{w}").into(), BasicConsumeOptions::default(), FieldTable::default()).await.unwrap();
            let mut batch_ids = Vec::with_capacity(25);
            let mut last_tag = 0u64;
            while batch_ids.len() < 25 {
                let d = tokio::time::timeout(Duration::from_secs(10), cons.next()).await.expect("to").expect("st").expect("del");
                let id: usize = std::str::from_utf8(&d.data[1..4]).unwrap().parse().unwrap();
                batch_ids.push(id);
                last_tag = d.delivery_tag;
            }
            ch.basic_ack(last_tag, BasicAckOptions { multiple: true }).await.unwrap();
            ack_c.lock().unwrap().extend(batch_ids);
            // Leave channel open briefly so next prefetched unacked batch sits in flight during SIGKILL!
            tokio::time::sleep(Duration::from_millis(60)).await;
        });
    }
    while let Some(r) = workers.join_next().await { r.expect("worker"); }
    let pre_acked = acked.lock().unwrap().clone();
    assert_eq!(pre_acked.len(), 100);

    // Hard SIGKILL node 1 mid-consumption -> restart -> drain remaining unacked messages!
    sigkill_respawn(&mut ns[0]);
    assert_eq!(wait_node(&mut ns[0]).await, toks[0]);
    let conn2 = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin2");
    let ch2 = conn2.create_channel().await.unwrap();
    let mut post_ids = HashSet::new();
    while let Some(g) = ch2.basic_get("q.comp".into(), BasicGetOptions { no_ack: true }).await.unwrap() {
        assert_eq!(g.data.len(), 16 * 1024);
        let id: usize = std::str::from_utf8(&g.data[1..4]).unwrap().parse().unwrap();
        assert!(!pre_acked.contains(&id), "already-acked id {id} must NOT redeliver after SIGKILL");
        assert!(post_ids.insert(id), "duplicate id {id}");
    }
    let union: HashSet<usize> = pre_acked.union(&post_ids).copied().collect();
    assert_eq!(union.len(), 200, "union of acked ({}) + recovered ({}) must equal 0..200", pre_acked.len(), post_ids.len());
    let _ = conn2.close(200, "bye".into()).await;
    for n in &mut ns { n.kill_now(); }
    assert_zero_amqp_cf_kv(&ns[0].dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn amqp_extent_queue_purge_delete_gc_and_survivor_sigkill_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3(root.path()).await;
    let uri = amqp_uri(&ns[0], &toks[0]);
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin");
    let ch = conn.create_channel().await.unwrap();
    ch.queue_declare("q.survivor".into(), QueueDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();
    ch.queue_declare("q.victim".into(), QueueDeclareOptions { durable: true, ..Default::default() }, FieldTable::default()).await.unwrap();

    ch.tx_select().await.unwrap();
    let p16 = vec![0x55u8; 16 * 1024];
    let p32 = vec![0xAAu8; 32 * 1024];
    for i in 0..30usize {
        let mut b = format!("surv-{i:02}:").into_bytes(); b.extend_from_slice(&p16);
        ch.basic_publish("".into(), "q.survivor".into(), BasicPublishOptions::default(), &b, BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    }
    for i in 0..40usize {
        let mut b = format!("vict-{i:02}:").into_bytes(); b.extend_from_slice(&p32);
        ch.basic_publish("".into(), "q.victim".into(), BasicPublishOptions::default(), &b, BasicProperties::default().with_delivery_mode(2)).await.unwrap();
    }
    ch.tx_commit().await.unwrap();
    let peak_bytes: [u64; 3] = [ext_stats(&ns[0].dir).1, ext_stats(&ns[1].dir).1, ext_stats(&ns[2].dir).1];
    assert!(peak_bytes.iter().all(|&b| b >= 30 * 16 * 1024 + 40 * 32 * 1024));

    let purged = ch.queue_purge("q.victim".into(), QueuePurgeOptions::default()).await.unwrap();
    assert_eq!(purged, 40);
    ch.queue_delete("q.victim".into(), QueueDeleteOptions::default()).await.unwrap();

    // Wait up to 3s for 3-node Extent orphan GC to unlink q.victim's .ext segment on all 3 nodes!
    let dl = Instant::now() + Duration::from_secs(3);
    loop {
        let cur: [u64; 3] = [ext_stats(&ns[0].dir).1, ext_stats(&ns[1].dir).1, ext_stats(&ns[2].dir).1];
        if cur.iter().zip(peak_bytes.iter()).all(|(c, p)| *c + 1024 * 1024 <= *p) { break; }
        assert!(Instant::now() < dl, "3-node Extent GC did not reclaim q.victim .ext: cur={cur:?} peak={peak_bytes:?}");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let _ = conn.close(200, "done".into()).await;

    sigkill_respawn(&mut ns[0]);
    assert_eq!(wait_node(&mut ns[0]).await, toks[0]);
    let conn2 = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin2");
    let ch2 = conn2.create_channel().await.unwrap();
    let mut got = 0usize;
    while let Some(g) = ch2.basic_get("q.survivor".into(), BasicGetOptions { no_ack: true }).await.unwrap() {
        assert!(g.data.starts_with(format!("surv-{got:02}:").as_bytes()));
        got += 1;
    }
    assert_eq!(got, 30, "q.survivor must retain all 30 messages after q.victim GC + SIGKILL");
    let ch_chk = conn2.create_channel().await.unwrap();
    assert!(ch_chk.queue_declare("q.victim".into(), QueueDeclareOptions { passive: true, ..Default::default() }, FieldTable::default()).await.is_err());
    let _ = conn2.close(200, "bye".into()).await;
    for n in &mut ns { n.kill_now(); }
    assert_zero_amqp_cf_kv(&ns[0].dir);
}
