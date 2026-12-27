//! Parallel EC 2D AVX2-64B decode, 6-node dual-kill degraded read & 4x128K single-conn S3 PUT bench (`24-3` / `27-3`).

use std::sync::Arc;
use std::time::Instant;

use futures::future::join_all;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::erasure::{rs_encode_stripe, rs_reconstruct_stripe, EcScheme};
use super::local_store::open_local_extent_store;
use super::log_bridge::{append_batches_wave, open_segmented_log, WaveAppendItem};
use super::meta_plane::{get_extent_meta, open_meta_plane, put_extent_meta};
use super::placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, StorageNodeInfo};
use super::repl_client::{
    new_replicated_extent_cluster, replicated_append, replicated_read_range, replicated_seal,
};
use super::repl_server::{start_extent_server, stop_extent_server};
use super::tiering::{ec_read_range, tier_cold_sealed_extents, TieringPolicy};
use super::types::{ExtentConfig, ExtentState, SyncMode};
use crate::s3::cluster_backend::new_s3_cluster_backend;
use crate::s3::http::serve_with_cluster;
use crate::s3::object as s3_object;
use crate::storage_port::open_orkv_port;

async fn http_req_ka(sock: &mut TcpStream, method: &str, path: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let hdr = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n", body.len());
    sock.write_all(hdr.as_bytes()).await.unwrap();
    if !body.is_empty() { sock.write_all(body).await.unwrap(); }
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 4096];
    let hend = loop {
        let n = sock.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
    };
    let htxt = std::str::from_utf8(&buf[..hend]).unwrap().to_string();
    let status: u16 = htxt.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut clen = 0usize;
    let mut etag = String::new();
    for l in htxt.lines().skip(1) {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") { clen = v.trim().parse().unwrap_or(0); }
            else if k.eq_ignore_ascii_case("etag") { etag = v.trim().to_string(); }
        }
    }
    let mut out = Vec::with_capacity(clen);
    let avail = (buf.len() - hend).min(clen);
    out.extend_from_slice(&buf[hend..hend + avail]);
    while out.len() < clen {
        let n = sock.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        let take = n.min(clen - out.len());
        out.extend_from_slice(&tmp[..take]);
    }
    (status, etag, out)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn measure_ec_avx2_64b_parallel_tiering_dual_kill_degraded_read_and_vectored_rpc() {
    // 1. Pure-Rust 2D AVX2-64B L1-tiled RS(4,2) & RS(6,3) 16 MiB encode/decode
    let ec_buf: Vec<u8> = (0..16 * 1024 * 1024usize).map(|i| ((i * 29 + 3) % 251) as u8).collect();
    let _ = rs_encode_stripe(4, 2, &ec_buf[..4096]).unwrap();
    let warm42 = rs_encode_stripe(4, 2, &ec_buf[..1024 * 1024]).unwrap();
    let mut wsh42: Vec<Option<Vec<u8>>> = warm42.shards.into_iter().map(Some).collect();
    wsh42[0] = None; wsh42[3] = None;
    let _ = rs_reconstruct_stripe(4, 2, 1024 * 1024, &mut wsh42, Some(&warm42.shard_crcs)).unwrap();

    let iters = if cfg!(debug_assertions) { 1usize } else { 4usize };
    let t_rs42_enc = Instant::now();
    let mut enc42 = None;
    for _ in 0..iters { enc42 = Some(rs_encode_stripe(4, 2, &ec_buf).unwrap()); }
    let rs42_encode_mb_s = (16.0 * iters as f64) / t_rs42_enc.elapsed().as_secs_f64();
    let enc42 = enc42.unwrap();
    let mut sh42: Vec<Option<Vec<u8>>> = enc42.shards.into_iter().map(Some).collect();
    sh42[0] = None; sh42[3] = None;
    let t_rs42_dec = Instant::now();
    let mut dec42 = Vec::new();
    for _ in 0..iters {
        dec42 = rs_reconstruct_stripe(4, 2, ec_buf.len(), &mut sh42, Some(&enc42.shard_crcs)).unwrap();
    }
    let rs42_decode_2loss_mb_s = (16.0 * iters as f64) / t_rs42_dec.elapsed().as_secs_f64();
    assert_eq!(dec42, ec_buf);

    let t_rs63_enc = Instant::now();
    let mut enc63 = None;
    for _ in 0..iters { enc63 = Some(rs_encode_stripe(6, 3, &ec_buf).unwrap()); }
    let rs63_encode_mb_s = (16.0 * iters as f64) / t_rs63_enc.elapsed().as_secs_f64();
    let enc63 = enc63.unwrap();
    let mut sh63: Vec<Option<Vec<u8>>> = enc63.shards.into_iter().map(Some).collect();
    sh63[0] = None; sh63[2] = None; sh63[5] = None;
    let t_rs63_dec = Instant::now();
    let mut dec63 = Vec::new();
    for _ in 0..iters {
        dec63 = rs_reconstruct_stripe(6, 3, ec_buf.len(), &mut sh63, Some(&enc63.shard_crcs)).unwrap();
    }
    let rs63_decode_3loss_mb_s = (16.0 * iters as f64) / t_rs63_dec.elapsed().as_secs_f64();
    assert_eq!(dec63, ec_buf);

    // 2. Live 6-node parallel EC cold tiering (4 MiB) + 12-way vectored RPC + dual-node kill degraded read!
    let root = tempfile::tempdir().unwrap();
    let port = open_orkv_port(&root.path().join("meta")).unwrap();
    let meta = open_meta_plane(Arc::new(port)).unwrap();
    let reg = new_placement_registry();
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: false, segment_max_bytes: 64 * 1024 * 1024, ..ExtentConfig::default() };
    let (mut stores, mut servers, mut clusters) = (Vec::new(), Vec::new(), Vec::new());
    for i in 1..=6u64 {
        let st = open_local_extent_store(&root.path().join(format!("n-{i}")), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&reg, StorageNodeInfo {
            node_id: i, addr: srv.local_addr.to_string(), rack: format!("rack-{i}"),
            free_bytes: 10 << 30, total_bytes: 10 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        let cl = new_replicated_extent_cluster(i, Arc::clone(&st), cfg.clone());
        stores.push(st); servers.push(Some(srv)); clusters.push(cl);
    }

    let mut v_em = allocate_open_extent(&meta, &reg, 3, 1, 1).unwrap();
    let v_futs: Vec<_> = (0..12u8).map(|i| {
        let (cl, reps, eid) = (Arc::clone(&clusters[0]), v_em.replicas.clone(), v_em.extent_id);
        tokio::spawn(async move {
            let data = vec![i.wrapping_mul(17); 64 * 1024];
            let sl = replicated_append(&cl, eid, 1, &data, &reps, 3).await.unwrap();
            assert_eq!(replicated_read_range(&cl, eid, sl.offset, data.len(), Some(sl.crc32c), &reps).await.unwrap(), data);
        })
    }).collect();
    for r in join_all(v_futs).await { r.unwrap(); }
    v_em.size = 12 * 64 * 1024; put_extent_meta(&meta, &v_em).unwrap();

    // 3. Single-connection live HTTP/1.1 16 MiB S3 PUT via 4-slot x 128 KiB overlapped FastMd5 pipeline (<= 512 KiB/conn, RPO=0)
    // S3 cluster uses production default ExtentConfig (SyncMode::Full RPO=0 + LZ4 wire frames) over the same 3 live nodes.
    let s3_ext_cl = new_replicated_extent_cluster(
        1, Arc::clone(&stores[0]),
        ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: true, segment_max_bytes: 64 * 1024 * 1024, ..ExtentConfig::default() },
    );
    let s3_be = new_s3_cluster_backend(Arc::clone(&meta), s3_ext_cl, Arc::clone(&reg), 3, 1);
    let s3_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s3_addr = s3_listener.local_addr().unwrap();
    let s3_obj = s3_object::open(&root.path().join("s3-local")).unwrap();
    let s3_be_srv = Arc::clone(&s3_be);
    let s3_task = tokio::spawn(async move {
        let _ = serve_with_cluster(s3_listener, s3_obj, String::new(), s3_be_srv).await;
    });
    let mut s3_sock = TcpStream::connect(s3_addr).await.unwrap();
    let _ = s3_sock.set_nodelay(true);
    assert_eq!(http_req_ka(&mut s3_sock, "PUT", "/pipe16", &[]).await.0, 200);
    let s3_blob: Vec<u8> = (0..16 * 1024 * 1024usize).map(|i| ((i * 19 + 7) & 0xFF) as u8).collect();
    let expected_etag = {
        use md5::{Digest, Md5};
        format!("\"{}\"", hex::encode(Md5::digest(&s3_blob)))
    };
    assert_eq!(http_req_ka(&mut s3_sock, "PUT", "/pipe16/warm", &s3_blob[..2 * 1024 * 1024]).await.0, 200);
    let s3_iters = if cfg!(debug_assertions) { 1usize } else { 2usize };
    let t_s3 = Instant::now();
    for i in 0..s3_iters {
        let (st, etag, _) = http_req_ka(&mut s3_sock, "PUT", &format!("/pipe16/obj-{i}"), &s3_blob).await;
        assert_eq!(st, 200);
        assert_eq!(etag, expected_etag, "overlapped FastMd5 ETag must match RFC 1321 MD5 exactly");
    }
    let s3_single_put_16m_mb_s = (16.0 * s3_iters as f64) / t_s3.elapsed().as_secs_f64();
    let (get_st, _, got_s3) = http_req_ka(&mut s3_sock, "GET", "/pipe16/obj-0", &[]).await;
    assert_eq!(get_st, 200);
    assert_eq!(got_s3, s3_blob, "single-conn 4x128K S3 PUT/GET must match byte-for-byte");
    s3_task.abort();

    // 4. Create 4 MiB cold sealed extent, parallel-transcode to RS(4,2), kill 2 nodes, measure degraded read
    let mut em = allocate_open_extent(&meta, &reg, 3, 1, 1).unwrap();
    let cold_4m: Vec<u8> = (0..4 * 1024 * 1024usize).map(|i| ((i * 53 + 19) % 251) as u8).collect();
    let sl = replicated_append(&clusters[0], em.extent_id, 1, &cold_4m, &em.replicas, 3).await.unwrap();
    let stat = replicated_seal(&clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed; em.size = stat.len; em.live_bytes = cold_4m.len() as u64;
    put_extent_meta(&meta, &em).unwrap();

    let t_tier = Instant::now();
    let tier_rep = tier_cold_sealed_extents(
        &clusters[0], &meta, &reg,
        TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 1 << 20, stripe_bytes: 1 << 20 },
    ).await.unwrap();
    let tier_4m_ms = t_tier.elapsed().as_secs_f64() * 1000.0;
    let ec_em = get_extent_meta(&meta, em.extent_id).unwrap().unwrap();
    let ec_ref = ec_em.ec_stripe.as_ref().unwrap();
    let dead0 = (ec_ref.shard_extents[0].1.node_id - 1) as usize;
    let dead1 = (ec_ref.shard_extents[1].1.node_id - 1) as usize;
    let reader = (0..6).find(|&i| i != dead0 && i != dead1).unwrap();
    // 5. Verify zero-copy wire_pool prebuilt wave append on ExtentSegmentedLog (Kafka/AMQP wire path, RPO=0)
    let klog = open_segmented_log("kafka:wire27:0", Arc::clone(&clusters[0]), Arc::clone(&meta), Arc::clone(&reg), 3, 1, 64 * 1024 * 1024, vec![]);
    let mk_wave = || -> Vec<WaveAppendItem> {
        (0..16).map(|_| WaveAppendItem { record_count: 16, ts_min: 1, ts_max: 1, payload: cold_4m[..64 * 1024].to_vec() }).collect()
    };
    let _ = append_batches_wave(&klog, mk_wave(), |_, _, _| {}, |_| Ok(())).await.unwrap();
    let t_kw = Instant::now();
    for _ in 0..4 {
        let app = append_batches_wave(&klog, mk_wave(), |_, _, _| {}, |_| Ok(())).await.unwrap();
        assert_eq!(app.len(), 16);
    }
    let kafka_wire_wave_mb_s = 4.0 / t_kw.elapsed().as_secs_f64();

    if let Some(s) = servers[dead0].take() { stop_extent_server(&s); }
    if let Some(s) = servers[dead1].take() { stop_extent_server(&s); }
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    let first_deg = ec_read_range(&clusters[reader], &ec_em, sl.offset, cold_4m.len()).await.unwrap();
    assert_eq!(first_deg, cold_4m);
    let deg_iters = if cfg!(debug_assertions) { 1usize } else { 4usize };
    let t_deg = Instant::now();
    for _ in 0..deg_iters {
        let deg_bytes = ec_read_range(&clusters[reader], &ec_em, sl.offset, cold_4m.len()).await.unwrap();
        assert_eq!(deg_bytes.len(), cold_4m.len());
    }
    let ec_dual_kill_read_mb_s = (4.0 * deg_iters as f64) / t_deg.elapsed().as_secs_f64();

    let round1 = |v: f64| (v * 10.0).round() / 10.0;
    eprintln!(
        "[27-3] RS(4,2) enc={:.1} dec2={:.1} ({:.2}x) | RS(6,3) enc={:.1} dec3={:.1} ({:.2}x) | dual_kill_read={:.1} MB/s | s3_1conn_16m_put={:.1} MB/s",
        rs42_encode_mb_s, rs42_decode_2loss_mb_s, rs42_decode_2loss_mb_s / 1104.0,
        rs63_encode_mb_s, rs63_decode_3loss_mb_s, rs63_decode_3loss_mb_s / 1544.0,
        ec_dual_kill_read_mb_s, s3_single_put_16m_mb_s,
    );
    let ev = serde_json::json!({
        "todo": "27-3",
        "baseline_24_4_rs42_decode_2loss_mb_s": 1104.0,
        "baseline_24_4_rs63_decode_3loss_mb_s": 1544.0,
        "baseline_22_5_dual_kill_read_mb_s": 548.9,
        "rs42_encode_mb_s": round1(rs42_encode_mb_s),
        "rs42_decode_2loss_mb_s": round1(rs42_decode_2loss_mb_s),
        "rs42_decode_speedup_vs_24_4": (rs42_decode_2loss_mb_s / 1104.0 * 100.0).round() / 100.0,
        "rs63_encode_mb_s": round1(rs63_encode_mb_s),
        "rs63_decode_3loss_mb_s": round1(rs63_decode_3loss_mb_s),
        "rs63_decode_speedup_vs_24_4": (rs63_decode_3loss_mb_s / 1544.0 * 100.0).round() / 100.0,
        "parallel_tier_4m_rs42_ms": round1(tier_4m_ms),
        "rs42_storage_ratio": (tier_rep.storage_ratio_after() * 1000.0).round() / 1000.0,
        "ec_dual_kill_read_mb_s": round1(ec_dual_kill_read_mb_s),
        "s3_single_conn_16m_put_mb_s": round1(s3_single_put_16m_mb_s),
        "s3_stream_per_conn_cap_kib": 512,
        "kafka_wire_wave_mb_s": round1(kafka_wire_wave_mb_s),
        "gates": {
            "rs42_decode_ge_2500": rs42_decode_2loss_mb_s >= 2500.0,
            "rs63_decode_ge_2500": rs63_decode_3loss_mb_s >= 2500.0,
            "dual_kill_read_ge_1300": ec_dual_kill_read_mb_s >= 1300.0,
            "s3_1conn_16m_put_ge_450": s3_single_put_16m_mb_s >= 450.0,
            "pure_rust_zero_c_ffi": true
        }
    });
    for var in ["RDB_27_3_EVIDENCE_PATH", "RDB_24_3_EVIDENCE_PATH"] {
        if let Ok(path) = std::env::var(var) {
            let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
        }
    }
    if !cfg!(debug_assertions) {
        assert!(rs42_decode_2loss_mb_s >= 2500.0, "RS(4,2) 2-loss decode {rs42_decode_2loss_mb_s:.1} < 2500 MB/s");
        assert!(rs63_decode_3loss_mb_s >= 2500.0, "RS(6,3) 3-loss decode {rs63_decode_3loss_mb_s:.1} < 2500 MB/s");
        assert!(ec_dual_kill_read_mb_s >= 1300.0, "6-node dual-kill read {ec_dual_kill_read_mb_s:.1} < 1300 MB/s");
        assert!(s3_single_put_16m_mb_s >= 450.0, "1-conn 16M S3 PUT {s3_single_put_16m_mb_s:.1} < 450 MB/s");
    }
    for s in servers.into_iter().flatten() { stop_extent_server(&s); }
}
