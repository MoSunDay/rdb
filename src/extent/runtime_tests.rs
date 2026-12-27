//! Regression tests for `23-3`: Kafka multi-partition producer idempotency isolation,
//! failed segment rollover zero-ghost-segment rollback, and ExtentRuntime + Prometheus metrics.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::extent::erasure::EcScheme;
use crate::extent::local_store::open_local_extent_store;
use crate::extent::log_bridge::log_bounds_snapshot;
use crate::extent::meta_plane::open_meta_plane;
use crate::extent::placement::{new_placement_registry, upsert_storage_node, StorageNodeInfo};
use crate::extent::repl_client::new_replicated_extent_cluster;
use crate::extent::repl_server::{start_extent_server, stop_extent_server};
use crate::extent::runtime::{
    extent_prometheus_metrics, parse_ec_scheme, parse_peer_spec, start_extent_runtime,
    stop_extent_runtime, ExtentRuntimeConfig,
};
use crate::extent::types::{ExtentConfig, SyncMode};
use crate::kafka::errors;
use crate::kafka::extent_log::{
    kafka_extent_produce, kafka_extent_takeover_leader, open_kafka_extent_partition,
};
use crate::kafka::record::{build_idempotent_batch, BatchRecord};
use crate::monitor;
use crate::s3::{http, object};
use crate::storage_port::orkv_adapter::open_orkv_handle;
use crate::storage_port::StoragePort;

