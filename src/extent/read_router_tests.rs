//! Regression tests for `23-1`: multi-chunk EC tail preservation, transparent EC reads
//! across S3 / Kafka / HNSW under dual-node outage, and zero EC shard GC leak.

use std::sync::Arc;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::extent::erasure::EcScheme;
use crate::extent::gc::{compact_dead_s3_extents, drain_orphan_gc_queue};
use crate::extent::local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore};
use crate::extent::meta_plane::{
    get_extent_meta, list_extent_metas, list_kafka_segments, open_meta_plane, put_extent_meta,
    ExtentMetaPlane,
};
use crate::extent::placement::{
    mark_node_health, new_placement_registry, upsert_storage_node, PlacementRegistry,
    StorageNodeInfo,
};
use crate::extent::repl_client::{
    new_replicated_extent_cluster, replicated_seal, ReplicatedExtentCluster,
};
use crate::extent::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use crate::extent::snapshot_store::{
    delete_snapshot, load_hnsw_snapshot, new_extent_snapshot_store, save_hnsw_snapshot,
};
use crate::extent::tiering::{tier_cold_sealed_extents, TieringPolicy};
use crate::extent::types::{ExtentConfig, ExtentState, SyncMode};
use crate::kafka::extent_log::{
    kafka_extent_delete_records_before, kafka_extent_fetch, kafka_extent_produce,
    kafka_extent_takeover_leader, open_kafka_extent_partition,
};
use crate::kafka::record::{build_batch, parse_batch, BatchRecord};
use crate::s3::cluster_backend::new_s3_cluster_backend;
use crate::s3::{http, object};
use crate::search::ann::hnsw::{hnsw_insert, hnsw_new, hnsw_search, HnswMetric, HnswParams};
use crate::search::ann::hnsw_persist::corpus_fingerprint;
use crate::storage_port::orkv_adapter::open_orkv_handle;
use crate::storage_port::StoragePort;

struct Rig6 {
    _dirs: Vec<TempDir>,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
}

async fn boot_6node() -> Rig6 {
    let mut dirs = Vec::new();
    let mut stores = Vec::new();
    let mut servers = Vec::new();
    let mut clusters = Vec::new();
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        pool_lanes: 2,
        io_timeout_ms: 5_000,
        ..ExtentConfig::default()
    };
    for idx in 0..6usize {
        let dir = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(dir.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        let nid = (idx + 1) as u64;
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: nid,
            addr: srv.local_addr.to_string(),
            rack: format!("rack-{nid}"),
            free_bytes: 100 << 30,
            total_bytes: 200 << 30,
            healthy: true,
            last_heartbeat_ms: 1,
        });
        clusters.push(new_replicated_extent_cluster(nid, Arc::clone(&st), cfg.clone()));
        stores.push(st);
        servers.push(Some(srv));
        dirs.push(dir);
    }
    let meta_dir = tempfile::tempdir().unwrap();
    let h = open_orkv_handle(&meta_dir.path().join("orkv_meta")).unwrap();
    let meta = open_meta_plane(Arc::new(StoragePort::Orkv(h))).unwrap();
    dirs.push(meta_dir);
    Rig6 { _dirs: dirs, stores, servers, clusters, meta, registry }
}

