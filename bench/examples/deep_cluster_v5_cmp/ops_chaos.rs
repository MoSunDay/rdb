//! Online ops P99 jitter (split_midpoint / migrate_region_physical 50MB/s vs unlimited / transfer_leader)
//! and EpochFence 100% brain-split rejection verification.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use orkv_core::CF_KV;
use orkv_lsm::{batch_put, new_write_batch, open_lsm, LsmOptions};
use rdb::cluster_port::{
    orkv_cluster_close, orkv_cluster_dispatch_write, orkv_cluster_fence_epoch,
    orkv_cluster_migrate_region, orkv_cluster_promote_leader, orkv_cluster_split_midpoint,
    orkv_cluster_transfer_leader, OrkvNativeCluster, RegionEpoch, ReplMode,
};
use rdb::storage_port::types::PortError;
use serde_json::{json, Value};

use crate::{boot_n_node_v5, pct_stats, put_one};

fn measure_fg_writes(
    leader: &OrkvNativeCluster,
    key_prefix_byte: u8,
    prefix: &str,
    count: usize,
    payload: &[u8],
) -> Value {
    let mut lats = Vec::with_capacity(count);
    let mut succeeded = 0usize;
    let mut fenced_redirects = 0usize;
    let t0 = Instant::now();
    for i in 0..count {
        let mut key = vec![key_prefix_byte];
        key.extend_from_slice(format!("/{prefix}/{i:05}").as_bytes());
        let mut wb = new_write_batch();
        batch_put(&mut wb, CF_KV, key.clone(), Bytes::copy_from_slice(payload));
        let s0 = Instant::now();
        match orkv_cluster_dispatch_write(leader, wb, Some(&key)) {
            Ok(_) => {
                lats.push(s0.elapsed().as_secs_f64() * 1000.0);
                succeeded += 1;
            }
            Err(PortError::EpochStale { .. }) => {
                fenced_redirects += 1;
            }
            Err(e) => panic!("unexpected fg write error: {e:?}"),
        }
    }
    let mut st = pct_stats(&lats, t0.elapsed().as_secs_f64(), succeeded);
    if let Some(obj) = st.as_object_mut() {
        obj.insert("fenced_redirects".into(), json!(fenced_redirects));
    }
    st
}

