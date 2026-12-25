//! 12-3 Deep Cluster V5 Benchmark (ORkv V5 NativeCluster):
//! 1) Node scale: 1-node Standalone vs HA3 vs HA5 vs HA7
//! 2) Multi-Region scaling (1 / 16 / 64 / 256) + LZ4 wire compression vs raw + FlatLeaseTable
//! 3) WAN RTT latency sensitivity (0 / 5 / 20 / 50 ms via userspace TCP proxy, zero host `tc`)
//! 4) Online ops P99 jitter (split_midpoint / migrate 50MB/s vs unlimited / transfer_leader) & EpochFence.

mod ops_chaos;
mod wan;

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use orkv_core::CF_KV;
use orkv_lsm::{batch_put, new_write_batch, open_lsm, LsmOptions};
use rdb::cluster_port::{
    open_orkv_native_cluster, orkv_cluster_close, orkv_cluster_dispatch_write,
    orkv_cluster_drain_follower, orkv_cluster_read_local, orkv_cluster_route_read,
    orkv_cluster_status, orkv_cluster_v5_telemetry, OrkvClusterConfig, OrkvNativeCluster,
    OrkvPeerSpec, ReadPreference, ReplMode,
};
use serde_json::{json, Value};

pub fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    l.local_addr().expect("local_addr").port()
}

pub fn rss_mib() -> f64 {
    let raw = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                return (kb / 1024.0 * 10.0).round() / 10.0;
            }
        }
    }
    0.0
}

pub fn pct_stats(lats: &[f64], elapsed_s: f64, ops: usize) -> Value {
    if lats.is_empty() {
        return json!({"ops": ops, "ops_per_s": 0.0, "p50_ms": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "p999_ms": 0.0, "max_ms": 0.0});
    }
    let mut s = lats.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let at = |p: f64| -> f64 {
        let idx = ((s.len() as f64 - 1.0) * p).round().clamp(0.0, (s.len() - 1) as f64) as usize;
        (s[idx] * 1000.0).round() / 1000.0
    };
    json!({
        "ops": ops,
        "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0,
        "ops_per_s": ((ops as f64 / elapsed_s.max(1e-9)) * 10.0).round() / 10.0,
        "p50_ms": at(0.50),
        "p95_ms": at(0.95),
        "p99_ms": at(0.99),
        "p999_ms": at(0.999),
        "max_ms": (s[s.len() - 1] * 1000.0).round() / 1000.0,
    })
}

pub fn put_one(c: &OrkvNativeCluster, key: &[u8], val: &[u8]) {
    let mut wb = new_write_batch();
    batch_put(&mut wb, CF_KV, key.to_vec(), Bytes::copy_from_slice(val));
    orkv_cluster_dispatch_write(c, wb, Some(key)).expect("cluster dispatch write");
}

pub fn boot_n_node_v5(
    root: &Path,
    tag: &str,
    n_nodes: usize,
    region_count: u16,
    repl_mode: ReplMode,
    lz4: bool,
    io_limit_mbps: u64,
) -> Vec<Arc<OrkvNativeCluster>> {
    if n_nodes == 1 {
        let dir = root.join(format!("{tag}_n1"));
        let lsm = Arc::new(open_lsm(&dir, LsmOptions::default()).expect("open lsm"));
        let c = open_orkv_native_cluster(
            lsm,
            OrkvClusterConfig {
                node_id: 1,
                repl_mode: ReplMode::LocalBypass,
                region_count: 1,
                flat_lease_enabled: false,
                ..Default::default()
            },
            None,
        )
        .expect("open standalone");
        return vec![c];
    }

    let ports: Vec<u16> = (0..n_nodes).map(|_| free_port()).collect();
    let peers: Vec<OrkvPeerSpec> = ports
        .iter()
        .enumerate()
        .map(|(i, &p)| OrkvPeerSpec {
            node_id: (i + 1) as u64,
            repl_addr: format!("127.0.0.1:{p}"),
            client_addr: format!("127.0.0.1:{p}"),
            is_learner: false,
        })
        .collect();

    let mut ordered: Vec<(u64, Arc<OrkvNativeCluster>)> = Vec::with_capacity(n_nodes);
    for idx in (1..n_nodes).chain(std::iter::once(0)) {
        let nid = (idx + 1) as u64;
        let port = ports[idx];
        let dir = root.join(format!("{tag}_n{nid}"));
        let lsm = Arc::new(open_lsm(&dir, LsmOptions::default()).expect("open lsm"));
        let cfg = OrkvClusterConfig {
            node_id: nid,
            repl_bind: format!("127.0.0.1:{port}"),
            advertise_addr: format!("127.0.0.1:{port}"),
            repl_mode,
            region_peers: peers.clone(),
            initial_leader_id: Some(1),
            lease_ms: 15_000,
            ack_timeout_ms: 5_000,
            region_count,
            repl_compression_lz4: lz4,
            flat_lease_enabled: true,
            transport_lanes_per_peer: 2,
            io_rate_limit_mbps: io_limit_mbps,
            ..Default::default()
        };
        let c = open_orkv_native_cluster(lsm, cfg, None).expect("open v5 node");
        ordered.push((nid, c));
    }
    ordered.sort_by_key(|(id, _)| *id);
    ordered.into_iter().map(|(_, c)| c).collect()
}

