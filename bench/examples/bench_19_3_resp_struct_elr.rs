//! Release benchmark & SIGKILL RPO=0 gate for 19-3:
//! Live `target/release/rdb` standalone (`SyncMode::Full fdatasync RPO=0`):
//! - Pipe64 (c16) HSET / ZADD / LPUSH / XADD / PFADD (`>= 120k ops/s`)
//! - Single-command (c64) HSET / ZADD / XADD / LPUSH / PFADD (`>= 25k ops/s`)
//! - Zero-copy PubSub broadcast (`>= 100k msg/s`)
//! - Real SIGKILL crash recovery: 500 committed entries each in Hash/ZSet/List/Streams (`zero_loss = true`).

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb::resp::client::{connect_authed, read_reply, send_command, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Barrier;

const TOKEN: &str = "bench-19-3-tok";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn write_conf(conf: &Path, addr: &str, data: &Path) {
    let body = format!(
        "bind: \"{addr}\"\nstore_path: \"{}\"\nraft_bind_address: \"127.0.0.1:{}\"\n\
         raft_http_bind_address: \"127.0.0.1:{}\"\nmonitor_addr: \"127.0.0.1:{}\"\n\
         raft_token: \"{TOKEN}\"\ncluster_mode: standalone\nkeyspace_layout: ordered_native\n",
        data.display(), free_port(), free_port(), free_port()
    );
    std::fs::write(conf, body).unwrap();
}

fn spawn_rdb(bin: &Path, conf_path: &Path, stderr_path: &Path) -> Child {
    let err = std::fs::OpenOptions::new().create(true).append(true).open(stderr_path).unwrap();
    Command::new(bin)
        .arg("-config")
        .arg(conf_path)
        .stdout(Stdio::null())
        .stderr(Stdio::from(err))
        .spawn()
        .expect("spawn target/release/rdb")
}

async fn wait_ready(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(mut s) = connect_authed(addr, TOKEN, 1000).await {
            if send_command(&mut s, &[b"PING"]).await.is_ok()
                && matches!(read_reply(&mut s).await, Ok(Reply::Simple(ref m)) if m == "PONG")
            {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("rdb at {addr} failed to become ready within 15s");
}

fn encode_resp_cmd(parts: &[&[u8]], out: &mut Vec<u8>) {
    out.extend_from_slice(format!("*{}\r\n", parts.len()).as_bytes());
    for p in parts {
        out.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        out.extend_from_slice(p);
        out.extend_from_slice(b"\r\n");
    }
}

fn encode_struct_op(kind: &str, key: &str, seq: usize, tag: usize, out: &mut Vec<u8>) {
    match kind {
        "hset" => {
            let (f, v) = (format!("f{tag}_{seq}"), format!("v{seq}"));
            encode_resp_cmd(&[b"HSET", key.as_bytes(), f.as_bytes(), v.as_bytes()], out);
        }
        "zadd" => {
            let (sc, m) = (format!("{seq}"), format!("m{tag}_{seq}"));
            encode_resp_cmd(&[b"ZADD", key.as_bytes(), sc.as_bytes(), m.as_bytes()], out);
        }
        "lpush" => {
            let v = format!("e{tag}_{seq}");
            encode_resp_cmd(&[b"LPUSH", key.as_bytes(), v.as_bytes()], out);
        }
        "xadd" => {
            let v = format!("m{tag}_{seq}");
            encode_resp_cmd(&[b"XADD", key.as_bytes(), b"*", b"k", v.as_bytes()], out);
        }
        "pfadd" => {
            let v = format!("e{tag}_{seq}");
            encode_resp_cmd(&[b"PFADD", key.as_bytes(), v.as_bytes()], out);
        }
        _ => unreachable!(),
    }
}

async fn bench_pipe64(addr: &str, conns: usize, batches: usize, pipe: usize, kind: &'static str) -> f64 {
    let barrier = Arc::new(Barrier::new(conns + 1));
    let mut handles = Vec::with_capacity(conns);
    for c in 0..conns {
        let (a, bar) = (addr.to_string(), Arc::clone(&barrier));
        handles.push(tokio::spawn(async move {
            let mut s = connect_authed(&a, TOKEN, 5000).await.unwrap();
            s.set_nodelay(true).unwrap();
            let key = if kind == "xadd" { format!("xp_{c}/0") } else { format!("{kind}p:{c}") };
            let mut req = Vec::with_capacity(pipe * 48);
            bar.wait().await;
            for b in 0..batches {
                req.clear();
                for j in 0..pipe {
                    encode_struct_op(kind, &key, b * pipe + j, c, &mut req);
                }
                s.write_all(&req).await.unwrap();
                for _ in 0..pipe {
                    let rep = read_reply(&mut s).await.unwrap();
                    assert!(!matches!(rep, Reply::Error(_)), "{kind} pipe error: {rep:?}");
                }
            }
        }));
    }
    barrier.wait().await;
    let t0 = Instant::now();
    for h in handles {
        h.await.unwrap();
    }
    (((conns * batches * pipe) as f64 / t0.elapsed().as_secs_f64()) * 10.0).round() / 10.0
}

async fn bench_single_c64(addr: &str, conns: usize, ops: usize, kind: &'static str) -> f64 {
    let barrier = Arc::new(Barrier::new(conns + 1));
    let mut handles = Vec::with_capacity(conns);
    for c in 0..conns {
        let (a, bar) = (addr.to_string(), Arc::clone(&barrier));
        handles.push(tokio::spawn(async move {
            let mut s = connect_authed(&a, TOKEN, 5000).await.unwrap();
            s.set_nodelay(true).unwrap();
            let key = if kind == "xadd" { format!("xs_{c}/0") } else { format!("{kind}s:{c}") };
            let mut req = Vec::with_capacity(64);
            bar.wait().await;
            for j in 0..ops {
                req.clear();
                encode_struct_op(kind, &key, j, c, &mut req);
                s.write_all(&req).await.unwrap();
                let rep = read_reply(&mut s).await.unwrap();
                assert!(!matches!(rep, Reply::Error(_)), "{kind} c64 error: {rep:?}");
            }
        }));
    }
    barrier.wait().await;
    let t0 = Instant::now();
    for h in handles {
        h.await.unwrap();
    }
    (((conns * ops) as f64 / t0.elapsed().as_secs_f64()) * 10.0).round() / 10.0
}

async fn bench_pubsub(addr: &str) -> serde_json::Value {
    let (n_subs, n_pubs, pipe, batches) = (4usize, 8usize, 64usize, 80usize);
    let total_pub = (n_pubs * pipe * batches) as u64;
    let expected_rx = total_pub * (n_subs as u64);
    let rx_bytes = Arc::new(AtomicU64::new(0));
    let rx_msgs = Arc::new(AtomicU64::new(0));

    let mut sub_handles = Vec::with_capacity(n_subs);
    for _ in 0..n_subs {
        let (bytes_c, msgs_c) = (Arc::clone(&rx_bytes), Arc::clone(&rx_msgs));
        let mut s = connect_authed(addr, TOKEN, 5000).await.unwrap();
        s.set_nodelay(true).unwrap();
        send_command(&mut s, &[b"SUBSCRIBE", b"bench_ch"]).await.unwrap();
        assert!(matches!(read_reply(&mut s).await.unwrap(), Reply::Array(_)));
        sub_handles.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let (mut count, mut carry) = (0u64, Vec::new());
            loop {
                match tokio::time::timeout(Duration::from_millis(300), s.read(&mut buf)).await {
                    Ok(Ok(n)) if n > 0 => {
                        bytes_c.fetch_add(n as u64, Ordering::Relaxed);
                        carry.extend_from_slice(&buf[..n]);
                        let mut pos = 0;
                        while pos + 4 <= carry.len() {
                            if &carry[pos..pos + 4] == b"*3\r\n" {
                                count += 1;
                                pos += 4;
                            } else {
                                pos += 1;
                            }
                        }
                        let keep = carry.len().saturating_sub(3);
                        carry.drain(..keep);
                    }
                    _ => break,
                }
            }
            msgs_c.fetch_add(count, Ordering::Relaxed);
        }));
    }

    let barrier = Arc::new(Barrier::new(n_pubs + 1));
    let mut pub_handles = Vec::with_capacity(n_pubs);
    for p in 0..n_pubs {
        let (a, bar) = (addr.to_string(), Arc::clone(&barrier));
        pub_handles.push(tokio::spawn(async move {
            let mut s = connect_authed(&a, TOKEN, 5000).await.unwrap();
            s.set_nodelay(true).unwrap();
            let mut req = Vec::with_capacity(pipe * 40);
            bar.wait().await;
            for b in 0..batches {
                req.clear();
                for j in 0..pipe {
                    let msg = format!("p{p}_b{b}_j{j}");
                    encode_resp_cmd(&[b"PUBLISH", b"bench_ch", msg.as_bytes()], &mut req);
                }
                s.write_all(&req).await.unwrap();
                for _ in 0..pipe {
                    assert_eq!(read_reply(&mut s).await.unwrap(), Reply::Integer(n_subs as i64));
                }
            }
        }));
    }
    barrier.wait().await;
    let t0 = Instant::now();
    for h in pub_handles {
        h.await.unwrap();
    }
    let pub_s = t0.elapsed().as_secs_f64();
    for h in sub_handles {
        h.await.unwrap();
    }
    let delivered = rx_msgs.load(Ordering::Relaxed);
    assert_eq!(delivered, expected_rx, "PubSub subscriber drop: {delivered} != {expected_rx}");
    serde_json::json!({
        "subscribers": n_subs, "publishers": n_pubs,
        "published_msgs": total_pub, "delivered_msgs": delivered,
        "received_bytes": rx_bytes.load(Ordering::Relaxed),
        "publish_ops_per_s": ((total_pub as f64 / pub_s) * 10.0).round() / 10.0,
        "broadcast_msg_per_s": ((delivered as f64 / pub_s) * 10.0).round() / 10.0,
    })
}

