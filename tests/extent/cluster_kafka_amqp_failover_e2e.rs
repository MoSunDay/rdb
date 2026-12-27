//! 3/6-node cluster Kafka & AMQP Extent Store failover, EpochFence, O(1) GC & EC E2E (`25-1`).

use std::sync::Arc;
use std::time::Duration;

use rdb::amqp::broker_store::StoredMessage;
use rdb::amqp::codec::BasicProperties;
use rdb::amqp::extent_queue::{
    amqp_extent_ack_batch, amqp_extent_consume_unacked, amqp_extent_cursor_snapshot,
    amqp_extent_publish_coalesced, open_amqp_extent_queue,
};
use rdb::extent::{
    erasure::EcScheme,
    local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore},
    meta_plane::{list_amqp_queue_segs, list_extent_metas, list_kafka_segments, open_meta_plane, ExtentMetaPlane},
    placement::{new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo},
    repl_client::{new_replicated_extent_cluster, ReplicatedExtentCluster},
    repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle},
    tiering::{tier_cold_sealed_extents, TieringPolicy},
    types::{ExtentConfig, ExtentState, SyncMode},
};
use rdb::kafka::errors;
use rdb::kafka::extent_log::{
    kafka_extent_commit_group_offset, kafka_extent_delete_records_before, kafka_extent_fetch,
    kafka_extent_fetch_group_offset, kafka_extent_produce, kafka_extent_produce_coalesced,
    kafka_extent_takeover_leader, open_kafka_extent_partition,
};
use rdb::kafka::record::{build_batch, build_idempotent_batch, parse_batch, BatchRecord};
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port, StoragePort};
use tempfile::TempDir;

struct StreamRig {
    _root: TempDir,
    port: Arc<StoragePort>,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
}

async fn boot_stream_rig(nodes: usize) -> StreamRig {
    let root = tempfile::tempdir().expect("tempdir");
    let port = Arc::new(open_orkv_port(&root.path().join("orkv-meta")).expect("orkv"));
    let meta = open_meta_plane(Arc::clone(&port)).expect("meta");
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        segment_max_bytes: 64 * 1024 * 1024,
        ..ExtentConfig::default()
    };
    let (mut stores, mut servers) = (Vec::new(), Vec::new());
    for i in 1..=nodes {
        let st = open_local_extent_store(&root.path().join(format!("node-{i}")), cfg.clone()).expect("st");
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.expect("srv");
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: i as u64,
            addr: srv.local_addr.to_string(),
            rack: format!("rack-{i}"),
            free_bytes: 64 << 30,
            total_bytes: 64 << 30,
            healthy: true,
            last_heartbeat_ms: 1,
        });
        stores.push(st);
        servers.push(Some(srv));
    }
    let clusters = (0..nodes)
        .map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), cfg.clone()))
        .collect();
    StreamRig { _root: root, port, stores, servers, clusters, meta, registry }
}

fn shutdown_rig(rig: StreamRig) {
    for s in rig.servers.into_iter().flatten() {
        stop_extent_server(&s);
    }
}

fn make_amqp_msg(idx: usize, payload_len: usize) -> StoredMessage {
    let body: Vec<u8> = (0..payload_len).map(|j| ((idx * 31 + j * 13) % 251) as u8).collect();
    StoredMessage {
        log_offset: None,
        exchange: "ex.jobs".into(),
        routing_key: format!("job.{idx}"),
        props: BasicProperties { delivery_mode: Some(2), ..BasicProperties::default() },
        body,
        redelivered: false,
        enqueued_ms: 1_700_000_000_000 + idx as u64,
        expires_ms: None,
    }
}

