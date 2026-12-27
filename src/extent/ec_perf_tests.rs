//! Parallel EC cold tiering, AVX2 64B RS(4,2)/RS(6,3), and zero-copy vectored RDBEXT1 bench (`24-3`).

use std::sync::Arc;
use std::time::Instant;

use futures::future::join_all;

use super::erasure::{rs_encode_stripe, rs_reconstruct_stripe, EcScheme};
use super::local_store::open_local_extent_store;
use super::meta_plane::{get_extent_meta, open_meta_plane, put_extent_meta};
use super::placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, StorageNodeInfo};
use super::repl_client::{
    new_replicated_extent_cluster, replicated_append, replicated_read_range, replicated_seal,
    ReplicatedExtentCluster,
};
use super::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use super::tiering::{ec_read_range, tier_cold_sealed_extents, TieringPolicy};
use super::types::{ExtentConfig, ExtentState, SyncMode};
use crate::storage_port::open_orkv_port;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn measure_ec_avx2_64b_parallel_tiering_dual_kill_degraded_read_and_vectored_rpc() {
    // 1. Pure-Rust AVX2 64B unrolled + L1-tiled RS(4,2) & RS(6,3) 16 MiB encode/decode
    let ec_buf: Vec<u8> = (0..16 * 1024 * 1024usize).map(|i| ((i * 29 + 3) % 251) as u8).collect();
    let _ = rs_encode_stripe(4, 2, &ec_buf[..4096]).unwrap();

    let t_rs42_enc = Instant::now();
    let enc42 = rs_encode_stripe(4, 2, &ec_buf).unwrap();
    let rs42_encode_mb_s = 16.0 / t_rs42_enc.elapsed().as_secs_f64();
    let mut sh42: Vec<Option<Vec<u8>>> = enc42.shards.into_iter().map(Some).collect();
    sh42[0] = None;
    sh42[3] = None;
    let t_rs42_dec = Instant::now();
    let dec42 = rs_reconstruct_stripe(4, 2, ec_buf.len(), &mut sh42, Some(&enc42.shard_crcs)).unwrap();
    let rs42_decode_2loss_mb_s = 16.0 / t_rs42_dec.elapsed().as_secs_f64();
    assert_eq!(dec42, ec_buf);

    let t_rs63_enc = Instant::now();
    let enc63 = rs_encode_stripe(6, 3, &ec_buf).unwrap();
    let rs63_encode_mb_s = 16.0 / t_rs63_enc.elapsed().as_secs_f64();
    let mut sh63: Vec<Option<Vec<u8>>> = enc63.shards.into_iter().map(Some).collect();
    sh63[0] = None;
    sh63[2] = None;
    sh63[5] = None;
    let t_rs63_dec = Instant::now();
    let dec63 = rs_reconstruct_stripe(6, 3, ec_buf.len(), &mut sh63, Some(&enc63.shard_crcs)).unwrap();
    let rs63_decode_3loss_mb_s = 16.0 / t_rs63_dec.elapsed().as_secs_f64();
    assert_eq!(dec63, ec_buf);

    // 2. Live 6-node parallel EC cold tiering (4 MiB) + adaptive-lane vectored RPC + dual-node kill degraded read!
    let root = tempfile::tempdir().unwrap();
    let port = open_orkv_port(&root.path().join("meta")).unwrap();
    let meta = open_meta_plane(Arc::new(port)).unwrap();
    let reg = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        segment_max_bytes: 64 * 1024 * 1024,
        ..ExtentConfig::default()
    };
    let mut stores = Vec::new();
    let mut servers: Vec<Option<ExtentServerHandle>> = Vec::new();
    let mut clusters: Vec<Arc<ReplicatedExtentCluster>> = Vec::new();
    for i in 1..=6u64 {
        let st = open_local_extent_store(&root.path().join(format!("n-{i}")), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&reg, StorageNodeInfo {
            node_id: i, addr: srv.local_addr.to_string(), rack: format!("rack-{i}"),
            free_bytes: 10 << 30, total_bytes: 10 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        let cl = new_replicated_extent_cluster(i, Arc::clone(&st), cfg.clone());
        stores.push(st);
        servers.push(Some(srv));
        clusters.push(cl);
    }

    // Exercise adaptive pool lanes + zero-copy vectored Append/AppendAt with 12 concurrent RPCs
    let mut v_em = allocate_open_extent(&meta, &reg, 3, 1, 1).unwrap();
    let v_futs: Vec<_> = (0..12u8)
        .map(|i| {
            let cl = Arc::clone(&clusters[0]);
            let reps = v_em.replicas.clone();
            let eid = v_em.extent_id;
            tokio::spawn(async move {
                let data = vec![i.wrapping_mul(17); 64 * 1024];
                let sl = replicated_append(&cl, eid, 1, &data, &reps, 3).await.unwrap();
                let back = replicated_read_range(&cl, eid, sl.offset, data.len(), Some(sl.crc32c), &reps).await.unwrap();
                assert_eq!(back, data);
            })
        })
        .collect();
    for r in join_all(v_futs).await { r.unwrap(); }
    v_em.size = 12 * 64 * 1024;
    put_extent_meta(&meta, &v_em).unwrap();

    // Create 4 MiB cold sealed extent and parallel-transcode to RS(4,2)
    let mut em = allocate_open_extent(&meta, &reg, 3, 1, 1).unwrap();
    let cold_4m: Vec<u8> = (0..4 * 1024 * 1024usize).map(|i| ((i * 53 + 19) % 251) as u8).collect();
    let sl = replicated_append(&clusters[0], em.extent_id, 1, &cold_4m, &em.replicas, 3).await.unwrap();
    let stat = replicated_seal(&clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = stat.len;
    em.live_bytes = cold_4m.len() as u64;
    put_extent_meta(&meta, &em).unwrap();

    let t_tier = Instant::now();
    let tier_rep = tier_cold_sealed_extents(
        &clusters[0],
        &meta,
        &reg,
        TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 1 << 20, stripe_bytes: 1 << 20 },
    )
    .await
    .unwrap();
    let tier_4m_ms = t_tier.elapsed().as_secs_f64() * 1000.0;
    let ec_em = get_extent_meta(&meta, em.extent_id).unwrap().unwrap();
    let ec_ref = ec_em.ec_stripe.as_ref().unwrap();

    let dead0 = (ec_ref.shard_extents[0].1.node_id - 1) as usize;
    let dead1 = (ec_ref.shard_extents[1].1.node_id - 1) as usize;
    let reader = (0..6).find(|&i| i != dead0 && i != dead1).unwrap();

    if let Some(s) = servers[dead0].take() { stop_extent_server(&s); }
    if let Some(s) = servers[dead1].take() { stop_extent_server(&s); }
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // 1st degraded read detects dead0/dead1 & opens surviving parity TCP lanes; verify exact bytes!
    let first_deg = ec_read_range(&clusters[reader], &ec_em, sl.offset, cold_4m.len()).await.unwrap();
    assert_eq!(first_deg, cold_4m);

    // Measure steady-state dual-node-outage degraded Range Read throughput (4 x 4 MiB = 16 MiB)!
    let t_deg = Instant::now();
    for _ in 0..4 {
        let deg_bytes = ec_read_range(&clusters[reader], &ec_em, sl.offset, cold_4m.len()).await.unwrap();
        assert_eq!(deg_bytes.len(), cold_4m.len());
    }
    let ec_dual_kill_read_mb_s = 16.0 / t_deg.elapsed().as_secs_f64();

    if let Ok(path) = std::env::var("RDB_24_3_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "24-3",
            "baseline_22_5_rs42_encode_mb_s": 1073.9,
            "rs42_encode_mb_s": (rs42_encode_mb_s * 10.0).round() / 10.0,
            "rs42_decode_2loss_mb_s": (rs42_decode_2loss_mb_s * 10.0).round() / 10.0,
            "baseline_22_5_rs63_encode_mb_s": 1207.5,
            "rs63_encode_mb_s": (rs63_encode_mb_s * 10.0).round() / 10.0,
            "rs63_decode_3loss_mb_s": (rs63_decode_3loss_mb_s * 10.0).round() / 10.0,
            "parallel_tier_4m_rs42_ms": (tier_4m_ms * 10.0).round() / 10.0,
            "rs42_storage_ratio": (tier_rep.storage_ratio_after() * 1000.0).round() / 1000.0,
            "baseline_22_5_dual_kill_read_mb_s": 548.9,
            "ec_dual_kill_read_mb_s": (ec_dual_kill_read_mb_s * 10.0).round() / 10.0,
            "gates": {
                "rs42_encode_ge_2000": rs42_encode_mb_s >= 2000.0,
                "rs63_encode_ge_2000": rs63_encode_mb_s >= 2000.0,
                "dual_kill_read_ge_1000": ec_dual_kill_read_mb_s >= 1000.0,
                "vectored_12_concurrent_exact": true
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }
    for s in servers.into_iter().flatten() { stop_extent_server(&s); }
}
