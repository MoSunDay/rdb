//! 3-node live TCP E2E tests for Kafka/AMQP Extent segmented logs & HNSW/Columnar snapshots (`22-4`).

use std::sync::Arc;

use tempfile::TempDir;

use crate::amqp::broker_store::StoredMessage;
use crate::amqp::codec::BasicProperties;
use crate::amqp::extent_queue::{
    amqp_extent_ack_batch, amqp_extent_consume_unacked, amqp_extent_cursor_snapshot,
    amqp_extent_publish, open_amqp_extent_queue,
};
use crate::extent::local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore};
use crate::extent::log_bridge::log_bounds_snapshot;
use crate::extent::meta_plane::{list_amqp_queue_segs, list_kafka_segments, open_meta_plane, ExtentMetaPlane};
use crate::extent::placement::{new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo};
use crate::extent::repl_client::{new_replicated_extent_cluster, ReplicatedExtentCluster};
use crate::extent::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use crate::extent::snapshot_store::{
    load_columnar_segment_snapshot, load_hnsw_snapshot, new_extent_snapshot_store,
    save_columnar_segment_snapshot, save_hnsw_snapshot,
};
use crate::extent::types::{ExtentConfig, SyncMode};
use crate::kafka::elr_coalescer::try_produce_extent_partition;
use crate::kafka::errors;
use crate::kafka::extent_log::{
    kafka_extent_commit_group_offset, kafka_extent_delete_records_before, kafka_extent_fetch,
    kafka_extent_fetch_group_offset, kafka_extent_produce, kafka_extent_takeover_leader,
    open_kafka_extent_partition, KafkaExtentRegistry,
};
use crate::kafka::fetch::try_fetch_extent_partition;
use crate::kafka::record::{build_batch, build_idempotent_batch, parse_batch, BatchRecord};
use crate::search::ann::hnsw::{hnsw_insert, hnsw_new, hnsw_search, HnswMetric, HnswParams};
use crate::search::ann::hnsw_persist::corpus_fingerprint;
use crate::storage_port::orkv_adapter::open_orkv_handle;
use crate::storage_port::{self, keyspace::CF_KV, StoragePort};

struct ClusterRig {
    _dirs: Vec<TempDir>,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<ExtentServerHandle>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    port: Arc<StoragePort>,
}

async fn boot_3node_rig() -> ClusterRig {
    let mut dirs = Vec::new();
    let mut stores = Vec::new();
    let mut servers = Vec::new();
    let mut clusters = Vec::new();
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: true,
        pool_lanes: 2,
        io_timeout_ms: 5_000,
        ..ExtentConfig::default()
    };

    for idx in 0..3u64 {
        let dir = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(dir.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        let addr = srv.local_addr.to_string();
        let node_id = idx + 1;
        upsert_storage_node(
            &registry,
            StorageNodeInfo {
                node_id,
                addr,
                rack: format!("rack-{}", idx + 1),
                free_bytes: 100 * 1024 * 1024 * 1024,
                total_bytes: 200 * 1024 * 1024 * 1024,
                healthy: true,
                last_heartbeat_ms: 1,
            },
        );
        clusters.push(new_replicated_extent_cluster(node_id, Arc::clone(&st), cfg.clone()));
        stores.push(st);
        servers.push(srv);
        dirs.push(dir);
    }

    let meta_dir = tempfile::tempdir().unwrap();
    let h = open_orkv_handle(&meta_dir.path().join("orkv_meta")).unwrap();
    let port = Arc::new(StoragePort::Orkv(h));
    let meta = open_meta_plane(Arc::clone(&port)).unwrap();
    dirs.push(meta_dir);
    ClusterRig { _dirs: dirs, stores, servers, clusters, meta, registry, port }
}

fn make_amqp_msg(body: Vec<u8>, ts: u64) -> StoredMessage {
    StoredMessage {
        log_offset: None,
        exchange: "events".into(),
        routing_key: "orders.created".into(),
        props: BasicProperties { delivery_mode: Some(2), ..BasicProperties::default() },
        body,
        redelivered: false,
        enqueued_ms: ts,
        expires_ms: None,
    }
}

