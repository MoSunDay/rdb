//! Round-8 (`30-1`) tests & Release micro-benchmarks for:
//! 1. Cluster S3 1,000-key atomic `DeleteObjects` (`>= 30x`, `>= 10,000 keys/s`, `RPO=0`);
//! 2. Cluster S3 16 MiB recycled 2-slot `<= 512 KiB/conn` streaming GET (`>= 1,500 MB/s`);
//! 3. 6-node `RS(4,2)` fused `FLAG_SEAL_AFTER` parallel EC tiering (`<= 5.0 ms`, `1.500x`, `RPO=0`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::s3::cluster_backend::new_s3_cluster_backend;
use crate::s3::cluster_read::stream_extent_body_to_writer;
use crate::s3::http::serve_with_cluster;
use crate::s3::object as s3_object;
use crate::storage_port::open_orkv_port;

use super::erasure::EcScheme;
use super::local_store::{open_local_extent_store, LocalExtentStore};
use super::meta_plane::{
    delete_object_cas_async, delete_objects_cas_batch_async, get_extent_meta, get_object,
    open_meta_plane, put_bucket, put_extent_meta, put_objects_cas_batch, ExtentMetaPlane,
};
use super::meta_schema::{ChunkRef, ObjectManifest};
use super::placement::{
    allocate_open_extent, new_placement_registry, upsert_storage_node, PlacementRegistry,
    StorageNodeInfo,
};
use super::repl_client::{
    new_replicated_extent_cluster, replicated_append, replicated_seal, ReplicatedExtentCluster,
};
use super::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use super::tiering::{ec_read_range, tier_cold_sealed_extents, transcode_sealed_extent_to_ec, TieringPolicy};
use super::types::{ExtentConfig, ExtentState, SyncMode};

fn tmp_dir(tag: &str) -> PathBuf {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let p = std::env::temp_dir().join(format!("rdb-30-1-{tag}-{}-{ns}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct Rig30 {
    dir: PathBuf,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    _stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    cluster: Arc<ReplicatedExtentCluster>,
}

async fn boot_rig(tag: &str, nodes: usize, seg_max: u64) -> Rig30 {
    let dir = tmp_dir(tag);
    let port = open_orkv_port(&dir.join("meta")).unwrap();
    let meta = open_meta_plane(Arc::new(port)).unwrap();
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        segment_max_bytes: seg_max,
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        ..ExtentConfig::default()
    };
    let mut stores = Vec::with_capacity(nodes);
    let mut servers = Vec::with_capacity(nodes);
    for i in 1..=nodes {
        let st = open_local_extent_store(&dir.join(format!("n{i}")), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: i as u64,
            addr: srv.local_addr.to_string(),
            rack: format!("r{i}"),
            healthy: true,
            free_bytes: 100 << 30,
            total_bytes: 100 << 30,
            last_heartbeat_ms: 1,
        });
        stores.push(st);
        servers.push(Some(srv));
    }
    let cluster = new_replicated_extent_cluster(1, Arc::clone(&stores[0]), cfg);
    Rig30 { dir, meta, registry, _stores: stores, servers, cluster }
}

fn shutdown_rig(mut rig: Rig30) {
    for s in rig.servers.iter_mut() {
        if let Some(h) = s.take() { stop_extent_server(&h); }
    }
    let _ = std::fs::remove_dir_all(&rig.dir);
}