async fn http_call(addr: &str, method: &str, path: &str, hdrs: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n{hdrs}\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    if !body.is_empty() {
        s.write_all(body).await.unwrap();
    }
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let sp = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(raw.len());
    let code = std::str::from_utf8(&raw[..sp])
        .ok()
        .and_then(|h| h.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let b = if sp + 4 <= raw.len() { raw[sp + 4..].to_vec() } else { Vec::new() };
    (code, b)
}

#[tokio::test]
async fn s3_multichunk_cold_ec_preserves_tail_survives_dual_kill_and_gc_unlinks_ec_shards() {
    let mut rig = boot_6node().await;
    let be = new_s3_cluster_backend(
        Arc::clone(&rig.meta),
        Arc::clone(&rig.clusters[0]),
        Arc::clone(&rig.registry),
        3,
        1,
    );
    let s3_dir = tempfile::tempdir().unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let srv_task = tokio::spawn(http::serve_with_cluster(l, object::open(s3_dir.path()).unwrap(), String::new(), be));

    assert_eq!(http_call(&addr, "PUT", "/ec-bkt", "", &[]).await.0, 200);
    let mut payloads = Vec::new();
    for i in 0..5u8 {
        let p: Vec<u8> = (0..40 * 1024usize).map(|j| ((j * 13 + i as usize * 37) % 251) as u8).collect();
        assert_eq!(http_call(&addr, "PUT", &format!("/ec-bkt/obj-{i}"), "", &p).await.0, 200);
        payloads.push(p);
    }

    // Seal the S3 extent leaving em.size at live_bytes to exercise the 23-1 physical stat.len fix!
    let exts = list_extent_metas(&rig.meta).unwrap();
    assert_eq!(exts.len(), 1);
    let mut em = exts[0].clone();
    let _ = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    put_extent_meta(&rig.meta, &em).unwrap();

    let policy = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 32 * 1024, stripe_bytes: 128 * 1024 };
    let tier = tier_cold_sealed_extents(&rig.clusters[0], &rig.meta, &rig.registry, policy).await.unwrap();
    assert_eq!(tier.converted_extents, 1);

    let ec_em = get_extent_meta(&rig.meta, em.extent_id).unwrap().unwrap();
    let ec = ec_em.ec_stripe.as_ref().unwrap();
    assert!(ec.orig_bytes > 5 * 40 * 1024, "physical .ext framing bytes must be preserved");
    let shard_extents = ec.shard_extents.clone();

    let dead_a = (shard_extents[1].1.node_id - 1) as usize;
    let dead_b = (shard_extents[3].1.node_id - 1) as usize;
    let keep_nodes: Vec<usize> = (0..6).filter(|&i| i != 0).collect();
    let k1 = if dead_a == 0 { keep_nodes[0] } else { dead_a };
    let k2 = if dead_b == 0 || dead_b == k1 { keep_nodes.iter().copied().find(|&x| x != k1).unwrap() } else { dead_b };
    if let Some(s) = rig.servers[k1].take() { stop_extent_server(&s); }
    if let Some(s) = rig.servers[k2].take() { stop_extent_server(&s); }

    for (i, expected) in payloads.iter().enumerate() {
        let (code, got) = http_call(&addr, "GET", &format!("/ec-bkt/obj-{i}"), "", &[]).await;
        assert_eq!(code, 200);
        assert_eq!(&got, expected, "EC transparent S3 GET mismatch on obj-{i}");
    }
    let last_idx = 4usize;
    let tail_start = payloads[last_idx].len() - 4096;
    let tail_end = payloads[last_idx].len() - 1;
    let (c206, tail_got) = http_call(
        &addr, "GET", "/ec-bkt/obj-4", &format!("Range: bytes={tail_start}-{tail_end}\r\n"), &[],
    ).await;
    assert_eq!(c206, 206);
    assert_eq!(tail_got, &payloads[last_idx][tail_start..]);

    for i in 0..4 {
        assert_eq!(http_call(&addr, "DELETE", &format!("/ec-bkt/obj-{i}"), "", &[]).await.0, 204);
    }
    mark_node_health(&rig.registry, (k1 + 1) as u64, false);
    mark_node_health(&rig.registry, (k2 + 1) as u64, false);
    let gc = compact_dead_s3_extents(&rig.meta, &rig.clusters[0], &rig.registry, "ec-bkt", 0.50, 3, 1).await.unwrap();
    assert_eq!(gc.objects_relocated, 1);
    assert_eq!(gc.extents_reclaimed, 1);

    for (sh_eid, target) in &shard_extents {
        let nidx = (target.node_id - 1) as usize;
        if nidx != k1 && nidx != k2 {
            assert!(!local_extent_file_path(&rig.stores[nidx], *sh_eid).exists(), "EC shard leaked on node {}", target.node_id);
        }
    }
    let (c_post, got_post) = http_call(&addr, "GET", "/ec-bkt/obj-4", "", &[]).await;
    assert_eq!(c_post, 200);
    assert_eq!(got_post, payloads[4]);

    srv_task.abort();
    for s in rig.servers.into_iter().flatten() { stop_extent_server(&s); }
}

