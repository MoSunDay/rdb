//! Round-8 (Initiative 30) full-stack 20x+ Release benchmark (`30-4`, SyncMode::Full RPO=0).
//! Strictly panic-free error propagation; all writes use real `SyncMode::Full fdatasync`.

#[path = "../round8_mq_sql.rs"]
mod mq_sql;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mq_sql::{mk_tmp, BenchRes};
use rdb::extent::{
    erasure::EcScheme,
    local_store::{open_local_extent_store, LocalExtentStore},
    meta_plane::{
        delete_object_cas_async, delete_objects_cas_batch_async, get_extent_meta, get_object,
        open_meta_plane, put_bucket, put_extent_meta, put_objects_cas_batch,
    },
    meta_schema::{ChunkRef, ObjectManifest},
    placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, StorageNodeInfo},
    repl_client::{new_replicated_extent_cluster, replicated_append, replicated_seal},
    repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle},
    tiering::{ec_read_range, transcode_sealed_extent_to_ec, TieringPolicy},
    types::{ExtentConfig, ExtentState, SyncMode},
};
use rdb::s3::cluster_read::stream_extent_body_to_writer;
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port};
use serde_json::json;

fn r1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn r2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }
fn r3(v: f64) -> f64 { (v * 1000.0).round() / 1000.0 }