#[tokio::test]
async fn e2e_kafka_6node_multipartition_idempotent_coalesce_fence_and_cold_ec() {
    let mut rig = boot_stream_rig(6).await;
    let p0 = open_kafka_extent_partition(
        "orders", 0, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 96 * 1024,
    ).expect("open p0");
    let p1 = open_kafka_extent_partition(
        "orders", 1, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 96 * 1024,
    ).expect("open p1");

    // 1. Multi-partition idempotent Produce with same producer_id=77 (zero cross-partition collision).
    for seq in 0..2i32 {
        let b0 = build_idempotent_batch(0, 1_700_000_000_000, 77, 1, seq, 0, &[
            BatchRecord { key: Some(b"p0"), value: Some(format!("p0-seq-{seq}").as_bytes()), timestamp_delta: 0, headers: vec![] },
        ]);
        let b1 = build_idempotent_batch(0, 1_700_000_000_000, 77, 1, seq, 0, &[
            BatchRecord { key: Some(b"p1"), value: Some(format!("p1-seq-{seq}").as_bytes()), timestamp_delta: 0, headers: vec![] },
        ]);
        let r0 = kafka_extent_produce(&p0, &b0).await.expect("p0 idem");
        let r1 = kafka_extent_produce(&p1, &b1).await.expect("p1 idem");
        assert!(!r0.duplicate && !r1.duplicate);
        assert_eq!(r0.base_offset, i64::from(seq));
        assert_eq!(r1.base_offset, i64::from(seq));
    }
    let dup_b = build_idempotent_batch(0, 1_700_000_000_000, 77, 1, 1, 0, &[
        BatchRecord { key: Some(b"p0"), value: Some(b"p0-seq-1"), timestamp_delta: 0, headers: vec![] },
    ]);
    assert!(kafka_extent_produce(&p0, &dup_b).await.expect("dup").duplicate);
    let ooo_b = build_idempotent_batch(0, 1_700_000_000_000, 77, 1, 9, 0, &[
        BatchRecord { key: Some(b"p0"), value: Some(b"ooo"), timestamp_delta: 0, headers: vec![] },
    ]);
    assert_eq!(kafka_extent_produce(&p0, &ooo_b).await.unwrap_err().0, errors::OUT_OF_ORDER_SEQUENCE_NUMBER);

    // 2. Three concurrent 8-worker coalesced waves on p0 -> rolls >=3 sealed segments cleanly.
    let val_20k = Arc::new(vec![0x5Au8; 20 * 1024]);
    for wave in 0..3u8 {
        let mut hs = Vec::new();
        for w in 0..8u8 {
            let part = Arc::clone(&p0);
            let v = Arc::clone(&val_20k);
            hs.push(tokio::spawn(async move {
                let key = format!("w-{wave}-{w:02}");
                let raw = build_batch(0, 1_700_000_001_000 + i64::from(wave), &[
                    BatchRecord { key: Some(key.as_bytes()), value: Some(&v), timestamp_delta: 0, headers: vec![] },
                ]);
                kafka_extent_produce_coalesced(&part, &raw).await.expect("coalesce")
            }));
        }
        for h in hs { assert!(!h.await.expect("join").duplicate); }
    }
    let segs_before = list_kafka_segments(&rig.meta, "orders", 0).expect("segs");
    assert!(segs_before.len() >= 3, "expected >=3 rolled segments, got {}", segs_before.len());

    // 3. Consumer group offset commit & fetch.
    kafka_extent_commit_group_offset(&rig.meta, "cg-orders", "orders", 0, 10, "v1").expect("commit");
    let cgo = kafka_extent_fetch_group_offset(&rig.meta, "cg-orders", "orders", 0).expect("fetch").expect("some");
    assert_eq!((cgo.offset, cgo.metadata.as_str()), (10, "v1"));

    // 4. Leader failover + EpochFence (epoch=2 fences stale epoch=1 leader).
    let p0_new = open_kafka_extent_partition(
        "orders", 0, Arc::clone(&rig.clusters[1]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 2, 96 * 1024,
    ).expect("open p0_new");
    let promoted_hwm = kafka_extent_takeover_leader(&p0_new, 2).await.expect("takeover");
    assert_eq!(promoted_hwm, 26);
    let post_raw = build_batch(0, 1_700_000_002_000, &[
        BatchRecord { key: Some(b"stale"), value: Some(b"must-fail"), timestamp_delta: 0, headers: vec![] },
    ]);
    assert!(kafka_extent_produce(&p0, &post_raw).await.is_err(), "stale epoch=1 leader must be fenced");
    let live_raw = build_batch(0, 1_700_000_002_000, &[
        BatchRecord { key: Some(b"epoch2"), value: Some(b"after-failover"), timestamp_delta: 0, headers: vec![] },
    ]);
    let res_e2 = kafka_extent_produce(&p0_new, &live_raw).await.expect("epoch2 produce");
    assert_eq!(res_e2.base_offset, 26);

    // 5. Cold RS(4,2) tiering of sealed Kafka archive segments + dual-node kill Fetch!
    let policy = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 32 * 1024, stripe_bytes: 128 * 1024 };
    let tier = tier_cold_sealed_extents(&rig.clusters[1], &rig.meta, &rig.registry, policy).await.expect("tier kafka");
    assert!(tier.converted_extents >= 1);
    assert!(tier.storage_ratio_after() <= 1.501);

    let ec_ext = list_extent_metas(&rig.meta).expect("metas")
        .into_iter().find(|e| e.state == ExtentState::Sealed && e.ec_stripe.is_some()).expect("ec kafka seg");
    let shards = ec_ext.ec_stripe.unwrap().shard_extents;
    let d0 = (shards[0].1.node_id - 1) as usize;
    let d1 = (shards[1].1.node_id - 1) as usize;
    let reader_idx = (0..6).find(|&i| i != d0 && i != d1).expect("alive reader");
    if let Some(s) = rig.servers[d0].take() { stop_extent_server(&s); }
    if let Some(s) = rig.servers[d1].take() { stop_extent_server(&s); }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let p0_reader = open_kafka_extent_partition(
        "orders", 0, Arc::clone(&rig.clusters[reader_idx]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 2, 96 * 1024,
    ).expect("open reader");
    let mut off = 0i64;
    let mut total_recs = 0usize;
    let mut saw_epoch2 = false;
    while off < 27 {
        let fr = kafka_extent_fetch(&p0_reader, off, 512 * 1024).await;
        assert_eq!(fr.error, errors::NONE);
        assert!(!fr.batches.is_empty());
        for raw in &fr.batches {
            let parsed = parse_batch(raw).expect("valid batch");
            for r in &parsed.records {
                if r.key.as_deref() == Some(b"epoch2") && r.value.as_deref() == Some(b"after-failover") {
                    saw_epoch2 = true;
                }
                total_recs += 1;
            }
        }
        off += fr.batches.len() as i64;
    }
    assert_eq!(total_recs, 27);
    assert!(saw_epoch2);
    assert_eq!(storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).expect("scan").len(), 0);
    shutdown_rig(rig);
}