fn close_all(nodes: &[Arc<OrkvNativeCluster>]) {
    for n in nodes {
        orkv_cluster_close(n);
    }
}

fn bench_scale_ha1357(root: &Path) -> Value {
    let mut out = serde_json::Map::new();
    let payload = vec![b'V'; 512];
    for &(label, n_nodes, write_n, read_n) in &[
        ("standalone_1n", 1usize, 400usize, 1000usize),
        ("ha3_3n", 3, 400, 1000),
        ("ha5_5n", 5, 300, 1000),
        ("ha7_7n", 7, 250, 1000),
    ] {
        let nodes = boot_n_node_v5(
            root,
            label,
            n_nodes,
            16,
            if n_nodes == 1 { ReplMode::LocalBypass } else { ReplMode::SemiSyncQuorumMem },
            true,
            0,
        );
        let leader = &nodes[0];
        for i in 0..20usize {
            put_one(leader, format!("w/{label}/{i:05}").as_bytes(), &payload);
        }
        let mut wlats = Vec::with_capacity(write_n);
        let t0 = Instant::now();
        for i in 0..write_n {
            let k = format!("k/{label}/{i:05}");
            let s0 = Instant::now();
            put_one(leader, k.as_bytes(), &payload);
            wlats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        let w_st = pct_stats(&wlats, t0.elapsed().as_secs_f64(), write_n);

        for f in nodes.iter().skip(1) {
            let _ = orkv_cluster_drain_follower(f, Duration::from_secs(3));
        }

        let mut rlats = Vec::with_capacity(read_n);
        let r0 = Instant::now();
        for i in 0..read_n {
            let k = format!("k/{label}/{:05}", i % write_n);
            let s0 = Instant::now();
            let v = orkv_cluster_read_local(leader, CF_KV, k.as_bytes(), ReadPreference::Leader)
                .expect("lease read");
            assert!(v.is_some());
            rlats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        let r_st = pct_stats(&rlats, r0.elapsed().as_secs_f64(), read_n);
        let tel = orkv_cluster_v5_telemetry(leader);
        let st = orkv_cluster_status(leader);
        out.insert(
            label.to_string(),
            json!({
                "nodes": n_nodes,
                "repl_mode": st.repl_mode.as_str(),
                "region_count": st.region_count,
                "flat_lease_enabled": tel.flat_lease_enabled,
                "lease_clock_mode": tel.lease_clock_mode,
                "transport_lanes": tel.transport_lanes,
                "write": w_st,
                "lease_read": r_st,
                "proc_rss_mib": rss_mib(),
            }),
        );
        close_all(&nodes);
    }
    Value::Object(out)
}

fn bench_multiregion_and_lz4(root: &Path) -> Value {
    let mut out = serde_json::Map::new();
    let mut payload = Vec::with_capacity(2048);
    for j in 0..32 {
        payload.extend_from_slice(
            format!("{{\"field_{j:02}\":\"orkv_v5_multiregion_replicated_value_0000\"}},").as_bytes(),
        );
    }

    for &(label, regions, lz4) in &[
        ("regions_1_lz4", 1u16, true),
        ("regions_16_lz4", 16, true),
        ("regions_64_lz4", 64, true),
        ("regions_256_lz4", 256, true),
        ("regions_64_raw_no_lz4", 64, false),
    ] {
        let nodes = boot_n_node_v5(root, label, 3, regions, ReplMode::SemiSyncQuorumMem, lz4, 0);
        let leader = &nodes[0];
        let write_n = 300usize;
        let mut wlats = Vec::with_capacity(write_n);
        let mut distinct_regions = std::collections::BTreeSet::new();
        let t0 = Instant::now();
        for i in 0..write_n {
            let mut key = vec![(i % 256) as u8, ((i / 256) % 256) as u8];
            key.extend_from_slice(format!("/mr/{i:05}").as_bytes());
            if let Ok(rt) = orkv_cluster_route_read(leader, &key, ReadPreference::Leader) {
                distinct_regions.insert(rt.region_id);
            }
            let s0 = Instant::now();
            put_one(leader, &key, &payload);
            wlats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        let w_st = pct_stats(&wlats, t0.elapsed().as_secs_f64(), write_n);

        let mut rlats = Vec::with_capacity(1000);
        let r0 = Instant::now();
        for i in 0..1000usize {
            let idx = i % write_n;
            let mut key = vec![(idx % 256) as u8, ((idx / 256) % 256) as u8];
            key.extend_from_slice(format!("/mr/{idx:05}").as_bytes());
            let s0 = Instant::now();
            let v = orkv_cluster_read_local(leader, CF_KV, &key, ReadPreference::Leader).expect("read");
            assert!(v.is_some());
            rlats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        let r_st = pct_stats(&rlats, r0.elapsed().as_secs_f64(), 1000);
        let tel = orkv_cluster_v5_telemetry(leader);
        let wire_savings_pct = if tel.repl_raw_bytes > 0 {
            let saved = 1.0 - (tel.repl_wire_bytes as f64 / tel.repl_raw_bytes as f64);
            (saved * 10000.0).round() / 100.0
        } else {
            0.0
        };
        out.insert(
            label.to_string(),
            json!({
                "configured_regions": regions,
                "registered_regions": tel.registered_regions,
                "active_routed_regions": distinct_regions.len(),
                "lz4_enabled": tel.lz4_enabled,
                "flat_lease_enabled": tel.flat_lease_enabled,
                "lease_clock_mode": tel.lease_clock_mode,
                "transport_lanes": tel.transport_lanes,
                "frames_sent": tel.frames_sent,
                "repl_raw_bytes": tel.repl_raw_bytes,
                "repl_wire_bytes": tel.repl_wire_bytes,
                "wire_savings_pct": wire_savings_pct,
                "write": w_st,
                "lease_read": r_st,
            }),
        );
        close_all(&nodes);
    }
    Value::Object(out)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let out_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/12-3-rust-v5.json".to_string());
    let root = std::env::temp_dir().join(format!("rdb-deep-v5-rs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");

    eprintln!("[12-3 rs] 1/4: HA1 / HA3 / HA5 / HA7 scale...");
    let scale = bench_scale_ha1357(&root);
    eprintln!("[12-3 rs] 2/4: Multi-Region (1/16/64/256) + LZ4 vs raw...");
    let multiregion = bench_multiregion_and_lz4(&root);
    eprintln!("[12-3 rs] 3/4: WAN RTT (0/5/20/50ms) matrix...");
    let wan_res = wan::bench_wan_rtt_matrix(&root).await;
    eprintln!("[12-3 rs] 4/4: Online ops P99 jitter + EpochFence brain-split...");
    let ops_res = ops_chaos::bench_online_ops_and_brainsplit(&root);

    let report = json!({
        "scale_ha1357": scale,
        "multiregion_and_lz4": multiregion,
        "wan_rtt_matrix": wan_res,
        "online_ops_and_brainsplit": ops_res,
    });
    std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).expect("write json");
    let _ = std::fs::remove_dir_all(&root);
    eprintln!("[12-3 rs] DONE -> {out_path}");
}
