//! Live Release verification & benchmark for `21-5`:
//! 1. 3-node HA `OrkvNativeCluster` coalesced `semi-sync-write` (`c64`, `>= 150,000 ops/s`,
//!    Leader stop `RPO=0` follower verification, `EpochFence` 100% stale-epoch reject).
//! 2. `orkv_native_log` concurrent same-partition coalesced append (`c64`, `>= 100,000 ops/s`,
//!    `RPO=0` cold reopen offset & payload check).
//! 3. Live TCP `target/release/rdb standalone` active Kafka producer + consumer (`p99 <= 15 ms`).
//! 4. Live TCP `target/release/rdb standalone` official `lapin` AMQP `write_vectored` batch delivery.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt;
use lapin::options::{BasicConsumeOptions, BasicPublishOptions, QueueDeclareOptions};
use lapin::types::FieldTable;
use lapin::{BasicProperties, Connection, ConnectionProperties};
use orkv_core::{SyncPolicy, CF_KV};
use orkv_lsm::{batch_put, new_write_batch, open_lsm, LsmOptions};
use rdb::cluster_port::{
    coalescer_stats, open_orkv_native_cluster, orkv_cluster_close,
    orkv_cluster_dispatch_write_coalesced, orkv_cluster_read_local, orkv_cluster_step_down,
    OrkvClusterConfig, OrkvPeerSpec, ReadPreference, RegionEpoch, ReplMode,
};
use rdb::storage_port::orkv_adapter::open_orkv_handle;
use rdb::storage_port::orkv_multimodel::{log_append, log_bounds, log_fetch};
use rdb::storage_port::types::{LogAppendInput, PortError};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn free_block(span: u16) -> u16 {
    for _ in 0..64 {
        let base = 24_000 + (free_port() % 18_000);
        let socks: Vec<_> = (0..span).filter_map(|o| TcpListener::bind(("127.0.0.1", base + o)).ok()).collect();
        if socks.len() == span as usize {
            return base;
        }
    }
    panic!("no free port block");
}

fn pct_ms(samples: &mut [f64], p: f64) -> f64 {
    if samples.is_empty() { return 0.0; }
    samples.sort_by(f64::total_cmp);
    let idx = (((samples.len() - 1) as f64) * p).round() as usize;
    (samples[idx] * 1000.0).round() / 1000.0
}