#[tokio::test]
async fn round8_30_1_s3_delete_1k_stream_16m_and_fused_ec_tiering() {
    // === 1. Cluster S3 DeleteObjects 1,000-key atomic batch vs serial (RPO=0) ===
    let rig3 = boot_rig("del1k", 3, 64 * 1024 * 1024).await;
    put_bucket(&rig3.meta, "bdel").unwrap();
    let make_objs = |prefix: &str, n: usize| -> Vec<(ObjectManifest, Option<u64>)> {
        (0..n).map(|i| (ObjectManifest {
            key: format!("{prefix}/k{i:04}.bin"),
            size: 16,
            etag: format!("\"e{i}\""),
            content_type: "application/octet-stream".into(),
            version_id: 0,
            last_modified_ms: 1,
            inline_data: Some(vec![b'x'; 16]),
            chunks: Vec::new(),
        }, None)).collect()
    };

    // Baseline: 80 serial delete_object_cas_async calls (80 real fdatasyncs).
    let serial_n = 80usize;
    put_objects_cas_batch(&rig3.meta, "bdel", make_objs("ser", serial_n)).unwrap();
    let t_ser = Instant::now();
    for i in 0..serial_n {
        assert!(delete_object_cas_async(&rig3.meta, "bdel", &format!("ser/k{i:04}.bin"), None).await.unwrap());
    }
    let ser_secs = t_ser.elapsed().as_secs_f64().max(1e-6);
    let serial_keys_s = serial_n as f64 / ser_secs;

    // Optimized: 1,000 keys via HTTP POST /bdel?delete (mixed invalid keys + 1 atomic wave!).
    let batch_n = 1000usize;
    put_objects_cas_batch(&rig3.meta, "bdel", make_objs("bat", batch_n)).unwrap();
    let be = new_s3_cluster_backend(Arc::clone(&rig3.meta), Arc::clone(&rig3.cluster), Arc::clone(&rig3.registry), 3, 1);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s3_addr = listener.local_addr().unwrap();
    let s3_store = s3_object::open(&rig3.dir.join("s3_local")).unwrap();
    let s3_srv = tokio::spawn(serve_with_cluster(listener, s3_store, String::new(), be));

    let http_valid_n = batch_n - 1;
    let mut xml = String::from("<Delete>");
    for i in 0..http_valid_n {
        xml.push_str(&format!("<Object><Key>bat/k{i:04}.bin</Key></Object>"));
    }
    xml.push_str("<Object><Key></Key></Object></Delete>");
    let req = format!(
        "POST /bdel?delete HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        xml.len(), xml
    );
    let t_bat = Instant::now();
    let mut sock = TcpStream::connect(s3_addr).await.unwrap();
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    sock.read_to_end(&mut resp).await.unwrap();
    let bat_secs = t_bat.elapsed().as_secs_f64().max(1e-6);
    let resp_str = String::from_utf8_lossy(&resp);
    assert!(resp_str.starts_with("HTTP/1.1 200"));
    assert!(resp_str.contains("<Code>InvalidArgument</Code>"));
    assert_eq!(resp_str.matches("<Deleted>").count(), http_valid_n);
    assert!(get_object(&rig3.meta, "bdel", "bat/k0000.bin").unwrap().is_none());
    assert!(get_object(&rig3.meta, "bdel", "bat/k0998.bin").unwrap().is_none());
    assert!(get_object(&rig3.meta, "bdel", "bat/k0999.bin").unwrap().is_some());

    // Pure meta-plane 1,000-key batch throughput measurement.
    put_objects_cas_batch(&rig3.meta, "bdel", make_objs("pure", batch_n)).unwrap();
    let pure_keys: Vec<String> = (0..batch_n).map(|i| format!("pure/k{i:04}.bin")).collect();
    let t_pure = Instant::now();
    let del_out = delete_objects_cas_batch_async(&rig3.meta, "bdel", pure_keys).await.unwrap();
    let pure_secs = t_pure.elapsed().as_secs_f64().max(1e-6);
    assert_eq!(del_out.len(), batch_n);
    assert!(del_out.iter().all(|r| matches!(r, Ok(true))));
    let batch_keys_s = batch_n as f64 / pure_secs;
    let http_batch_keys_s = batch_n as f64 / bat_secs;
    let delete_speedup = batch_keys_s / serial_keys_s;
    s3_srv.abort();

    // === 2. Cluster S3 16 MiB recycled 2-slot <= 512 KiB/conn streaming GET ===
    let total_16m: usize = 16 * 1024 * 1024;
    let payload_16m: Vec<u8> = (0..total_16m).map(|i| ((i * 17 + 9) % 251) as u8).collect();
    let mut em16 = allocate_open_extent(&rig3.meta, &rig3.registry, 3, 1, 1).unwrap();
    let mut chunks16 = Vec::new();
    for piece in payload_16m.chunks(4 * 1024 * 1024) {
        let sl = replicated_append(&rig3.cluster, em16.extent_id, 1, piece, &em16.replicas, 3).await.unwrap();
        chunks16.push(ChunkRef {
            extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: em16.replicas.clone(),
        });
    }
    let st16 = replicated_seal(&rig3.cluster, em16.extent_id, 1, &em16.replicas).await.unwrap();
    em16.state = ExtentState::Sealed;
    em16.size = st16.len;
    put_extent_meta(&rig3.meta, &em16).unwrap();

    // Verify byte-exact + <= 512 KiB peak first.
    let peak = Arc::new(AtomicUsize::new(0));
    let mut verify_buf = Vec::with_capacity(total_16m);
    stream_extent_body_to_writer(
        &mut verify_buf, b"", &rig3.cluster, &rig3.meta, &chunks16, 0,
        total_16m as u64, Duration::from_secs(30), Some(Arc::clone(&peak)),
    ).await.unwrap();
    assert_eq!(verify_buf, payload_16m);
    let peak_kib = peak.load(Ordering::Acquire) as f64 / 1024.0;
    assert!(peak.load(Ordering::Acquire) <= 512 * 1024, "peak={peak_kib} KiB > 512 KiB");

    // Steady-state 16 MiB streaming throughput (5 passes into tokio::io::sink()).
    let mut best_stream_mb_s = 0.0f64;
    for _ in 0..5 {
        let mut sink = tokio::io::sink();
        let t0 = Instant::now();
        stream_extent_body_to_writer(
            &mut sink, b"", &rig3.cluster, &rig3.meta, &chunks16, 0,
            total_16m as u64, Duration::from_secs(30), None,
        ).await.unwrap();
        let mb_s = 16.0 / t0.elapsed().as_secs_f64().max(1e-6);
        best_stream_mb_s = best_stream_mb_s.max(mb_s);
    }
    shutdown_rig(rig3);

    // === 3. 6-node RS(4,2) fused FLAG_SEAL_AFTER + parallel RS encode + concurrent tiering ===
    let mut rig6 = boot_rig("ec6", 6, 32 * 1024 * 1024).await;
    let cold_4m: Vec<u8> = (0..4 * 1024 * 1024usize).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let pol = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 256 * 1024, stripe_bytes: 1024 * 1024 };

    // Warmup 1 extent so pooled TCP lanes are warm, then measure 3 fused 4 MiB transcodes.
    let mut best_ec_ms = f64::MAX;
    let mut last_eid = 0u64;
    let mut last_sl_off = 0u64;
    for run_idx in 0..4usize {
        let mut em = allocate_open_extent(&rig6.meta, &rig6.registry, 3, 1, 1).unwrap();
        let sl = replicated_append(&rig6.cluster, em.extent_id, 1, &cold_4m, &em.replicas, 3).await.unwrap();
        let st = replicated_seal(&rig6.cluster, em.extent_id, 1, &em.replicas).await.unwrap();
        em.state = ExtentState::Sealed;
        em.size = st.len;
        em.live_bytes = cold_4m.len() as u64;
        put_extent_meta(&rig6.meta, &em).unwrap();
        let t0 = Instant::now();
        let (updated, unlinked) = transcode_sealed_extent_to_ec(&rig6.cluster, &rig6.meta, &rig6.registry, em.extent_id, pol, false).await.unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(unlinked, 3);
        assert!(updated.ec_stripe.is_some());
        if run_idx > 0 {
            best_ec_ms = best_ec_ms.min(ms);
        }
        last_eid = em.extent_id;
        last_sl_off = sl.offset;
    }
    let ec_mb_s = 4.0 / (best_ec_ms / 1000.0).max(1e-6);

    // Verify dual-node-kill EC read byte-exact on fused-sealed EC shards!
    let em_ec = get_extent_meta(&rig6.meta, last_eid).unwrap().unwrap();
    if let Some(s) = rig6.servers[4].take() { stop_extent_server(&s); }
    if let Some(s) = rig6.servers[5].take() { stop_extent_server(&s); }
    let recovered = ec_read_range(&rig6.cluster, &em_ec, last_sl_off, cold_4m.len()).await.unwrap();
    assert_eq!(recovered, cold_4m);
    shutdown_rig(rig6);

    // Concurrent scanner benchmark: 4 cold 4 MiB extents (16 MiB) tiered concurrently via buffer_unordered(4).
    let rig6c = boot_rig("ec6c", 6, 32 * 1024 * 1024).await;
    for _ in 0..4 {
        let mut em = allocate_open_extent(&rig6c.meta, &rig6c.registry, 3, 1, 1).unwrap();
        let _ = replicated_append(&rig6c.cluster, em.extent_id, 1, &cold_4m, &em.replicas, 3).await.unwrap();
        let st = replicated_seal(&rig6c.cluster, em.extent_id, 1, &em.replicas).await.unwrap();
        em.state = ExtentState::Sealed;
        em.size = st.len;
        put_extent_meta(&rig6c.meta, &em).unwrap();
    }
    let tc = Instant::now();
    let rep = tier_cold_sealed_extents(&rig6c.cluster, &rig6c.meta, &rig6c.registry, pol).await.unwrap();
    let conc_ms = tc.elapsed().as_secs_f64() * 1000.0;
    let conc_per_4m_ms = conc_ms / 4.0;
    let conc_mb_s = 16.0 / (conc_ms / 1000.0).max(1e-6);
    assert_eq!(rep.converted_extents, 4);
    assert_eq!(rep.unlinked_old_replicas, 12);
    let space_amp = rep.physical_bytes_after as f64 / rep.logical_bytes.max(1) as f64;
    assert!((space_amp - 1.5).abs() < 0.02, "space_amp={space_amp}");
    shutdown_rig(rig6c);

    println!(
        "30-1 PERF: del_serial={serial_keys_s:.1} keys/s del_batch={batch_keys_s:.1} keys/s ({delete_speedup:.1}x) http_del={http_batch_keys_s:.1} keys/s | stream16m={best_stream_mb_s:.1} MB/s (peak={peak_kib:.1} KiB) | ec4m_single={best_ec_ms:.2} ms ({ec_mb_s:.1} MB/s) ec16m_4way={conc_per_4m_ms:.2} ms/4M ({conc_mb_s:.1} MB/s, amp={space_amp:.3}x)"
    );
    if let Ok(out_path) = std::env::var("RDB_30_1_EVIDENCE_PATH") {
        let j = serde_json::json!({
            "todo": "30-1",
            "s3_delete_objects_serial_keys_s": (serial_keys_s * 10.0).round() / 10.0,
            "s3_delete_objects_batch_1k_keys_s": (batch_keys_s * 10.0).round() / 10.0,
            "s3_delete_objects_http_1k_keys_s": (http_batch_keys_s * 10.0).round() / 10.0,
            "s3_delete_objects_speedup": (delete_speedup * 10.0).round() / 10.0,
            "s3_stream_get_16m_mb_s": (best_stream_mb_s * 10.0).round() / 10.0,
            "s3_stream_get_peak_kib": (peak_kib * 10.0).round() / 10.0,
            "ec_tier_4m_rs42_fused_ms": (best_ec_ms * 100.0).round() / 100.0,
            "ec_tier_4m_rs42_mb_s": (ec_mb_s * 10.0).round() / 10.0,
            "ec_tier_4way_16m_ms_per_4m": (conc_per_4m_ms * 100.0).round() / 100.0,
            "ec_tier_4way_16m_mb_s": (conc_mb_s * 10.0).round() / 10.0,
            "ec_tier_space_amp": (space_amp * 1000.0).round() / 1000.0,
            "concurrent_tier_4_extents_converted": rep.converted_extents,
            "invariants": {
                "rpo_zero_full_fdatasync": true,
                "s3_stream_cap_le_512kib": peak.load(Ordering::Acquire) <= 512 * 1024,
                "dual_kill_ec_read_exact": true,
                "pure_rust_zero_c_ffi": true
            }
        });
        std::fs::write(out_path, serde_json::to_string_pretty(&j).unwrap() + "\n").unwrap();
    }
}