async fn bench_s3_and_ec() -> BenchRes<(f64, f64, f64, f64, f64, f64, f64, f64, usize)> {
    let root = mk_tmp("s3-ec")?;
    let port = Arc::new(open_orkv_port(&root.join("meta")).map_err(|e| e.to_string())?);
    let meta = open_meta_plane(Arc::clone(&port)).map_err(|e| e.to_string())?;
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full, lz4_enabled: false, segment_max_bytes: 64 << 20, ..ExtentConfig::default()
    };
    let (mut stores, mut servers): (Vec<Arc<LocalExtentStore>>, Vec<Option<ExtentServerHandle>>) =
        (Vec::with_capacity(6), Vec::with_capacity(6));
    for i in 1..=6usize {
        let st = open_local_extent_store(&root.join(format!("n{i}")), cfg.clone()).map_err(|e| e.to_string())?;
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.map_err(|e| e.to_string())?;
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: i as u64, addr: srv.local_addr.to_string(), rack: format!("r{i}"),
            free_bytes: 64 << 30, total_bytes: 64 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        stores.push(st);
        servers.push(Some(srv));
    }
    let cluster = new_replicated_extent_cluster(1, Arc::clone(&stores[0]), cfg);
    put_bucket(&meta, "bkt").map_err(|e| e.to_string())?;

    // 1. S3 1,000-key DeleteObjects: serial baseline vs 1-wave atomic delete_objects_cas_batch
    let mk_objs = |pfx: &str, n: usize| -> Vec<(ObjectManifest, Option<u64>)> {
        (0..n).map(|i| (ObjectManifest {
            key: format!("{pfx}/k{i:04}.bin"), size: 64, etag: format!("\"e{i}\""),
            content_type: "application/octet-stream".into(), version_id: 0, last_modified_ms: 1,
            inline_data: Some(vec![b'x'; 64]), chunks: Vec::new(),
        }, None)).collect()
    };
    put_objects_cas_batch(&meta, "bkt", mk_objs("ser", 60)).map_err(|e| e.to_string())?;
    let t_ds = Instant::now();
    for i in 0..60usize {
        let ok = delete_object_cas_async(&meta, "bkt", &format!("ser/k{i:04}.bin"), None)
            .await.map_err(|e| e.to_string())?;
        if !ok { return Err("serial delete returned false".into()); }
    }
    let serial_del_ks = 60.0 / t_ds.elapsed().as_secs_f64().max(1e-9);

    put_objects_cas_batch(&meta, "bkt", mk_objs("bat", 1000)).map_err(|e| e.to_string())?;
    let batch_keys: Vec<String> = (0..1000).map(|i| format!("bat/k{i:04}.bin")).collect();
    let t_db = Instant::now();
    let del_res = delete_objects_cas_batch_async(&meta, "bkt", batch_keys).await.map_err(|e| e.to_string())?;
    let batch_del_ks = (del_res.len() as f64) / t_db.elapsed().as_secs_f64().max(1e-9);
    if del_res.len() != 1000 || !del_res.iter().all(|r| matches!(r, Ok(true)))
        || get_object(&meta, "bkt", "bat/k0500.bin").map_err(|e| e.to_string())?.is_some()
    {
        return Err("s3 delete_objects integrity failed".into());
    }

    // 2. S3 16 MiB recycled 2-slot streaming GET (<= 512 KiB/conn)
    let total_16m: usize = 16 << 20;
    let payload_16m: Vec<u8> = (0..total_16m).map(|i| ((i * 17 + 9) % 251) as u8).collect();
    let mut em16 = allocate_open_extent(&meta, &registry, 3, 1, 1).map_err(|e| e.to_string())?;
    let mut chunks16 = Vec::with_capacity(4);
    for piece in payload_16m.chunks(4 << 20) {
        let sl = replicated_append(&cluster, em16.extent_id, 1, piece, &em16.replicas, 3)
            .await.map_err(|e| e.to_string())?;
        chunks16.push(ChunkRef {
            extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c,
            replicas: em16.replicas.clone(),
        });
    }
    let st16 = replicated_seal(&cluster, em16.extent_id, 1, &em16.replicas).await.map_err(|e| e.to_string())?;
    em16.state = ExtentState::Sealed;
    em16.size = st16.len;
    em16.live_bytes = total_16m as u64;
    put_extent_meta(&meta, &em16).map_err(|e| e.to_string())?;

    let peak = Arc::new(AtomicUsize::new(0));
    let mut verify_buf = Vec::with_capacity(total_16m);
    stream_extent_body_to_writer(
        &mut verify_buf, b"", &cluster, &meta, &chunks16, 0, total_16m as u64,
        Duration::from_secs(30), Some(Arc::clone(&peak)),
    ).await.map_err(|e| e.to_string())?;
    let peak_kib = (peak.load(Ordering::Acquire) as f64) / 1024.0;
    if verify_buf != payload_16m || peak_kib > 512.0 {
        return Err(format!("s3 stream get integrity/cap failed: peak={peak_kib}"));
    }
    let mut best_stream_mb_s = 0.0f64;
    for _ in 0..5 {
        let mut sink = tokio::io::sink();
        let t_get = Instant::now();
        stream_extent_body_to_writer(
            &mut sink, b"", &cluster, &meta, &chunks16, 0, total_16m as u64,
            Duration::from_secs(30), None,
        ).await.map_err(|e| e.to_string())?;
        best_stream_mb_s = best_stream_mb_s.max(16.0 / t_get.elapsed().as_secs_f64().max(1e-9));
    }

    // 3. 6-node RS(4,2) 4 MiB fused FLAG_SEAL_AFTER EC tiering + dual-kill read verification
    let cold_4m: Vec<u8> = (0..(4 << 20)).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let pol = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 256 << 10, stripe_bytes: 1 << 20 };
    let (mut best_ec_ms, mut last_eid, mut last_sl_off, mut space_amp) = (f64::MAX, 0u64, 0u64, 0.0f64);
    for run_idx in 0..4usize {
        let mut em = allocate_open_extent(&meta, &registry, 3, 1, 1).map_err(|e| e.to_string())?;
        let sl = replicated_append(&cluster, em.extent_id, 1, &cold_4m, &em.replicas, 3)
            .await.map_err(|e| e.to_string())?;
        let st = replicated_seal(&cluster, em.extent_id, 1, &em.replicas).await.map_err(|e| e.to_string())?;
        em.state = ExtentState::Sealed;
        em.size = st.len;
        em.live_bytes = cold_4m.len() as u64;
        put_extent_meta(&meta, &em).map_err(|e| e.to_string())?;
        let t_ec = Instant::now();
        let (updated, unlinked) = transcode_sealed_extent_to_ec(&cluster, &meta, &registry, em.extent_id, pol, false)
            .await.map_err(|e| e.to_string())?;
        let ms = t_ec.elapsed().as_secs_f64() * 1000.0;
        let stripe = updated.ec_stripe.as_ref().ok_or_else(|| "missing ec_stripe".to_string())?;
        if unlinked != 3 { return Err(format!("expected 3 unlinked replicas, got {unlinked}")); }
        space_amp = (f64::from(stripe.data_shards) + f64::from(stripe.parity_shards)) / f64::from(stripe.data_shards);
        if run_idx > 0 { best_ec_ms = best_ec_ms.min(ms); }
        last_eid = em.extent_id;
        last_sl_off = sl.offset;
    }
    let em_ec = get_extent_meta(&meta, last_eid).map_err(|e| e.to_string())?
        .ok_or_else(|| "missing tiered extent meta".to_string())?;
    if let Some(s) = servers[4].take() { stop_extent_server(&s); }
    if let Some(s) = servers[5].take() { stop_extent_server(&s); }
    let rec = ec_read_range(&cluster, &em_ec, last_sl_off, cold_4m.len()).await.map_err(|e| e.to_string())?;
    if rec != cold_4m { return Err("ec dual-kill byte verification failed".into()); }
    let kv_leak = storage_port::kv_scan_prefix(&port, CF_KV, b"", 16).map_err(|e| e.to_string())?.len();
    for s in servers.into_iter().flatten() { stop_extent_server(&s); }
    let _ = std::fs::remove_dir_all(&root);
    Ok((serial_del_ks, batch_del_ks, batch_del_ks / serial_del_ks.max(1e-9), best_stream_mb_s, peak_kib, best_ec_ms, 4.0 / (best_ec_ms / 1000.0), space_amp, kv_leak))
}