#[tokio::test]
async fn e2e_kafka_3node_o1_delete_records_physical_unlink() {
    let rig = boot_stream_rig(3).await;
    let part = open_kafka_extent_partition(
        "logs", 0, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 64 * 1024,
    ).expect("open logs");
    let body = vec![0x77u8; 20 * 1024];
    for i in 0..12u32 {
        let raw = build_batch(0, 1_700_000_000_000 + i64::from(i), &[
            BatchRecord { key: Some(format!("k-{i}").as_bytes()), value: Some(&body), timestamp_delta: 0, headers: vec![] },
        ]);
        kafka_extent_produce(&part, &raw).await.expect("prod");
    }
    let segs_before = list_kafka_segments(&rig.meta, "logs", 0).expect("segs");
    assert!(segs_before.len() >= 3);
    let first_eid = segs_before[0].extent_id;
    let cut_offset = segs_before[1].end_offset;

    let (rep, gc) = kafka_extent_delete_records_before(&part, cut_offset).await.expect("del");
    assert!(rep.deleted_segments >= 2);
    assert!(gc.replicas_unlinked >= 6);
    for st in &rig.stores {
        assert!(!local_extent_file_path(st, first_eid).exists(), "deleted Kafka segment leaked");
    }
    assert_eq!(kafka_extent_fetch(&part, 0, 64 * 1024).await.error, errors::OFFSET_OUT_OF_RANGE);
    let tail = kafka_extent_fetch(&part, cut_offset as i64, 512 * 1024).await;
    assert_eq!(tail.error, errors::NONE);
    assert!(!tail.batches.is_empty());
    assert_eq!(storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).expect("scan").len(), 0);
    shutdown_rig(rig);
}