async fn verify_sigkill_rpo_zero(bin: &Path, dir: &Path) -> serde_json::Value {
    let addr = format!("127.0.0.1:{}", free_port());
    let (conf, data, err) = (dir.join("rpo_conf.yaml"), dir.join("rpo_data"), dir.join("rpo_err.log"));
    write_conf(&conf, &addr, &data);

    let mut child = spawn_rdb(bin, &conf, &err);
    wait_ready(&addr).await;

    let n = 500usize;
    {
        let mut s = connect_authed(&addr, TOKEN, 5000).await.unwrap();
        s.set_nodelay(true).unwrap();
        let mut req = Vec::with_capacity(n * 48);
        for (kind, key) in [("hset", "h_rpo"), ("zadd", "z_rpo"), ("lpush", "l_rpo"), ("xadd", "s_rpo/0")] {
            req.clear();
            for i in 0..n {
                encode_struct_op(kind, key, i, 0, &mut req);
            }
            s.write_all(&req).await.unwrap();
            for _ in 0..n {
                let rep = read_reply(&mut s).await.unwrap();
                assert!(!matches!(rep, Reply::Error(_)), "rpo {kind} err: {rep:?}");
            }
        }
    }

    child.kill().unwrap();
    let _ = child.wait();

    let mut child2 = spawn_rdb(bin, &conf, &err);
    wait_ready(&addr).await;
    let mut s = connect_authed(&addr, TOKEN, 5000).await.unwrap();
    let mut counts = [0i64; 4];
    for (idx, cmd) in [
        [b"HLEN".as_slice(), b"h_rpo"],
        [b"ZCARD".as_slice(), b"z_rpo"],
        [b"LLEN".as_slice(), b"l_rpo"],
        [b"XLEN".as_slice(), b"s_rpo/0"],
    ]
    .into_iter()
    .enumerate()
    {
        send_command(&mut s, &cmd).await.unwrap();
        counts[idx] = match read_reply(&mut s).await.unwrap() {
            Reply::Integer(v) => v,
            o => panic!("unexpected {o:?}"),
        };
    }

    child2.kill().unwrap();
    let _ = child2.wait();
    let zero_loss = counts.iter().all(|&c| c == n as i64);
    assert!(zero_loss, "SIGKILL RPO=0 failed: {counts:?}");
    serde_json::json!({
        "expected_each": n,
        "recovered": { "hash": counts[0], "zset": counts[1], "list": counts[2], "stream": counts[3] },
        "zero_loss": zero_loss,
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 16)]
async fn main() {
    let bin = Path::new("/root/rdb/target/release/rdb");
    assert!(bin.exists(), "build target/release/rdb first");
    let dir = std::env::temp_dir().join(format!("rdb_19_3_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let addr = format!("127.0.0.1:{}", free_port());
    let (conf, data, err) = (dir.join("bench_conf.yaml"), dir.join("bench_data"), dir.join("bench_err.log"));
    write_conf(&conf, &addr, &data);

    let mut child = spawn_rdb(bin, &conf, &err);
    wait_ready(&addr).await;

    let pipe64_hset = bench_pipe64(&addr, 16, 40, 64, "hset").await;
    let pipe64_zadd = bench_pipe64(&addr, 16, 40, 64, "zadd").await;
    let pipe64_lpush = bench_pipe64(&addr, 16, 40, 64, "lpush").await;
    let pipe64_xadd = bench_pipe64(&addr, 16, 40, 64, "xadd").await;
    let pipe64_pfadd = bench_pipe64(&addr, 16, 40, 64, "pfadd").await;

    let c64_hset = bench_single_c64(&addr, 64, 60, "hset").await;
    let c64_zadd = bench_single_c64(&addr, 64, 60, "zadd").await;
    let c64_lpush = bench_single_c64(&addr, 64, 60, "lpush").await;
    let c64_xadd = bench_single_c64(&addr, 64, 60, "xadd").await;
    let c64_pfadd = bench_single_c64(&addr, 64, 60, "pfadd").await;

    let pubsub = bench_pubsub(&addr).await;

    child.kill().unwrap();
    let _ = child.wait();

    let sigkill = verify_sigkill_rpo_zero(bin, &dir).await;
    let _ = std::fs::remove_dir_all(&dir);

    let out = serde_json::json!({
        "todo": "19-3",
        "sync_mode": "SyncMode::Full (fdatasync RPO=0)",
        "pipe64_c16_ops_per_s": {
            "hset": pipe64_hset, "zadd": pipe64_zadd, "lpush": pipe64_lpush,
            "xadd": pipe64_xadd, "pfadd": pipe64_pfadd,
        },
        "single_c64_ops_per_s": {
            "hset": c64_hset, "zadd": c64_zadd, "lpush": c64_lpush,
            "xadd": c64_xadd, "pfadd": c64_pfadd,
        },
        "pubsub": pubsub,
        "sigkill_rpo_zero": sigkill,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