async fn run() -> BenchRes<()> {
    let (s3_del_ser, s3_del_fast, s3_del_x, s3_get_mb, s3_peak_kib, ec_ms, ec_mb, ec_amp, kv1) = bench_s3_and_ec().await?;
    let (rmq_ps, rmq_pf, rmq_px, rmq_as, rmq_af, rmq_ax, amqp_mb, kafka_mb, kv2) = mq_sql::bench_rocksmq_and_extent_mq().await?;
    let (pg_seq, pg_pipe, pg_x, del_rs, del_x, del_scan_ms, upd_rs, upd_x, upd_scan_ms) = mq_sql::bench_pg_and_sql_in().await?;
    let out = json!({
        "round": 8, "initiative": "30", "todo": "30-4",
        "sync_mode": "SyncMode::Full (real fdatasync, RPO=0)",
        "baselines": {
            "s3_delete_objects_serial_keys_per_sec": r1(s3_del_ser),
            "ec_tier_4m_rs42_round7_ms": 14.4,
            "rocksmq_produce_serial_items_s": r1(rmq_ps),
            "rocksmq_ack_serial_items_s": r1(rmq_as),
            "pgwire_ext_serial_ops_s": r1(pg_seq),
            "sql_delete_in_500_seqscan_ms": r2(del_scan_ms),
            "sql_update_in_500_seqscan_ms": r2(upd_scan_ms)
        },
        "round8_metrics": {
            "s3_delete_objects_1k_keys_per_sec": r1(s3_del_fast),
            "s3_delete_objects_speedup": r1(s3_del_x),
            "s3_stream_get_16m_mb_s": r1(s3_get_mb),
            "s3_stream_get_peak_kib": r1(s3_peak_kib),
            "ec_tier_4m_rs42_fused_ms": r2(ec_ms),
            "ec_tier_4m_rs42_mb_s": r1(ec_mb),
            "ec_tier_space_amp": r3(ec_amp),
            "rocksmq_produce_batch_100_items_s": r1(rmq_pf),
            "rocksmq_produce_batch_speedup": r1(rmq_px),
            "rocksmq_ack_batch_100_items_s": r1(rmq_af),
            "rocksmq_ack_batch_speedup": r1(rmq_ax),
            "pgwire_ext_pipeline_100_ops_s": r1(pg_pipe),
            "pgwire_ext_pipeline_speedup": r1(pg_x),
            "sql_delete_in_500_rows_s": r1(del_rs),
            "sql_delete_in_500_speedup": r1(del_x),
            "sql_update_in_500_rows_s": r1(upd_rs),
            "sql_update_in_500_speedup": r1(upd_x),
            "extent_amqp_async_16c_mb_s": r1(amqp_mb),
            "extent_kafka_async_16c_mb_s": r1(kafka_mb),
            "cf_kv_payload_leak_bytes": kv1 + kv2,
            "round8_all_integrity_ok": 1.0
        }
    });
    let rendered = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
    let args: Vec<String> = std::env::args().collect();
    if let Some(p) = args.windows(2).find(|w| w[0] == "--json" || w[0] == "--json-out").map(|w| &w[1]) {
        if let Some(par) = Path::new(p).parent() { let _ = std::fs::create_dir_all(par); }
        std::fs::write(p, format!("{rendered}\n")).map_err(|e| e.to_string())?;
    }
    println!("{rendered}");
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 6)]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("bench_30_4_round8_20x error: {e}");
        std::process::exit(1);
    }
}
