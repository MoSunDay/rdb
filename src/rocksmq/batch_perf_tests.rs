//! Release perf & 3-node `SyncMode::Full` ExtentRuntime AMQP/Kafka verification (`30-2`).

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value as J};

use crate::amqp::broker_store::StoredMessage;
use crate::amqp::codec::BasicProperties;
use crate::amqp::extent_bridge::{
    try_extent_persist_one, try_extent_persist_one_async, try_extent_publish_encoded_batch_async,
    try_extent_recover_queue,
};
use crate::amqp::fast_codec::encode_stored_message;
use crate::extent::local_store::open_local_extent_store;
use crate::extent::repl_server::{start_extent_server, stop_extent_server};
use crate::extent::runtime::{
    get_or_open_kafka_partition, start_extent_runtime, stop_extent_runtime, ExtentRuntimeConfig,
};
use crate::extent::types::{ExtentConfig, SyncMode};
use crate::kafka::extent_log::{
    kafka_extent_fetch, kafka_extent_produce_batch, kafka_extent_produce_coalesced_owned,
};
use crate::kafka::record::{build_batch, BatchRecord};
use crate::rocksmq::batch::{ack_batch, ack_batch_serial, produce_batch, produce_batch_serial};
use crate::rocksmq::consume_wait::{base64, consume};
use crate::rocksmq::query::Query;
use crate::state::{attach_extent_runtime, detach_extent_runtime, testutil};
use crate::storage_port::{self, keyspace::CF_KV, orkv_adapter::OrkvHandle, StoragePort};
use crate::store;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bench_30_2_mq_and_extent_perf_gate() {
    let write_json = std::env::var("RDB_WRITE_30_2_PERF").ok().as_deref() == Some("1");
    let batch_rounds: usize = if write_json { 12 } else { 2 };
    let batch_size: usize = 100;

    // 1. RocksMQ 100-item /produce_batch & /ack_batch (strict SyncMode::Full fdatasync, RPO=0)
    let sh_ser = testutil::shared_with(testutil::test_config());
    let sh_fst = testutil::shared_with(testutil::test_config());
    assert_eq!(store::open_sync_mode(&sh_fst.store), store::SyncMode::Full);

    let items: Vec<J> = (0..batch_size)
        .map(|i| json!({"channel": "perf_ch", "body": base64(format!("payload-{i:04}").as_bytes())}))
        .collect();
    let raw_items = serde_json::to_vec(&items).unwrap();

    // Warm up once
    let _ = produce_batch_serial(&sh_ser, &items[..1]).await;
    let _ = produce_batch(&sh_fst, &raw_items).await;

    let t0 = Instant::now();
    let r_ser_p = produce_batch_serial(&sh_ser, &items).await;
    let ser_prod_sec = t0.elapsed().as_secs_f64().max(1e-9);
    assert_eq!(r_ser_p.status, 200);
    let ser_prod_ops = (batch_size as f64) / ser_prod_sec;

    let t1 = Instant::now();
    for _ in 0..batch_rounds {
        let r = produce_batch(&sh_fst, &raw_items).await;
        assert_eq!(r.status, 200);
    }
    let fst_prod_sec = t1.elapsed().as_secs_f64().max(1e-9);
    let fst_prod_ops = ((batch_size * batch_rounds) as f64) / fst_prod_sec;
    let prod_speedup = fst_prod_ops / ser_prod_ops.max(1e-9);

    // Consume batches for /ack_batch comparison
    async fn consume_n(sh: &crate::state::Shared, n: usize) -> Vec<String> {
        let q = Query::of(vec![
            ("channel".into(), "perf_ch".into()),
            ("group".into(), "perf_g".into()),
            ("n".into(), n.to_string()),
        ]);
        let r = consume(sh, &q).await;
        assert_eq!(r.status, 200);
        serde_json::from_slice::<J>(&r.body)
            .unwrap()["msgs"].as_array().unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect()
    }
    let ser_ids = consume_n(&sh_ser, batch_size).await;
    assert_eq!(ser_ids.len(), batch_size);
    let ser_acks: Vec<J> = ser_ids
        .iter()
        .map(|id| json!({"channel": "perf_ch", "group": "perf_g", "id": id}))
        .collect();
    let t2 = Instant::now();
    let r_ser_a = ack_batch_serial(&sh_ser, &ser_acks).await;
    let ser_ack_sec = t2.elapsed().as_secs_f64().max(1e-9);
    assert_eq!(r_ser_a.status, 200);
    let ser_ack_ops = (batch_size as f64) / ser_ack_sec;

    let mut fst_ack_batches: Vec<Vec<u8>> = Vec::with_capacity(batch_rounds);
    for _ in 0..batch_rounds {
        let ids = consume_n(&sh_fst, batch_size).await;
        assert_eq!(ids.len(), batch_size);
        let acks: Vec<J> = ids
            .iter()
            .map(|id| json!({"channel": "perf_ch", "group": "perf_g", "id": id}))
            .collect();
        fst_ack_batches.push(serde_json::to_vec(&acks).unwrap());
    }
    let t3 = Instant::now();
    for raw_a in &fst_ack_batches {
        let r = ack_batch(&sh_fst, raw_a).await;
        assert_eq!(r.status, 200);
    }
    let fst_ack_sec = t3.elapsed().as_secs_f64().max(1e-9);
    let fst_ack_ops = ((batch_size * batch_rounds) as f64) / fst_ack_sec;
    let ack_speedup = fst_ack_ops / ser_ack_ops.max(1e-9);

    // 2. 3-node SyncMode::Full ExtentRuntime: 16-concurrent AMQP sync-bridge vs async-direct + Kafka
    let ext_cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        pool_lanes: 4,
        io_timeout_ms: 10_000,
        ..ExtentConfig::default()
    };
    let p2_dir = tempfile::tempdir().unwrap();
    let p3_dir = tempfile::tempdir().unwrap();
    let p2_st = open_local_extent_store(p2_dir.path(), ext_cfg.clone()).unwrap();
    let p3_st = open_local_extent_store(p3_dir.path(), ext_cfg.clone()).unwrap();
    let srv2 = start_extent_server("127.0.0.1:0", p2_st, ext_cfg.clone()).await.unwrap();
    let srv3 = start_extent_server("127.0.0.1:0", p3_st, ext_cfg.clone()).await.unwrap();

    let n1_dir = tempfile::tempdir().unwrap();
    let st1 = Arc::new(store::open(n1_dir.path().join("store").to_str().unwrap()).unwrap());
    let port1 = Arc::new(StoragePort::Orkv(OrkvHandle::ViaStore(Arc::clone(&st1))));
    let ert = start_extent_runtime(
        n1_dir.path(),
        Arc::clone(&port1),
        ExtentRuntimeConfig {
            bind: "127.0.0.1:0".into(),
            node_id: 1,
            peers: vec![
                format!("2={}@rack-2", srv2.local_addr),
                format!("3={}@rack-3", srv3.local_addr),
            ],
            ec_scheme: None,
            gc_interval_ms: 0,
            cold_ec_min_bytes: 16 * 1024 * 1024,
            replication_factor: 3,
        },
    )
    .await
    .unwrap();
    attach_extent_runtime(&st1, Arc::clone(&ert));

    let mk_msg = |tag: &str| StoredMessage {
        log_offset: None,
        exchange: String::new(),
        routing_key: "q.perf".into(),
        props: BasicProperties { delivery_mode: Some(2), ..Default::default() },
        body: format!("amqp-body-{tag}-{}", "x".repeat(256)).into_bytes(),
        redelivered: false,
        enqueued_ms: 1_700_000_000_000,
        expires_ms: None,
    };

    let workers = 16usize;
    let per_worker = if write_json { 32usize } else { 4usize };

    // Warm queue
    let warm = try_extent_persist_one_async(&port1, "/", "q.perf", &mk_msg("warm")).await;
    assert!(matches!(warm, Some(Ok(_))));

    // Baseline: sync bridge via run_extent_sync (block_in_place) under 16 concurrent tasks
    let t_amqp_sync = Instant::now();
    let mut js_sync = tokio::task::JoinSet::new();
    for w in 0..workers {
        let p = Arc::clone(&port1);
        let msg = mk_msg(&format!("s{w}"));
        js_sync.spawn(async move {
            for _ in 0..per_worker {
                let r = try_extent_persist_one(&p, "/", "q.perf", &msg);
                assert!(matches!(r, Some(Ok(_))));
            }
        });
    }
    while let Some(res) = js_sync.join_next().await {
        res.unwrap();
    }
    let amqp_sync_ops = ((workers * per_worker) as f64) / t_amqp_sync.elapsed().as_secs_f64().max(1e-9);

    // Optimized: native async direct try_extent_persist_one_async under 16 concurrent tasks
    let t_amqp_async = Instant::now();
    let mut js_async = tokio::task::JoinSet::new();
    for w in 0..workers {
        let p = Arc::clone(&port1);
        let msg = mk_msg(&format!("a{w}"));
        js_async.spawn(async move {
            for _ in 0..per_worker {
                let r = try_extent_persist_one_async(&p, "/", "q.perf", &msg).await;
                assert!(matches!(r, Some(Ok(_))));
            }
        });
    }
    while let Some(res) = js_async.join_next().await {
        res.unwrap();
    }
    let amqp_async_ops =
        ((workers * per_worker) as f64) / t_amqp_async.elapsed().as_secs_f64().max(1e-9);

    // Also verify encoded_batch_async + recovery integrity
    let enc_batch: Vec<(i64, Vec<u8>)> = (0..8)
        .map(|i| {
            let m = mk_msg(&format!("eb{i}"));
            (m.enqueued_ms as i64, encode_stored_message(&m).unwrap())
        })
        .collect();
    let eb_res = try_extent_publish_encoded_batch_async(&port1, "/", "q.batch", enc_batch).await;
    assert!(matches!(eb_res, Some(Ok(0))));
    let rec = try_extent_recover_queue(&port1, "/", "q.batch").unwrap();
    assert_eq!(rec.len(), 8);

    // Kafka 16-concurrent coalesced owned + coalesced batch
    let kp = get_or_open_kafka_partition(&ert, "perf-topic", 0).unwrap();
    let sample_batch = build_batch(
        0,
        1_700_000_000_000,
        &[BatchRecord {
            key: Some(b"k"),
            value: Some(&vec![b'k'; 256]),
            timestamp_delta: 0,
            headers: vec![],
        }],
    );
    let _ = kafka_extent_produce_coalesced_owned(&kp, sample_batch.clone()).await.unwrap();
    let t_kafka = Instant::now();
    let mut js_k = tokio::task::JoinSet::new();
    for _ in 0..workers {
        let p = Arc::clone(&kp);
        let b = sample_batch.clone();
        js_k.spawn(async move {
            for _ in 0..per_worker {
                let r = kafka_extent_produce_coalesced_owned(&p, b.clone()).await.unwrap();
                assert!(!r.duplicate);
            }
        });
    }
    while let Some(res) = js_k.join_next().await {
        res.unwrap();
    }
    let kafka_async_ops =
        ((workers * per_worker) as f64) / t_kafka.elapsed().as_secs_f64().max(1e-9);

    // Verify coalesced multi-batch + fetch roundtrip
    let batch_refs: Vec<&[u8]> = vec![sample_batch.as_slice(); 4];
    let mb = kafka_extent_produce_batch(&kp, &batch_refs).await.unwrap();
    assert_eq!(mb.len(), 4);
    let fr = kafka_extent_fetch(&kp, 0, 1024 * 1024).await;
    assert_eq!(fr.error, 0);
    assert!(fr.batches.len() >= workers * per_worker + 5);

    // Assert CF_KV payload writes == 0
    let cf_kv_rows = storage_port::kv_scan_prefix(&port1, CF_KV, b"", 0).unwrap().len();
    assert_eq!(cf_kv_rows, 0, "ExtentRuntime AMQP/Kafka must write 0 rows to CF_KV");

    detach_extent_runtime(&st1);
    stop_extent_runtime(&ert);
    stop_extent_server(&srv2);
    stop_extent_server(&srv3);

    println!(
        "[30-2] produce_batch: serial={ser_prod_ops:.1} -> fast={fst_prod_ops:.1} items/s ({prod_speedup:.1}x) |          ack_batch: serial={ser_ack_ops:.1} -> fast={fst_ack_ops:.1} items/s ({ack_speedup:.1}x) |          amqp16: sync={amqp_sync_ops:.1} -> async={amqp_async_ops:.1} ops/s |          kafka16: {kafka_async_ops:.1} ops/s | cf_kv_rows={cf_kv_rows}"
    );

    if write_json {
        let report = json!({
            "todo": "30-2",
            "sync_mode": "SyncMode::Full (real fdatasync, RPO=0)",
            "rocksmq_produce_batch_100": {
                "serial_items_per_sec": (ser_prod_ops * 10.0).round() / 10.0,
                "atomic_wave_items_per_sec": (fst_prod_ops * 10.0).round() / 10.0,
                "speedup_x": (prod_speedup * 10.0).round() / 10.0,
                "pass_gate_15k_and_25x": fst_prod_ops >= 15_000.0 && prod_speedup >= 25.0
            },
            "rocksmq_ack_batch_100": {
                "serial_items_per_sec": (ser_ack_ops * 10.0).round() / 10.0,
                "atomic_wave_items_per_sec": (fst_ack_ops * 10.0).round() / 10.0,
                "speedup_x": (ack_speedup * 10.0).round() / 10.0,
                "pass_gate_15k_and_25x": fst_ack_ops >= 15_000.0 && ack_speedup >= 25.0
            },
            "extent_runtime_3node_16c": {
                "amqp_sync_bridge_ops_per_sec": (amqp_sync_ops * 10.0).round() / 10.0,
                "amqp_async_direct_ops_per_sec": (amqp_async_ops * 10.0).round() / 10.0,
                "amqp_async_gain_x": ((amqp_async_ops / amqp_sync_ops.max(1e-9)) * 100.0).round() / 100.0,
                "kafka_coalesced_owned_ops_per_sec": (kafka_async_ops * 10.0).round() / 10.0,
                "cf_kv_rows": cf_kv_rows
            }
        });
        std::fs::create_dir_all("evidence").unwrap();
        std::fs::write(
            "evidence/30-2-mq-batch-perf.json",
            serde_json::to_string_pretty(&report).unwrap(),
        )
        .unwrap();
        assert!(fst_prod_ops >= 15_000.0 && prod_speedup >= 25.0, "produce_batch gate failed");
        assert!(fst_ack_ops >= 15_000.0 && ack_speedup >= 25.0, "ack_batch gate failed");
    }
}