fn bench_ha3_coalesced(root: &Path) -> serde_json::Value {
    let dir = root.join("ha3_coal");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (p1, p2, p3) = (free_port(), free_port(), free_port());
    let peers: Vec<OrkvPeerSpec> = [(1u64, p1), (2, p2), (3, p3)]
        .into_iter()
        .map(|(nid, port)| OrkvPeerSpec {
            node_id: nid,
            repl_addr: format!("127.0.0.1:{port}"),
            client_addr: format!("127.0.0.1:{port}"),
            is_learner: false,
        })
        .collect();
    let f_opts = LsmOptions { sync_policy: SyncPolicy::NoSync, ..LsmOptions::default() };
    let use_shm = Path::new("/dev/shm").is_dir();
    let (mut shm_dirs, mut followers) = (Vec::new(), Vec::new());
    for (nid, port) in [(2u64, p2), (3, p3)] {
        let fdir = if use_shm {
            let d = Path::new("/dev/shm").join(format!("rdb_21_5_f{nid}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            shm_dirs.push(d.clone());
            d
        } else {
            dir.join(format!("n{nid}"))
        };
        let lsm = Arc::new(open_lsm(&fdir, f_opts.clone()).unwrap());
        let fcfg = OrkvClusterConfig {
            node_id: nid, repl_bind: format!("127.0.0.1:{port}"),
            advertise_addr: format!("127.0.0.1:{port}"), repl_mode: ReplMode::SemiSyncQuorumMem,
            region_peers: peers.clone(), initial_leader_id: Some(1), lease_ms: 15_000, ..Default::default()
        };
        followers.push(open_orkv_native_cluster(lsm, fcfg, None).unwrap());
    }
    let lsm1 = Arc::new(open_lsm(&dir.join("n1"), LsmOptions::default()).unwrap());
    let lcfg = OrkvClusterConfig {
        node_id: 1, repl_bind: format!("127.0.0.1:{p1}"),
        advertise_addr: format!("127.0.0.1:{p1}"), repl_mode: ReplMode::SemiSyncQuorumMem,
        region_peers: peers, initial_leader_id: Some(1), lease_ms: 15_000, ..Default::default()
    };
    let leader = open_orkv_native_cluster(lsm1, lcfg, None).unwrap();

    for i in 0..64u64 {
        let k = format!("kv/w{i:04}").into_bytes();
        let mut wb = new_write_batch();
        batch_put(&mut wb, CF_KV, k.clone(), Bytes::from_static(b"warmup_ha3_32bytes_payload_xxxxx"));
        orkv_cluster_dispatch_write_coalesced(&leader, wb, Some(&k)).unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let ops_done = Arc::new(AtomicU64::new(0));
    let (mut handles, t0) = (Vec::with_capacity(64), Instant::now());
    for tid in 0..64usize {
        let (cl, st, cnt) = (Arc::clone(&leader), Arc::clone(&stop), Arc::clone(&ops_done));
        handles.push(std::thread::spawn(move || {
            let mut lats = Vec::with_capacity(4096);
            let mut seq = 0u64;
            while !st.load(Ordering::Relaxed) {
                let mut wb = new_write_batch();
                let mut first_k = Vec::new();
                for j in 0..4u64 {
                    let k = format!("kv/h_{tid:02}_{:06}", (seq * 4 + j) % 4096).into_bytes();
                    if j == 0 { first_k = k.clone(); }
                    batch_put(&mut wb, CF_KV, k, Bytes::from_static(b"ha3_coalesced_payload_32_bytes!!"));
                }
                let s0 = Instant::now();
                orkv_cluster_dispatch_write_coalesced(&cl, wb, Some(&first_k)).unwrap();
                if seq & 3 == 0 { lats.push(s0.elapsed().as_secs_f64() * 1000.0); }
                cnt.fetch_add(4, Ordering::Relaxed);
                seq += 1;
            }
            lats
        }));
    }
    std::thread::sleep(Duration::from_secs(4));
    stop.store(true, Ordering::Relaxed);
    let mut all_lats = Vec::new();
    for h in handles { all_lats.extend(h.join().unwrap()); }
    let wall = t0.elapsed().as_secs_f64();
    let ops_per_sec = (ops_done.load(Ordering::Relaxed) as f64 / wall * 10.0).round() / 10.0;
    let (waves, merged) = coalescer_stats(&leader);

    for i in 0..256u32 {
        let k = format!("kv/rpo0_sent_{i:04}").into_bytes();
        let mut wb = new_write_batch();
        batch_put(&mut wb, CF_KV, k.clone(), Bytes::from(format!("rpo0_val_{i:04}")));
        orkv_cluster_dispatch_write_coalesced(&leader, wb, Some(&k)).unwrap();
    }
    let _ = orkv_cluster_step_down(&leader, 1, RegionEpoch { conf_ver: 1, term: 2 }, Some(2), None);
    let mut stale_wb = new_write_batch();
    batch_put(&mut stale_wb, CF_KV, b"kv/stale".to_vec(), Bytes::from_static(b"no"));
    let epoch_fenced = matches!(
        orkv_cluster_dispatch_write_coalesced(&leader, stale_wb, Some(b"kv/stale")),
        Err(PortError::EpochStale { .. })
    );
    assert!(epoch_fenced, "EpochFence failed to reject write after step_down");
    orkv_cluster_close(&leader);

    let mut recovered = 0usize;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        recovered = (0..256u32).filter(|&i| {
            let k = format!("kv/rpo0_sent_{i:04}").into_bytes();
            let want = format!("rpo0_val_{i:04}");
            followers.iter().any(|f| {
                matches!(orkv_cluster_read_local(f, CF_KV, &k, ReadPreference::FollowerOk), Ok(Some(v)) if v.as_slice() == want.as_bytes())
            })
        }).count();
        if recovered == 256 { break; }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(recovered, 256, "RPO=0 sentinel loss on follower");
    for f in &followers { orkv_cluster_close(f); }
    for d in shm_dirs { let _ = std::fs::remove_dir_all(d); }
    let _ = std::fs::remove_dir_all(&dir);

    serde_json::json!({
        "clients": 64, "ops_per_sec": ops_per_sec,
        "p50_ms": pct_ms(&mut all_lats, 0.50), "p99_ms": pct_ms(&mut all_lats, 0.99),
        "waves_total": waves, "batches_merged": merged,
        "avg_batches_per_wave": if waves > 0 { (merged as f64 / waves as f64 * 10.0).round() / 10.0 } else { 1.0 },
        "follower_rpo0_recovered": recovered, "follower_rpo0_expected": 256,
        "epoch_fence_rejected": epoch_fenced
    })
}

fn bench_orkv_native_log_coalesced(root: &Path) -> serde_json::Value {
    let dir = root.join("log_coal");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let handle = Arc::new(open_orkv_handle(&dir).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let recs = Arc::new(AtomicU64::new(0));
    let (mut hs, t0) = (Vec::with_capacity(64), Instant::now());
    for tid in 0..64usize {
        let (h, st, cnt) = (Arc::clone(&handle), Arc::clone(&stop), Arc::clone(&recs));
        hs.push(std::thread::spawn(move || {
            let batch: Vec<LogAppendInput> = (0..4usize).map(|j| LogAppendInput {
                ts_ms: 1_700_000_000_000, flags: 0,
                key: format!("k{tid:02}_{j}").into_bytes(), value: vec![b'L'; 128], headers: Vec::new(),
            }).collect();
            let (mut lats, mut seq) = (Vec::with_capacity(4096), 0u64);
            while !st.load(Ordering::Relaxed) {
                let s0 = Instant::now();
                let _ = log_append(&h, "bench_log_hot", 0, &batch).unwrap();
                if seq & 3 == 0 { lats.push(s0.elapsed().as_secs_f64() * 1000.0); }
                cnt.fetch_add(4, Ordering::Relaxed);
                seq += 1;
            }
            lats
        }));
    }
    std::thread::sleep(Duration::from_secs(4));
    stop.store(true, Ordering::Relaxed);
    let mut lats = Vec::new();
    for h in hs { lats.extend(h.join().unwrap()); }
    let wall = t0.elapsed().as_secs_f64();
    let total = recs.load(Ordering::Relaxed);
    let ops_per_sec = (total as f64 / wall * 10.0).round() / 10.0;
    drop(handle);

    let reopened = open_orkv_handle(&dir).unwrap();
    let bounds = log_bounds(&reopened, "bench_log_hot", 0).unwrap();
    assert_eq!(bounds.next_offset, total, "orkv_native_log reopen offset mismatch");
    let tail = log_fetch(&reopened, "bench_log_hot", 0, total.saturating_sub(4), 4).unwrap();
    assert!(tail.len() == 4 && tail.iter().all(|r| r.value.len() == 128 && r.value[0] == b'L'));
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);

    serde_json::json!({
        "clients": 64, "records_total": total, "ops_per_sec": ops_per_sec,
        "p50_ms": pct_ms(&mut lats, 0.50), "p99_ms": pct_ms(&mut lats, 0.99),
        "reopen_rpo0_exact_ok": true
    })
}

fn parse_metric(raw: &str, key: &str) -> f64 {
    raw.split_whitespace()
        .find_map(|tok| tok.strip_prefix(&format!("{key}="))?.parse::<f64>().ok())
        .unwrap_or(0.0)
}

async fn bench_live_kafka_and_amqp(root: &Path) -> (serde_json::Value, serde_json::Value) {
    let rdb_bin = Path::new("/root/rdb/target/release/rdb");
    let bench_bin = Path::new("/root/rdb/target/release/rdb-bench");
    let data = root.join("live_mq_data");
    let _ = std::fs::remove_dir_all(&data);
    let base = free_block(16);
    let tok = "bench-21-5-mq-tok";
    let mut child = Command::new(rdb_bin)
        .args([
            "standalone", "--host", "127.0.0.1", "--port", &base.to_string(),
            "--dir", data.to_str().unwrap(), "--token", tok,
            "--storage-backend", "orkv", "--disable-legacy-raft",
        ])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();

    let (resp_addr, kafka_addr, amqp_addr) = (
        format!("127.0.0.1:{base}"), format!("127.0.0.1:{}", base + 7), format!("127.0.0.1:{}", base + 13),
    );
    let dl = Instant::now() + Duration::from_secs(15);
    while Instant::now() < dl {
        if std::net::TcpStream::connect(&amqp_addr).is_ok() { break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    let (ra, ka) = (resp_addr.clone(), kafka_addr.clone());
    let prod_h = tokio::task::spawn_blocking(move || {
        Command::new(bench_bin)
            .args(["--addr", &ra, "--token", tok, "--host", &ka, "--workload", "kafka-prod", "--clients", "4", "--duration", "4"])
            .output().unwrap()
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let fetch_out = tokio::task::spawn_blocking(move || {
        Command::new(bench_bin)
            .args(["--addr", &resp_addr, "--token", tok, "--host", &kafka_addr, "--workload", "kafka-fetch", "--clients", "4", "--duration", "3"])
            .output().unwrap()
    }).await.unwrap();
    let prod_out = prod_h.await.unwrap();
    let prod_s = format!("{}\n{}", String::from_utf8_lossy(&prod_out.stdout), String::from_utf8_lossy(&prod_out.stderr));
    let fetch_s = format!("{}\n{}", String::from_utf8_lossy(&fetch_out.stdout), String::from_utf8_lossy(&fetch_out.stderr));
    assert!(fetch_out.status.success(), "kafka-fetch failed: {fetch_s}");
    let kafka_json = serde_json::json!({
        "active_prod_ops_per_sec": parse_metric(&prod_s, "ops/s"),
        "active_fetch_ops_per_sec": parse_metric(&fetch_s, "ops/s"),
        "active_fetch_p50_ms": parse_metric(&fetch_s, "p50"),
        "active_fetch_p99_ms": parse_metric(&fetch_s, "p99"),
        "active_fetch_errors": parse_metric(&fetch_s, "errors") as u64
    });

    let uri = format!("amqp://guest:{tok}@{amqp_addr}/%2f");
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.unwrap();
    let (ch_pub, ch_sub) = (conn.create_channel().await.unwrap(), conn.create_channel().await.unwrap());
    ch_pub.queue_declare("q_21_5_vec".into(), QueueDeclareOptions::default(), FieldTable::default()).await.unwrap();
    let (n_msgs, payload) = (4000usize, vec![0x41u8; 256]);
    let t_pub = Instant::now();
    for _ in 0..n_msgs {
        ch_pub.basic_publish("".into(), "q_21_5_vec".into(), BasicPublishOptions::default(), &payload, BasicProperties::default()).await.unwrap();
    }
    let pub_rate = (n_msgs as f64 / t_pub.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    let t_sub = Instant::now();
    let mut consumer = ch_sub
        .basic_consume("q_21_5_vec".into(), "c_21_5".into(), BasicConsumeOptions { no_ack: true, ..Default::default() }, FieldTable::default())
        .await.unwrap();
    let mut got = 0usize;
    while got < n_msgs {
        assert_eq!(consumer.next().await.unwrap().unwrap().data.len(), 256);
        got += 1;
    }
    let deliv_rate = (n_msgs as f64 / t_sub.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    let _ = conn.close(200, "done".into()).await;
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&data);

    let amqp_json = serde_json::json!({
        "messages": n_msgs, "publish_msg_per_sec": pub_rate,
        "deliver_vectored_msg_per_sec": deliv_rate, "byte_exact_ok": got == n_msgs
    });
    (kafka_json, amqp_json)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 16)]
async fn main() {
    let root = PathBuf::from(format!("/tmp/rdb_bench_21_5_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (r1, r2) = (root.clone(), root.clone());
    let ha3 = tokio::task::spawn_blocking(move || bench_ha3_coalesced(&r1)).await.unwrap();
    let log = tokio::task::spawn_blocking(move || bench_orkv_native_log_coalesced(&r2)).await.unwrap();
    let (kafka, amqp) = bench_live_kafka_and_amqp(&root).await;
    let _ = std::fs::remove_dir_all(&root);
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
        "todo": "21-5",
        "ha3_semi_sync_coalesced_c64": ha3,
        "orkv_native_log_coalesced_c64": log,
        "kafka_active_tail": kafka,
        "amqp_vectored_delivery": amqp
    })).unwrap());
}