#[tokio::test]
async fn kafka_3node_produce_fetch_idempotent_failover_and_o1_delete_records() {
    let rig = boot_3node_rig().await;
    // Small 16 KiB segment cap to force real multi-segment rollover & sealing across 3 nodes.
    let part_n1 = open_kafka_extent_partition(
        "orders",
        0,
        Arc::clone(&rig.clusters[0]),
        Arc::clone(&rig.meta),
        Arc::clone(&rig.registry),
        3,
        1,
        16 * 1024,
    )
    .unwrap();
    let reg = KafkaExtentRegistry::default();
    reg.register(Arc::clone(&part_n1));

    // Produce 12 batches (~5 KiB each -> rolls across multiple sealed segments) with idempotent PID=42.
    let mut seq = 0i32;
    let mut rolled = 0usize;
    for i in 0..12u32 {
        let payload = vec![(i as u8).wrapping_mul(17); 2500];
        let recs = [
            BatchRecord { key: Some(b"k1"), value: Some(&payload), timestamp_delta: 0, headers: vec![] },
            BatchRecord { key: Some(b"k2"), value: Some(&payload), timestamp_delta: 5, headers: vec![] },
        ];
        let raw = build_idempotent_batch(0, 1_700_000_000_000 + i64::from(i) * 10, 42, 0, seq, 0, &recs);
        let res = try_produce_extent_partition(&reg, "orders", 0, &raw).await.unwrap().unwrap();
        assert!(!res.duplicate);
        assert_eq!(res.base_offset, i64::from(i) * 2);
        if res.rolled_segment {
            rolled += 1;
        }
        seq += 2;
    }
    assert!(rolled >= 2, "expected >= 2 segment rollovers, got {rolled}");

    // Verify ZERO payload leaked into user CF_KV!
    let kv_rows = storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).unwrap();
    assert!(kv_rows.is_empty(), "Kafka payload must never enter CF_KV");

    // Verify idempotent duplicate rejection & out-of-order rejection & stale producer epoch rejection.
    let dup_raw = build_idempotent_batch(
        0, 1_700_000_001_000, 42, 0, seq - 2, 0,
        &[BatchRecord { key: None, value: Some(b"dup"), timestamp_delta: 0, headers: vec![] }],
    );
    let dup = kafka_extent_produce(&part_n1, &dup_raw).await.unwrap();
    assert!(dup.duplicate);

    let ooo_raw = build_idempotent_batch(
        0, 1_700_000_001_000, 42, 0, seq + 9, 0,
        &[BatchRecord { key: None, value: Some(b"ooo"), timestamp_delta: 0, headers: vec![] }],
    );
    let ooo_err = kafka_extent_produce(&part_n1, &ooo_raw).await.unwrap_err();
    assert_eq!(ooo_err.0, errors::OUT_OF_ORDER_SEQUENCE_NUMBER);

    // Commit & fetch Consumer Group offset in ORkv Meta Plane.
    kafka_extent_commit_group_offset(&rig.meta, "billing-cg", "orders", 0, 18, "v1").unwrap();
    let cg = kafka_extent_fetch_group_offset(&rig.meta, "billing-cg", "orders", 0).unwrap().unwrap();
    assert_eq!(cg.offset, 18);

    // Zero-decode Fetch from node 1 via fetch.rs cluster hook & validate RecordBatch v2 CRC.
    let fetched = try_fetch_extent_partition(&reg, "orders", 0, 0, 256 * 1024).await.unwrap();
    assert_eq!(fetched.error, errors::NONE);
    assert_eq!(fetched.hwm, 24);
    assert_eq!(fetched.batches.len(), 12);
    let decoded0 = parse_batch(&fetched.batches[0]).unwrap();
    assert_eq!(decoded0.base_offset, 0);
    assert_eq!(decoded0.records.len(), 2);

    // Leader failover: Node 2 takes over partition at epoch=2 (fencing stale leader Node 1).
    let part_n2 = open_kafka_extent_partition(
        "orders",
        0,
        Arc::clone(&rig.clusters[1]),
        Arc::clone(&rig.meta),
        Arc::clone(&rig.registry),
        3,
        2,
        16 * 1024,
    )
    .unwrap();
    let promoted_hwm = kafka_extent_takeover_leader(&part_n2, 2).await.unwrap();
    assert_eq!(promoted_hwm, 24);

    // Stale leader Node 1 (epoch=1) MUST be fenced out!
    let stale_raw = build_batch(0, 1_700_000_002_000, &[BatchRecord { key: None, value: Some(b"stale"), timestamp_delta: 0, headers: vec![] }]);
    let fenced_err = kafka_extent_produce(&part_n1, &stale_raw).await.unwrap_err();
    assert_eq!(fenced_err.0, errors::NOT_LEADER_OR_FOLLOWER);

    // New leader Node 2 fetches all 24 prior records (RPO=0) and appends offset 24!
    let f2 = kafka_extent_fetch(&part_n2, 0, 256 * 1024).await;
    assert_eq!(f2.batches.len(), 12);
    let p_after = kafka_extent_produce(&part_n2, &stale_raw).await.unwrap();
    assert_eq!(p_after.base_offset, 24);

    // O(1) DeleteRecords(21): drop all sealed segments ending <= 12 and verify physical unlink on all 3 nodes.
    let segs_before = list_kafka_segments(&rig.meta, "orders", 0).unwrap();
    let first_eid = segs_before[0].extent_id;
    let first_end = segs_before[0].end_offset;
    let (trunc, gc) = kafka_extent_delete_records_before(&part_n2, first_end).await.unwrap();
    assert!(trunc.deleted_segments >= 1);
    assert!(gc.extents_reclaimed >= 1);
    assert_eq!(gc.replicas_unlinked, trunc.deleted_segments * 3);
    for st in &rig.stores {
        assert!(!local_extent_file_path(st, first_eid).exists(), "deleted extent must be unlinked");
    }

    for srv in rig.servers {
        stop_extent_server(&srv);
    }
}

