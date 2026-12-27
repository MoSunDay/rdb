//! Coalesced 3-replica wave append, crash tail-hydration RPO=0 & 20x+ throughput tests (`24-1`).

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use futures::future::join_all;
use tempfile::TempDir;

use crate::amqp::broker_store::StoredMessage;
use crate::amqp::codec::BasicProperties;
use crate::amqp::extent_queue::{
    amqp_extent_consume_unacked, amqp_extent_publish_coalesced, open_amqp_extent_queue,
};
use crate::extent::local_store::open_local_extent_store;
use crate::extent::meta_plane::{list_kafka_segments, open_meta_plane, put_kafka_segment, ExtentMetaPlane};
use crate::extent::placement::{new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo};
use crate::extent::repl_client::{new_replicated_extent_cluster, ReplicatedExtentCluster};
use crate::extent::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use crate::extent::types::{ExtentConfig, SyncMode};
use crate::kafka::extent_log::{
    kafka_extent_fetch, kafka_extent_produce_coalesced, kafka_extent_takeover_leader,
    open_kafka_extent_partition,
};
use crate::kafka::record::{build_batch, parse_batch, BatchRecord};
use crate::storage_port::{self, keyspace::CF_KV, orkv_adapter::open_orkv_handle, StoragePort};

struct Rig3 {
    dirs: Vec<TempDir>,
    servers: Vec<ExtentServerHandle>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    port: Arc<StoragePort>,
}

async fn boot_3node() -> Rig3 {
    let mut dirs = Vec::new();
    let mut servers = Vec::new();
    let mut clusters = Vec::new();
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        pool_lanes: 4,
        io_timeout_ms: 10_000,
        ..ExtentConfig::default()
    };
    for nid in 1..=3u64 {
        let d = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(d.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: nid,
            addr: srv.local_addr.to_string(),
            rack: format!("rack-{nid}"),
            free_bytes: 200 << 30,
            total_bytes: 400 << 30,
            healthy: true,
            last_heartbeat_ms: 1,
        });
        clusters.push(new_replicated_extent_cluster(nid, st, cfg.clone()));
        servers.push(srv);
        dirs.push(d);
    }
    let mdir = tempfile::tempdir().unwrap();
    let h = open_orkv_handle(&mdir.path().join("meta")).unwrap();
    let port = Arc::new(StoragePort::Orkv(h));
    let meta = open_meta_plane(Arc::clone(&port)).unwrap();
    dirs.push(mdir);
    Rig3 { dirs, servers, clusters, meta, registry, port }
}