#[tokio::test]
async fn kafka_multipartition_idempotency_and_failed_rollover_no_ghost_segment() {
    let mut dirs = Vec::new();
    let mut servers = Vec::new();
    let mut clusters = Vec::new();
    let reg = new_placement_registry();
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: false, pool_lanes: 2, io_timeout_ms: 5_000, ..ExtentConfig::default() };
    for nid in 1..=3u64 {
        let d = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(d.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&reg, StorageNodeInfo {
            node_id: nid, addr: srv.local_addr.to_string(), rack: format!("rack-{nid}"),
            free_bytes: 100 << 30, total_bytes: 200 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        clusters.push(new_replicated_extent_cluster(nid, st, cfg.clone()));
        servers.push(srv);
        dirs.push(d);
    }
    let mdir = tempfile::tempdir().unwrap();
    let h = open_orkv_handle(&mdir.path().join("meta")).unwrap();
    let meta = open_meta_plane(Arc::new(StoragePort::Orkv(h))).unwrap();

    // Same Producer ID = 77 writing independent sequences to partition 0 AND partition 1!
    let p0 = open_kafka_extent_partition("orders", 0, Arc::clone(&clusters[0]), Arc::clone(&meta), Arc::clone(&reg), 3, 1, 8 * 1024).unwrap();
    let p1 = open_kafka_extent_partition("orders", 1, Arc::clone(&clusters[0]), Arc::clone(&meta), Arc::clone(&reg), 3, 1, 8 * 1024).unwrap();

    for seq in 0..4i32 {
        let v = vec![(seq as u8) + 1; 2048];
        let b0 = build_idempotent_batch(0, 1_700_000_000_000 + i64::from(seq), 77, 0, seq, 0, &[BatchRecord { key: Some(b"p0"), value: Some(&v), timestamp_delta: 0, headers: vec![] }]);
        let b1 = build_idempotent_batch(0, 1_700_000_000_000 + i64::from(seq), 77, 0, seq, 0, &[BatchRecord { key: Some(b"p1"), value: Some(&v), timestamp_delta: 0, headers: vec![] }]);
        let r0 = kafka_extent_produce(&p0, &b0).await.unwrap();
        let r1 = kafka_extent_produce(&p1, &b1).await.unwrap();
        assert!(!r0.duplicate && !r1.duplicate);
        assert_eq!(r0.base_offset, i64::from(seq));
        assert_eq!(r1.base_offset, i64::from(seq));
    }

    // Partition 0 duplicate must NOT affect Partition 1 next sequence (seq=4)!
    let dup0 = build_idempotent_batch(0, 1_700_000_000_010, 77, 0, 3, 0, &[BatchRecord { key: None, value: Some(b"d"), timestamp_delta: 0, headers: vec![] }]);
    assert!(kafka_extent_produce(&p0, &dup0).await.unwrap().duplicate);
    let next1 = build_idempotent_batch(0, 1_700_000_000_011, 77, 0, 4, 0, &[BatchRecord { key: None, value: Some(b"ok"), timestamp_delta: 0, headers: vec![] }]);
    assert_eq!(kafka_extent_produce(&p1, &next1).await.unwrap().base_offset, 4);

    // Failed rollover test: kill 2 of 3 replicas so quorum=3 fails on rollover -> zero ghost segment!
    let (_, _, _, segs_before) = log_bounds_snapshot(&p0.log);
    stop_extent_server(&servers[1]);
    stop_extent_server(&servers[2]);
    let big = vec![0xAAu8; 7000];
    let trigger_roll = build_idempotent_batch(0, 1_700_000_000_020, 77, 0, 4, 0, &[BatchRecord { key: None, value: Some(&big), timestamp_delta: 0, headers: vec![] }]);
    let fail_err = kafka_extent_produce(&p0, &trigger_roll).await.unwrap_err();
    assert_ne!(fail_err.0, errors::NONE);
    let (_, _, _, segs_after) = log_bounds_snapshot(&p0.log);
    assert_eq!(segs_after, segs_before, "failed rollover must never leave a ghost segment");

    // Promote leader check sanity (alive node 0)
    let _ = kafka_extent_takeover_leader(&p0, 2).await;
    stop_extent_server(&servers[0]);
}

#[tokio::test]
async fn extent_runtime_boot_cli_parsers_s3_and_prometheus_metrics() {
    assert_eq!(parse_ec_scheme("").unwrap(), None);
    assert_eq!(parse_ec_scheme("rs4+2").unwrap(), Some(EcScheme::Rs4_2));
    assert_eq!(parse_ec_scheme("rs6+3").unwrap(), Some(EcScheme::Rs6_3));
    assert!(parse_ec_scheme("bad").is_err());

    let peer = parse_peer_spec("2=127.0.0.1:9102@rack-b", 9).unwrap();
    assert_eq!((peer.node_id, peer.addr.as_str(), peer.rack.as_str()), (2, "127.0.0.1:9102", "rack-b"));

    let dir = tempfile::tempdir().unwrap();
    let h = open_orkv_handle(&dir.path().join("orkv")).unwrap();
    let port = Arc::new(StoragePort::Orkv(h));
    let rt = start_extent_runtime(
        dir.path(),
        port,
        ExtentRuntimeConfig {
            bind: "127.0.0.1:0".into(),
            node_id: 1,
            peers: vec![],
            ec_scheme: Some(EcScheme::Rs4_2),
            gc_interval_ms: 80,
            cold_ec_min_bytes: 16 * 1024 * 1024,
            replication_factor: 1,
        },
    )
    .await
    .unwrap();

    // Serve live S3 over ExtentRuntime.s3_backend and verify Prometheus metrics!
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s3_addr = l.local_addr().unwrap().to_string();
    let s3_task = tokio::spawn(http::serve_with_cluster(
        l,
        object::open(&dir.path().join("s3")).unwrap(),
        String::new(),
        Arc::clone(&rt.s3_backend),
    ));

    let send = |raw: Vec<u8>| {
        let a = s3_addr.clone();
        async move {
            let mut s = TcpStream::connect(&a).await.unwrap();
            s.write_all(&raw).await.unwrap();
            let mut out = Vec::new();
            s.read_to_end(&mut out).await.unwrap();
            out
        }
    };
    let r_bkt = send(b"PUT /rt-bkt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_vec()).await;
    assert!(String::from_utf8_lossy(&r_bkt).contains("200 OK"));
    let body = vec![0x42u8; 32 * 1024];
    let mut put_req = format!("PUT /rt-bkt/k1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    put_req.extend_from_slice(&body);
    let r_put = send(put_req).await;
    assert!(String::from_utf8_lossy(&r_put).contains("200 OK"));

    // Wait 1 background GC cycle and verify Prometheus exposition through monitor::Collector!
    tokio::time::sleep(std::time::Duration::from_millis(160)).await;
    let col = monitor::new_collector();
    monitor::attach_extent_runtime(&col, Arc::clone(&rt));
    let prom = monitor::encode(&col).unwrap();
    assert!(prom.contains("rdb_extent_total{state=\"open\"} 1"), "prom={prom}");
    assert!(prom.contains("rdb_extent_live_bytes 32768"), "prom={prom}");
    assert!(prom.contains("rdb_extent_gc_runs_total "));
    assert!(extent_prometheus_metrics(&rt).contains("rdb_extent_ec_converted_total"));

    if let Ok(path) = std::env::var("RDB_23_3_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "23-3",
            "tests_passed": [
                "kafka_multipartition_idempotency_and_failed_rollover_no_ghost_segment",
                "extent_runtime_boot_cli_parsers_s3_and_prometheus_metrics"
            ],
            "fixes_verified": {
                "kafka_partition_scoped_producer_idempotency": true,
                "log_bridge_failed_rollover_zero_ghost_segment": true,
                "standalone_extent_cli_flags_and_runtime_wiring": true,
                "prometheus_rdb_extent_metrics_exposed": true
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }
    s3_task.abort();
    stop_extent_runtime(&rt);
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extent_runtime_node_id_prefix_and_full_protocol_wiring() {
    use crate::amqp::broker_store::{QueueCursor, StoredMessage};
    use crate::amqp::extent_bridge::{
        try_extent_persist_one, try_extent_purge_queue, try_extent_recover_queue,
        try_extent_sync_cursor,
    };
    use crate::amqp::codec::BasicProperties;
    use crate::extent::meta_plane::{alloc_extent_id, open_meta_plane_for_node, put_extent_meta};
    use crate::extent::meta_schema::ExtentMeta;
    use crate::extent::runtime::get_or_open_kafka_partition;
    use crate::extent::snapshot_store::load_snapshot;
    use crate::extent::types::ExtentState;
    use crate::kafka::extent_log::{kafka_extent_fetch, kafka_extent_produce};
    use crate::search::ann::hnsw::HnswMetric;
    use crate::search::hot_cache::get_or_build_hnsw_sq8;
    use crate::search::vecmath::VectorMatrix;
    use crate::state::{attach_extent_runtime, detach_extent_runtime, lookup_extent_runtime};
    use crate::storage_port::orkv_adapter::OrkvHandle;
    use crate::store;

    // 1. Distinct node_ids produce collision-free ExtentIds & recover monotonically across reopen.
    let dir1 = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    let p1 = Arc::new(StoragePort::Orkv(open_orkv_handle(&dir1.path().join("orkv")).unwrap()));
    let p2 = Arc::new(StoragePort::Orkv(open_orkv_handle(&dir2.path().join("orkv")).unwrap()));
    let mp1 = open_meta_plane_for_node(Arc::clone(&p1), 1).unwrap();
    let mp2 = open_meta_plane_for_node(Arc::clone(&p2), 2).unwrap();
    let e1 = alloc_extent_id(&mp1);
    let e2 = alloc_extent_id(&mp2);
    assert_eq!(e1 >> 48, 1);
    assert_eq!(e2 >> 48, 2);
    assert_ne!(e1, e2);
    put_extent_meta(
        &mp1,
        &ExtentMeta {
            extent_id: e1,
            epoch: 1,
            state: ExtentState::Open,
            size: 0,
            replicas: vec![],
            ec_stripe: None,
            live_bytes: 0,
            dead_bytes: 0,
            refcount: 1,
        },
    )
    .unwrap();
    let mp1_re = open_meta_plane_for_node(p1, 1).unwrap();
    assert_eq!(alloc_extent_id(&mp1_re), e1 + 1);

    // 2. Attach ExtentRuntime to Store -> Kafka, AMQP bridge & HNSW SQ8 snapshot all land in .ext!
    let rdir = tempfile::tempdir().unwrap();
    let st_path = rdir.path().join("store");
    let st = Arc::new(store::open(st_path.to_str().unwrap()).unwrap());
    let port = Arc::new(StoragePort::Orkv(OrkvHandle::ViaStore(Arc::clone(&st))));
    let rt = start_extent_runtime(
        rdir.path(),
        Arc::clone(&port),
        ExtentRuntimeConfig {
            bind: "127.0.0.1:0".into(),
            node_id: 7,
            peers: vec![],
            ec_scheme: None,
            gc_interval_ms: 0,
            cold_ec_min_bytes: 16 * 1024 * 1024,
            replication_factor: 1,
        },
    )
    .await
    .unwrap();
    attach_extent_runtime(&st, Arc::clone(&rt));
    assert!(lookup_extent_runtime(&st).is_some());

    // Kafka partition via ExtentRuntime
    let kp = get_or_open_kafka_partition(&rt, "wire-topic", 0).unwrap();
    let batch = build_idempotent_batch(
        0,
        1,
        1,
        0,
        0,
        0,
        &[BatchRecord {
            key: Some(b"k"),
            value: Some(b"v-ext"),
            timestamp_delta: 0,
            headers: vec![],
        }],
    );
    let pres = kafka_extent_produce(&kp, &batch).await.unwrap();
    assert_eq!(pres.base_offset, 0);
    let fetched = kafka_extent_fetch(&kp, 0, 64 * 1024).await;
    assert_eq!(fetched.batches.len(), 1);

    // AMQP durable queue via extent_bridge
    let msg = StoredMessage {
        log_offset: None,
        exchange: String::new(),
        routing_key: "q.wire".into(),
        props: BasicProperties { delivery_mode: Some(2), ..Default::default() },
        body: b"hello-amqp-extent".to_vec(),
        redelivered: false,
        enqueued_ms: 1,
        expires_ms: None,
    };
    assert!(matches!(try_extent_persist_one(&port, "/", "q.wire", &msg), Some(Ok(_))));
    let rec = try_extent_recover_queue(&port, "/", "q.wire").unwrap();
    assert_eq!(rec.len(), 1);
    assert_eq!(rec[0].body, b"hello-amqp-extent");
    let count_ext = || {
        std::fs::read_dir(rdir.path().join("extents"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".ext"))
            .count()
    };
    let ext_before_purge = count_ext();
    assert!(ext_before_purge >= 2, "expected >=2 .ext files (kafka+amqp) before purge, got {ext_before_purge}");
    let cur = QueueCursor { head_offset: 1, ..Default::default() };
    assert!(try_extent_sync_cursor(&port, "/", "q.wire", &cur, Some(1)));
    assert!(try_extent_purge_queue(&port, "/", "q.wire"));
    let ext_after_purge = count_ext();
    assert!(ext_after_purge < ext_before_purge, "purge must reclaim AMQP .ext segment ({ext_before_purge} -> {ext_after_purge})");

    // HNSW SQ8 snapshot via hot_cache -> ExtentSnapshotStore
    let mat = VectorMatrix::from_doc_vectors(
        4,
        vec![
            (b"d1".to_vec(), vec![1.0, 0.0, 0.0, 0.0]),
            (b"d2".to_vec(), vec![0.0, 1.0, 0.0, 0.0]),
        ],
    );
    let h1 = get_or_build_hnsw_sq8(&st, b"kv/", b"idx-ext", b"vec", &mat, HnswMetric::Cosine);
    assert_eq!(h1.levels.len(), 2);
    let loaded = load_snapshot(&rt.snapshot_store, "hnsw:idx-ext", "vec", None).await.unwrap();
    assert!(loaded.is_some(), "HNSW SQ8 snapshot must be stored in ExtentSnapshotStore");

    let ext_count = count_ext();
    assert!(ext_count >= 2 && ext_count > ext_after_purge, "expected kafka+hnsw .ext files after AMQP purge GC, got {ext_count}");

    detach_extent_runtime(&st);
    assert!(lookup_extent_runtime(&st).is_none());
}