pub fn bench_online_ops_and_brainsplit(root: &Path) -> Value {
    // 1. Seed 3-node 4-Region cluster: Region 1 (0x00..0x40) holds ~4 MiB data to migrate;
    //    foreground OLTP writes hit Region 3 (0x90..) on the same node to measure pure I/O P99 jitter.
    let nodes = boot_n_node_v5(root, "ops_lim", 3, 4, ReplMode::SemiSyncQuorumMem, true, 50);
    let leader = &nodes[0];
    let big_val = vec![b'M'; 4096];
    for i in 0..1024usize {
        let mut k = vec![0x10u8];
        k.extend_from_slice(format!("/seed/{i:05}").as_bytes());
        put_one(leader, &k, &big_val);
    }
    let small = vec![b'F'; 256];
    let baseline = measure_fg_writes(leader, 0x90, "fg_base", 150, &small);

    // 2. Online split_region_midpoint on Region 1 under concurrent foreground load
    let l_split = Arc::clone(leader);
    let sp_t0 = Instant::now();
    let fg_during_split =
        std::thread::spawn(move || measure_fg_writes(&l_split, 0x90, "fg_sp", 120, &vec![b'F'; 256]));
    std::thread::sleep(Duration::from_millis(15));
    let split_ok = orkv_cluster_split_midpoint(leader, 1, 1001).is_ok();
    let split_ms = (sp_t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let fg_split_st = fg_during_split.join().unwrap();

    // 3. Physical SST migration of Region 1: 50 MB/s rate-limited vs unlimited
    let dst_lim = open_lsm(&root.join("mig_dst_50m"), LsmOptions::default()).unwrap();
    let l_m1 = Arc::clone(leader);
    let fg_m1 =
        std::thread::spawn(move || measure_fg_writes(&l_m1, 0x90, "fg_m1", 120, &vec![b'F'; 256]));
    let m1_t0 = Instant::now();
    let m1_st = orkv_cluster_migrate_region(
        leader,
        1,
        &dst_lim,
        2,
        "127.0.0.1:19992",
        &root.join("stg_50m"),
        Some(&nodes[1].fence),
    )
    .expect("migrate 50MB/s");
    let m1_ms = (m1_t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let fg_m1_st = fg_m1.join().unwrap();
    for n in &nodes {
        orkv_cluster_close(n);
    }

    let nodes_unlim = boot_n_node_v5(root, "ops_unlim", 3, 4, ReplMode::SemiSyncQuorumMem, true, 0);
    let l_u = &nodes_unlim[0];
    for i in 0..1024usize {
        let mut k = vec![0x10u8];
        k.extend_from_slice(format!("/seed/{i:05}").as_bytes());
        put_one(l_u, &k, &big_val);
    }
    let dst_unlim = open_lsm(&root.join("mig_dst_unlim"), LsmOptions::default()).unwrap();
    let l_m2 = Arc::clone(l_u);
    let fg_m2 =
        std::thread::spawn(move || measure_fg_writes(&l_m2, 0x90, "fg_m2", 120, &vec![b'F'; 256]));
    let m2_t0 = Instant::now();
    let m2_st = orkv_cluster_migrate_region(
        l_u,
        1,
        &dst_unlim,
        2,
        "127.0.0.1:19993",
        &root.join("stg_unlim"),
        Some(&nodes_unlim[1].fence),
    )
    .expect("migrate unlimited");
    let m2_ms = (m2_t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let fg_m2_st = fg_m2.join().unwrap();

    // 4. Graceful transfer_leader (Region 2) + EpochFence 100% brain-split rejection
    let xfer_t0 = Instant::now();
    let xfer_ok = orkv_cluster_transfer_leader(l_u, 2, 2).is_ok();
    let xfer_ms = (xfer_t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    let new_epoch = RegionEpoch { term: 5, conf_ver: 2 };
    orkv_cluster_promote_leader(
        &nodes_unlim[1],
        1,
        new_epoch,
        Some(nodes_unlim[1].config.region_peers.clone()),
    )
    .expect("promote n2");
    orkv_cluster_fence_epoch(
        l_u,
        1,
        new_epoch,
        Some(nodes_unlim[1].config.advertise_addr.clone()),
    )
    .expect("fence n1");

    let mut rejected = 0usize;
    for i in 0..50usize {
        let mut wb = new_write_batch();
        let mut k = vec![0x90u8];
        k.extend_from_slice(format!("/split/{i}").as_bytes());
        batch_put(&mut wb, CF_KV, k.clone(), Bytes::from_static(b"stale"));
        if matches!(
            orkv_cluster_dispatch_write(l_u, wb, Some(&k)),
            Err(PortError::EpochStale { .. })
        ) {
            rejected += 1;
        }
    }
    assert_eq!(rejected, 50, "old leader must reject 100% of stale-epoch writes");
    put_one(&nodes_unlim[1], b"\x90/post_fence/ok", b"yes");
    for n in &nodes_unlim {
        orkv_cluster_close(n);
    }

    json!({
        "fg_baseline": baseline,
        "online_split_midpoint": {
            "ok": split_ok,
            "op_ms": split_ms,
            "fg_writes_during_split": fg_split_st,
        },
        "online_migrate_50mbps": {
            "op_ms": m1_ms,
            "sst_bytes": m1_st.sst_bytes_transferred,
            "fg_writes_during_migrate": fg_m1_st,
        },
        "online_migrate_unlimited": {
            "op_ms": m2_ms,
            "sst_bytes": m2_st.sst_bytes_transferred,
            "fg_writes_during_migrate": fg_m2_st,
        },
        "transfer_leader": {
            "ok": xfer_ok,
            "op_ms": xfer_ms,
        },
        "epoch_fence_brain_split": {
            "stale_writes_attempted": 50,
            "stale_writes_rejected": rejected,
            "reject_rate_pct": (rejected as f64 / 50.0) * 100.0,
            "new_leader_write_ok": true,
        },
    })
}