fn ext_dir_bytes(p: &Path) -> u64 {
    std::fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .sum()
        })
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_32_kafka_and_amqp_coalesced_waves_survive_stale_meta_crash_rpo_zero() {
    let rig = boot_3node().await;
    let part = open_kafka_extent_partition(
        "waves", 0, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 64 * 1024 * 1024,
    )
    .unwrap();

    // Launch 32 concurrent Kafka tasks x 4 batches = 128 batches (each 4 KiB) coalesced into waves!
    let mut futs = Vec::new();
    for worker in 0..32u8 {
        let p = Arc::clone(&part);
        futs.push(tokio::spawn(async move {
            let mut offs = Vec::new();
            for seq in 0..4u8 {
                let payload = vec![worker.wrapping_mul(7).wrapping_add(seq); 4096];
                let raw = build_batch(0, 1_700_000_000_000 + i64::from(seq), &[
                    BatchRecord { key: Some(&[worker]), value: Some(&payload), timestamp_delta: 0, headers: vec![] },
                ]);
                let r = kafka_extent_produce_coalesced(&p, &raw).await.unwrap();
                offs.push(r.base_offset);
            }
            offs
        }));
    }
    let mut all_offs: Vec<i64> = join_all(futs).await.into_iter().flat_map(|r| r.unwrap()).collect();
    all_offs.sort_unstable();
    let expected: Vec<i64> = (0..128i64).collect();
    assert_eq!(all_offs, expected, "every coalesced batch must get a unique contiguous offset");

    // Simulate crash right AFTER .ext fdatasync and BEFORE wave-end LogSegmentMeta checkpoint
    // by rewinding persisted Meta end_offset to 0, then promoting Node 2 as leader!
    let mut segs = list_kafka_segments(&rig.meta, "waves", 0).unwrap();
    assert_eq!(segs.len(), 1);
    segs[0].end_offset = 0;
    put_kafka_segment(&rig.meta, "waves", 0, &segs[0]).unwrap();

    let part_n2 = open_kafka_extent_partition(
        "waves", 0, Arc::clone(&rig.clusters[1]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 2, 64 * 1024 * 1024,
    )
    .unwrap();
    let recovered_hwm = kafka_extent_takeover_leader(&part_n2, 2).await.unwrap();
    assert_eq!(recovered_hwm, 128, "tail hydration must recover 100% of fdatasynced batches (RPO=0)");
    let fetched = kafka_extent_fetch(&part_n2, 0, 2 * 1024 * 1024).await;
    assert_eq!(fetched.batches.len(), 128);
    assert_eq!(parse_batch(&fetched.batches[127]).unwrap().base_offset, 127);

    // Also verify 16 concurrent AMQP coalesced persistent publishes!
    let q = open_amqp_extent_queue(
        "/", "coal", Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 64 * 1024 * 1024,
    )
    .await
    .unwrap();
    let afuts: Vec<_> = (0..16u8)
        .map(|i| {
            let qc = Arc::clone(&q);
            tokio::spawn(async move {
                let m = StoredMessage {
                    log_offset: None,
                    exchange: "ex".into(),
                    routing_key: "rk".into(),
                    props: BasicProperties { delivery_mode: Some(2), ..BasicProperties::default() },
                    body: vec![i + 1; 2048],
                    redelivered: false,
                    enqueued_ms: 1_700_000_000_000 + u64::from(i),
                    expires_ms: None,
                };
                amqp_extent_publish_coalesced(&qc, &m).await.unwrap()
            })
        })
        .collect();
    let mut aoffs: Vec<u64> = join_all(afuts).await.into_iter().map(|r| r.unwrap()).collect();
    aoffs.sort_unstable();
    assert_eq!(aoffs, (0..16u64).collect::<Vec<_>>());
    assert_eq!(amqp_extent_consume_unacked(&q, 32, 1024 * 1024).await.unwrap().len(), 16);

    for s in rig.servers { stop_extent_server(&s); }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn measure_kafka_3node_coalesced_rpo_zero_throughput() {
    let rig = boot_3node().await;
    let part = open_kafka_extent_partition(
        "perf", 0, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 256 * 1024 * 1024,
    )
    .unwrap();

    let rec_payload = vec![0x5Au8; 64 * 1024];
    let raw_batch = Arc::new(build_batch(0, 1_700_000_000_000, &[
        BatchRecord { key: Some(b"k"), value: Some(&rec_payload), timestamp_delta: 0, headers: vec![] },
    ]));
    let batch_bytes = raw_batch.len();

    // Warmup 1 batch so TCP pool connect + segment file open are excluded from steady-state throughput.
    let _ = kafka_extent_produce_coalesced(&part, &raw_batch).await.unwrap();

    // 32 concurrent producers x 32 batches = 1,024 batches (~64 MiB logical, 192 MiB across 3 replicas, RPO=0!)
    let workers = 32usize;
    let per_worker = 32usize;
    let t0 = Instant::now();
    let futs: Vec<_> = (0..workers)
        .map(|_| {
            let p = Arc::clone(&part);
            let b = Arc::clone(&raw_batch);
            tokio::spawn(async move {
                for _ in 0..per_worker {
                    let r = kafka_extent_produce_coalesced(&p, &b).await.unwrap();
                    assert!(!r.duplicate);
                }
            })
        })
        .collect();
    for res in join_all(futs).await {
        res.unwrap();
    }
    let elapsed_s = t0.elapsed().as_secs_f64();
    let logical_bytes = (workers * per_worker * batch_bytes) as u64;
    let total_written_logical = ((workers * per_worker + 1) * batch_bytes) as u64;
    let mb_s = (logical_bytes as f64 / (1024.0 * 1024.0)) / elapsed_s;
    let disk_n1 = ext_dir_bytes(rig.dirs[0].path());
    let write_amp = disk_n1 as f64 / total_written_logical as f64;
    let (waves_committed, items_committed) = part.coalescer.stats();
    let avg_wave_items = items_committed as f64 / waves_committed.max(1) as f64;
    let kv_leak = storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).unwrap().len();
    assert!(write_amp <= 1.05, "write_amp={write_amp}");
    assert_eq!(kv_leak, 0);

    if let Ok(path) = std::env::var("RDB_24_1_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "24-1",
            "baseline_22_5_kafka_3rep_mb_s": 14.8,
            "coalesced_c32_kafka_3rep_rpo0_mb_s": (mb_s * 10.0).round() / 10.0,
            "speedup_vs_22_5": ((mb_s / 14.8) * 10.0).round() / 10.0,
            "waves_committed": waves_committed,
            "avg_wave_items": (avg_wave_items * 10.0).round() / 10.0,
            "logical_bytes": logical_bytes,
            "disk_node1_bytes": disk_n1,
            "disk_write_amp": (write_amp * 10000.0).round() / 10000.0,
            "cf_kv_payload_leak_keys": kv_leak,
            "sync_mode": "Full (fdatasync RPO=0 across all 3 replicas)",
            "gates": {
                "mb_s_ge_300": mb_s >= 300.0,
                "speedup_ge_20x": mb_s / 14.8 >= 20.0,
                "write_amp_le_1_05": write_amp <= 1.05,
                "cf_kv_zero_leak": kv_leak == 0
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }
    for s in rig.servers { stop_extent_server(&s); }
}