#[tokio::test]
async fn e2e_amqp_3node_coalesced_out_of_order_ack_failover_and_o1_reclaim() {
    // Part A: Coalesced publish + out-of-order AckRangeSet + cross-node failover.
    let mut rig = boot_stream_rig(3).await;
    let q = open_amqp_extent_queue(
        "/", "jobs", Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 24 * 1024,
    ).await.expect("open amqp");
    let mut hs = Vec::new();
    for i in 0..16usize {
        let qc = Arc::clone(&q);
        hs.push(tokio::spawn(async move {
            amqp_extent_publish_coalesced(&qc, &make_amqp_msg(i, 4096)).await.expect("pub")
        }));
    }
    for h in hs { let _ = h.await.expect("pub join"); }
    assert!(list_amqp_queue_segs(&rig.meta, "/", "jobs").expect("segs").len() >= 2);

    // Out-of-order ack: {2, 3, 5} leaves head=0 with 2 compacted intervals [2..=3], [5..=5].
    let out1 = amqp_extent_ack_batch(&q, &[2, 3, 5]).await.expect("ack1");
    assert!(!out1.head_advanced && out1.head_offset == 0);
    let (h1, ivs1, _) = amqp_extent_cursor_snapshot(&q);
    assert_eq!((h1, ivs1), (0, 2));
    // Fill gaps {0, 1, 4} -> head jumps straight to 6 with 0 residual intervals!
    let out2 = amqp_extent_ack_batch(&q, &[0, 1, 4]).await.expect("ack2");
    assert!(out2.head_advanced && out2.head_offset == 6);
    assert_eq!(amqp_extent_cursor_snapshot(&q).1, 0);

    // Kill node-2 and reopen queue on node-3 (epoch=2) -> exact 10 unacked messages survive!
    if let Some(s) = rig.servers[1].take() { stop_extent_server(&s); }
    tokio::time::sleep(Duration::from_millis(20)).await;
    let q_failover = open_amqp_extent_queue(
        "/", "jobs", Arc::clone(&rig.clusters[2]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 2, 24 * 1024,
    ).await.expect("reopen amqp");
    assert_eq!(amqp_extent_cursor_snapshot(&q_failover).0, 6);
    let rem = amqp_extent_consume_unacked(&q_failover, 32, 256 * 1024).await.expect("consume");
    assert_eq!(rem.len(), 10);
    assert_eq!(rem[0].0, 6);
    assert_eq!(rem[9].0, 15);
    shutdown_rig(rig);

    // Part B: 3-node full ack O(1) sealed segment physical unlink reclamation.
    let rig2 = boot_stream_rig(3).await;
    let q2 = open_amqp_extent_queue(
        "/", "reclaim-q", Arc::clone(&rig2.clusters[0]), Arc::clone(&rig2.meta),
        Arc::clone(&rig2.registry), 3, 1, 20 * 1024,
    ).await.expect("open q2");
    for i in 0..12usize {
        amqp_extent_publish_coalesced(&q2, &make_amqp_msg(i, 4096)).await.expect("pub2");
    }
    let segs_before = list_amqp_queue_segs(&rig2.meta, "/", "reclaim-q").expect("segs2");
    assert!(segs_before.len() >= 2);
    let first_eid = segs_before[0].extent_id;
    let all_offs: Vec<u64> = (0..12).collect();
    let final_ack = amqp_extent_ack_batch(&q2, &all_offs).await.expect("ack all");
    assert!(final_ack.head_advanced && final_ack.head_offset == 12);
    assert!(final_ack.reclaimed_segments >= 1 && final_ack.unlinked_replicas >= 3);
    for st in &rig2.stores {
        assert!(!local_extent_file_path(st, first_eid).exists(), "reclaimed AMQP segment leaked");
    }
    assert!(amqp_extent_consume_unacked(&q2, 16, 64 * 1024).await.expect("empty").is_empty());
    assert_eq!(storage_port::kv_scan_prefix(&rig2.port, CF_KV, b"", 16).expect("scan").len(), 0);
    shutdown_rig(rig2);
}