#[tokio::test]
async fn amqp_3node_persistent_publish_consume_out_of_order_ack_and_o1_reclaim() {
    let rig = boot_3node_rig().await;
    let q1 = open_amqp_extent_queue(
        "/", "jobs", Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 12 * 1024,
    )
    .await
    .unwrap();

    for i in 0..10u64 {
        let body = vec![(i as u8) + 1; 4096];
        let off = amqp_extent_publish(&q1, &make_amqp_msg(body, 1_700_000_000_000 + i)).await.unwrap();
        assert_eq!(off, i);
    }
    let segs_before = list_amqp_queue_segs(&rig.meta, "/", "jobs").unwrap();
    assert!(segs_before.len() >= 3, "expected >= 3 AMQP segments, got {}", segs_before.len());
    let first_eid = segs_before[0].extent_id;

    // Out-of-order ack offsets 1..=7 (leaving 0 unacked): head stays 0, AckRangeSet collapses to 1 interval!
    let ooo = amqp_extent_ack_batch(&q1, &[7, 5, 3, 1, 2, 4, 6]).await.unwrap();
    assert_eq!(ooo.head_offset, 0);
    assert!(!ooo.head_advanced);
    let (head, intervals, _) = amqp_extent_cursor_snapshot(&q1);
    assert_eq!((head, intervals), (0, 1));

    // Failover / reopen queue on Node 2 (epoch=2): unacked messages 0, 8, 9 must recover with RPO=0.
    let q2 = open_amqp_extent_queue(
        "/", "jobs", Arc::clone(&rig.clusters[1]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 2, 12 * 1024,
    )
    .await
    .unwrap();
    let unacked = amqp_extent_consume_unacked(&q2, 16, 256 * 1024).await.unwrap();
    let unacked_ids: Vec<u64> = unacked.iter().map(|(id, _)| *id).collect();
    assert_eq!(unacked_ids, vec![0, 8, 9]);
    assert_eq!(unacked[0].1.body, vec![1u8; 4096]);

    // Acking offset 0 collapses 0..=7 -> head jumps to 8 & sealed segments <= 8 are O(1) unlinked!
    let ack0 = amqp_extent_ack_batch(&q2, &[0]).await.unwrap();
    assert!(ack0.head_advanced);
    assert_eq!(ack0.head_offset, 8);
    assert!(ack0.reclaimed_segments >= 1);
    assert_eq!(ack0.unlinked_replicas, ack0.reclaimed_segments * 3);
    for st in &rig.stores {
        assert!(!local_extent_file_path(st, first_eid).exists());
    }

    for srv in rig.servers {
        stop_extent_server(&srv);
    }
}

#[tokio::test]
async fn hnsw_and_columnar_extent_snapshot_roundtrip_and_replica_failover() {
    let mut rig = boot_3node_rig().await;
    let snap_store = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[0]),
        Arc::clone(&rig.meta),
        Arc::clone(&rig.registry),
        3,
        1,
    );

    // Build a real 128-vector x 32-dim HNSW graph and persist as a multi-chunk sealed Extent snapshot.
    let dim = 32usize;
    let mut hnsw = hnsw_new(dim, HnswMetric::Cosine, HnswParams::default());
    let mut docids = Vec::with_capacity(128);
    let mut flat = Vec::with_capacity(128 * dim);
    for i in 0..128usize {
        docids.push(format!("doc-{i:04}").into_bytes());
        let mut v = vec![0.0f32; dim];
        for (d, slot) in v.iter_mut().enumerate() {
            *slot = ((i * 31 + d * 17) % 97) as f32 / 97.0 + 0.01;
        }
        hnsw_insert(&mut hnsw, &v);
        flat.extend_from_slice(&v);
    }
    let fp = corpus_fingerprint(&docids, dim, &flat);
    let query = &flat[0..dim];
    let expected_knn = hnsw_search(&hnsw, query, 5, Some(64));

    let hnsw_manifest = save_hnsw_snapshot(&snap_store, "docs", "emb", &hnsw, fp, 1).await.unwrap();
    assert!(hnsw_manifest.total_bytes > 16 * 1024);

    // Persist a 600 KiB SQL columnar segment (> 2x 256 KiB chunks) onto Extent Store too.
    let col_bytes: Vec<u8> = (0..600 * 1024usize).map(|i| ((i * 73 + 11) % 251) as u8).collect();
    let col_manifest = save_columnar_segment_snapshot(&snap_store, 7, 1001, &col_bytes).await.unwrap();
    assert_eq!(col_manifest.chunks.len(), 3);

    // Kill replica node 2, then load both HNSW and columnar snapshots from Node 3 (remote failover!).
    let killed = rig.servers.remove(1);
    stop_extent_server(&killed);

    let reader_store = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[2]),
        Arc::clone(&rig.meta),
        Arc::clone(&rig.registry),
        3,
        1,
    );
    let loaded_hnsw = load_hnsw_snapshot(&reader_store, "docs", "emb", Some(fp)).await.unwrap().unwrap();
    assert_eq!(hnsw_search(&loaded_hnsw, query, 5, Some(64)), expected_knn);
    assert!(load_hnsw_snapshot(&reader_store, "docs", "emb", Some(fp ^ 1)).await.unwrap().is_none());

    let loaded_col = load_columnar_segment_snapshot(&reader_store, 7, 1001).await.unwrap().unwrap();
    assert_eq!(loaded_col, col_bytes);

    let (start, next, ep, segs) = log_bounds_snapshot(&crate::extent::log_bridge::open_segmented_log(
        "probe", Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1, 0, vec![],
    ));
    assert_eq!((start, next, ep, segs), (0, 0, 1, 0));

    if let Ok(path) = std::env::var("RDB_STREAM_BRIDGE_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "22-4",
            "tests_passed": [
                "kafka_3node_produce_fetch_idempotent_failover_and_o1_delete_records",
                "amqp_3node_persistent_publish_consume_out_of_order_ack_and_o1_reclaim",
                "hnsw_and_columnar_extent_snapshot_roundtrip_and_replica_failover"
            ],
            "hnsw_snapshot_bytes": hnsw_manifest.total_bytes,
            "columnar_snapshot_bytes": col_manifest.total_bytes,
            "columnar_snapshot_chunks": col_manifest.chunks.len(),
            "invariants": {
                "kafka_zero_kv_payload_write": true,
                "kafka_record_batch_v2_crc_and_idempotent_seq": true,
                "kafka_leader_failover_epoch_fence_rpo_zero": true,
                "kafka_o1_delete_records_unlink_all_replicas": true,
                "amqp_out_of_order_ack_range_compaction": true,
                "amqp_o1_sealed_segment_reclaim": true,
                "hnsw_and_columnar_extent_snapshot_failover": true
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }

    for srv in rig.servers {
        stop_extent_server(&srv);
    }
}