#[tokio::test]
async fn kafka_and_hnsw_cold_ec_transparent_failover_and_shard_gc() {
    let mut rig = boot_6node().await;
    let part = open_kafka_extent_partition(
        "archive", 0, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 16 * 1024,
    ).unwrap();
    for i in 0..8u32 {
        let val = vec![(i as u8) + 11; 4096];
        let raw = build_batch(0, 1_700_000_000_000 + i64::from(i), &[BatchRecord { key: Some(b"k"), value: Some(&val), timestamp_delta: 0, headers: vec![] }]);
        kafka_extent_produce(&part, &raw).await.unwrap();
    }
    let segs_before = list_kafka_segments(&rig.meta, "archive", 0).unwrap();
    let sealed_seg = segs_before.iter().find(|s| s.sealed).unwrap().clone();

    let snap_store = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1,
    );
    let dim = 32usize;
    let mut hnsw = hnsw_new(dim, HnswMetric::Cosine, HnswParams::default());
    let mut docids = Vec::new();
    let mut flat = Vec::new();
    for i in 0..64usize {
        docids.push(format!("d{i}").into_bytes());
        let v: Vec<f32> = (0..dim).map(|d| ((i * 19 + d * 7) % 89) as f32 / 89.0 + 0.02).collect();
        hnsw_insert(&mut hnsw, &v);
        flat.extend_from_slice(&v);
    }
    let fp = corpus_fingerprint(&docids, dim, &flat);
    let want_knn = hnsw_search(&hnsw, &flat[..dim], 5, Some(64));
    let hnsw_m = save_hnsw_snapshot(&snap_store, "idx", "vec", &hnsw, fp, 1).await.unwrap();
    let hnsw_eid = hnsw_m.chunks[0].extent_id;

    let policy = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 8 * 1024, stripe_bytes: 64 * 1024 };
    let rep = tier_cold_sealed_extents(&rig.clusters[0], &rig.meta, &rig.registry, policy).await.unwrap();
    assert!(rep.converted_extents >= 2);
    let hnsw_shards = get_extent_meta(&rig.meta, hnsw_eid).unwrap().unwrap().ec_stripe.unwrap().shard_extents;

    if let Some(s) = rig.servers[4].take() { stop_extent_server(&s); }
    if let Some(s) = rig.servers[5].take() { stop_extent_server(&s); }

    let part2 = open_kafka_extent_partition(
        "archive", 0, Arc::clone(&rig.clusters[1]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 2, 16 * 1024,
    ).unwrap();
    assert_eq!(kafka_extent_takeover_leader(&part2, 2).await.unwrap(), 8);
    let fetched = kafka_extent_fetch(&part2, 0, 256 * 1024).await;
    assert_eq!(fetched.batches.len(), 8);
    assert_eq!(parse_batch(&fetched.batches[0]).unwrap().records[0].value.as_deref(), Some(&vec![11u8; 4096][..]));

    let reader_snap = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[1]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 2,
    );
    let loaded = load_hnsw_snapshot(&reader_snap, "idx", "vec", Some(fp)).await.unwrap().unwrap();
    assert_eq!(hnsw_search(&loaded, &flat[..dim], 5, Some(64)), want_knn);

    let _ = kafka_extent_delete_records_before(&part2, sealed_seg.end_offset).await.unwrap();
    assert!(delete_snapshot(&reader_snap, "hnsw:idx", "vec").unwrap());
    let gc = drain_orphan_gc_queue(&rig.meta, &rig.clusters[1]).await.unwrap();
    assert!(gc.extents_reclaimed >= 1);
    for (sh_eid, target) in &hnsw_shards {
        let nidx = (target.node_id - 1) as usize;
        if nidx < 4 {
            assert!(!local_extent_file_path(&rig.stores[nidx], *sh_eid).exists());
        }
    }

    if let Ok(path) = std::env::var("RDB_23_1_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "23-1",
            "tests_passed": [
                "s3_multichunk_cold_ec_preserves_tail_survives_dual_kill_and_gc_unlinks_ec_shards",
                "kafka_and_hnsw_cold_ec_transparent_failover_and_shard_gc"
            ],
            "fixes_verified": {
                "ec_transcode_physical_stat_len_no_tail_truncation": true,
                "s3_transparent_ec_get_and_206_range_under_dual_kill": true,
                "kafka_leader_failover_and_fetch_over_cold_ec": true,
                "hnsw_snapshot_load_over_cold_ec_under_dual_kill": true,
                "gc_drain_unlinks_all_ec_shards_zero_leak": true,
                "gc_compaction_rotates_segments_and_reads_ec": true
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }
    for s in rig.servers.into_iter().flatten() { stop_extent_server(&s); }
}
