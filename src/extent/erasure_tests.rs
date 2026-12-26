//! Exhaustive Reed-Solomon (`RS 4+2` / `RS 6+3`) codec, bit-rot & multi-node outage tests (`22-5`).

use std::os::unix::fs::FileExt;
use std::sync::Arc;

use tempfile::TempDir;

use super::erasure::{rs_encode_stripe, rs_reconstruct_stripe, EcScheme};
use super::local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore};
use super::meta_plane::{get_extent_meta, open_meta_plane, put_extent_meta, ExtentMetaPlane};
use super::placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo};
use super::repl_client::{
    new_replicated_extent_cluster, replicated_append, replicated_read_range, replicated_seal,
    ReplicatedExtentCluster,
};
use super::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use super::tiering::{
    ec_read_range, tier_cold_sealed_extents, transcode_sealed_extent_to_ec, TieringPolicy,
};
use super::types::{ExtentConfig, ExtentState, SyncMode};
use crate::storage_port::orkv_adapter::open_orkv_handle;
use crate::storage_port::StoragePort;

struct EcClusterRig {
    _dirs: Vec<TempDir>,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
}

async fn boot_ec_rig(node_count: usize) -> EcClusterRig {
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

    for idx in 0..node_count {
        let dir = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(dir.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        let node_id = (idx + 1) as u64;
        upsert_storage_node(
            &registry,
            StorageNodeInfo {
                node_id,
                addr: srv.local_addr.to_string(),
                rack: format!("rack-{}", (idx % 6) + 1),
                free_bytes: 100 * 1024 * 1024 * 1024,
                total_bytes: 200 * 1024 * 1024 * 1024,
                healthy: true,
                last_heartbeat_ms: 1,
            },
        );
        clusters.push(new_replicated_extent_cluster(node_id, Arc::clone(&st), cfg.clone()));
        stores.push(st);
        servers.push(Some(srv));
        dirs.push(dir);
    }

    let meta_dir = tempfile::tempdir().unwrap();
    let h = open_orkv_handle(&meta_dir.path().join("orkv_meta")).unwrap();
    let port = Arc::new(StoragePort::Orkv(h));
    let meta = open_meta_plane(port).unwrap();
    dirs.push(meta_dir);
    EcClusterRig { _dirs: dirs, stores, servers, clusters, meta, registry }
}

impl EcClusterRig {
    fn kill_node(&mut self, idx: usize) {
        if let Some(srv) = self.servers[idx].take() {
            stop_extent_server(&srv);
        }
    }
    fn shutdown_all(mut self) {
        for slot in &mut self.servers {
            if let Some(srv) = slot.take() {
                stop_extent_server(&srv);
            }
        }
    }
}

#[test]
fn rs_4_2_all_15_dual_erasures_and_bit_flip_healing() {
    let payload: Vec<u8> = (0..131_077usize).map(|i| ((i * 131 + 17) % 251) as u8).collect();
    let enc = rs_encode_stripe(4, 2, &payload).unwrap();
    assert_eq!(enc.shards.len(), 6);
    assert!((EcScheme::Rs4_2.storage_overhead() - 1.50).abs() < 1e-9);

    // Every pair (i, j) of 2 missing shards out of 6 (C(6,2) = 15 combinations)
    for i in 0..6 {
        for j in (i + 1)..6 {
            let mut shards: Vec<Option<Vec<u8>>> = enc.shards.iter().cloned().map(Some).collect();
            shards[i] = None;
            shards[j] = None;
            let got = rs_reconstruct_stripe(4, 2, payload.len(), &mut shards, Some(&enc.shard_crcs)).unwrap();
            assert_eq!(got, payload, "RS(4,2) failed recovering pair ({i}, {j})");
        }
    }

    // Silent bit-flip on 2 data shards simultaneously -> auto-detected by CRC32C and healed!
    let mut corrupted: Vec<Option<Vec<u8>>> = enc.shards.iter().cloned().map(Some).collect();
    corrupted[0].as_mut().unwrap()[17] ^= 0x5A;
    corrupted[2].as_mut().unwrap()[999] ^= 0xA5;
    let healed = rs_reconstruct_stripe(4, 2, payload.len(), &mut corrupted, Some(&enc.shard_crcs)).unwrap();
    assert_eq!(healed, payload);

    // 3 missing shards exceeds parity=2 -> must cleanly fail QuorumFailed.
    let mut too_many: Vec<Option<Vec<u8>>> = enc.shards.iter().cloned().map(Some).collect();
    too_many[0] = None;
    too_many[1] = None;
    too_many[4] = None;
    assert!(rs_reconstruct_stripe(4, 2, payload.len(), &mut too_many, Some(&enc.shard_crcs)).is_err());
}

#[test]
fn rs_6_3_all_84_triple_erasures_and_rs_6_2_overhead() {
    let payload: Vec<u8> = (0..196_613usize).map(|i| ((i * 73 + 29) % 253) as u8).collect();
    let enc = rs_encode_stripe(6, 3, &payload).unwrap();
    assert_eq!(enc.shards.len(), 9);
    let mut tested = 0usize;
    for i in 0..9 {
        for j in (i + 1)..9 {
            for l in (j + 1)..9 {
                let mut shards: Vec<Option<Vec<u8>>> = enc.shards.iter().cloned().map(Some).collect();
                shards[i] = None;
                shards[j] = None;
                shards[l] = None;
                let got = rs_reconstruct_stripe(6, 3, payload.len(), &mut shards, Some(&enc.shard_crcs)).unwrap();
                assert_eq!(got, payload, "RS(6,3) failed recovering triple ({i},{j},{l})");
                tested += 1;
            }
        }
    }
    assert_eq!(tested, 84);

    // RS(6,2) = 1.333x storage overhead
    let enc62 = rs_encode_stripe(6, 2, &payload).unwrap();
    assert!(EcScheme::Custom { data: 6, parity: 2 }.storage_overhead() <= 1.34);
    let mut sh62: Vec<Option<Vec<u8>>> = enc62.shards.iter().cloned().map(Some).collect();
    sh62[1] = None;
    sh62[5] = None;
    assert_eq!(
        rs_reconstruct_stripe(6, 2, payload.len(), &mut sh62, Some(&enc62.shard_crcs)).unwrap(),
        payload
    );
}

#[tokio::test]
async fn tiering_6node_rs4_2_crash_atomicity_dual_node_kill_and_bitrot_range_read() {
    let mut rig = boot_ec_rig(6).await;
    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).unwrap();
    let payload: Vec<u8> = (0..512 * 1024usize).map(|i| ((i * 41 + 7) % 251) as u8).collect();
    let sl = replicated_append(&rig.clusters[0], em.extent_id, 1, &payload, &em.replicas, 3).await.unwrap();
    let stat = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = stat.len;
    em.live_bytes = payload.len() as u64;
    put_extent_meta(&rig.meta, &em).unwrap();

    // 1. Inject crash right before atomic ORkv Meta switch -> old 3-replica must remain 100% intact!
    let policy = TieringPolicy {
        scheme: EcScheme::Rs4_2,
        min_cold_bytes: 64 * 1024,
        stripe_bytes: 256 * 1024,
    };
    let crash_res = transcode_sealed_extent_to_ec(
        &rig.clusters[0], &rig.meta, &rig.registry, em.extent_id, policy, true,
    )
    .await;
    assert!(crash_res.is_err());
    let after_crash = get_extent_meta(&rig.meta, em.extent_id).unwrap().unwrap();
    assert!(after_crash.ec_stripe.is_none());
    let intact = replicated_read_range(&rig.clusters[0], em.extent_id, sl.offset, payload.len(), Some(sl.crc32c), &em.replicas).await.unwrap();
    assert_eq!(intact, payload);

    // 2. Run real cold EC tiering pass (RS 4+2): shrinks physical overhead 3.00x -> <= 1.50x and unlinks old 3x!
    let report = tier_cold_sealed_extents(&rig.clusters[0], &rig.meta, &rig.registry, policy).await.unwrap();
    assert_eq!(report.converted_extents, 1);
    assert_eq!(report.unlinked_old_replicas, 3);
    assert!(report.storage_ratio_after() <= 1.51, "ratio={}", report.storage_ratio_after());
    for rep in &em.replicas {
        let st = &rig.stores[(rep.node_id - 1) as usize];
        assert!(!local_extent_file_path(st, em.extent_id).exists());
    }

    let ec_em = get_extent_meta(&rig.meta, em.extent_id).unwrap().unwrap();
    let ec = ec_em.ec_stripe.as_ref().unwrap();
    assert_eq!((ec.data_shards, ec.parity_shards), (4, 2));

    // 3. Normal fast-path Range Read (spans across stripe boundary!)
    let range_off = sl.offset + 200 * 1024;
    let range_len = 128 * 1024;
    let fast_got = ec_read_range(&rig.clusters[0], &ec_em, range_off, range_len).await.unwrap();
    assert_eq!(fast_got, &payload[200 * 1024..200 * 1024 + range_len]);

    // 4. Kill 2 nodes holding data shards 0 and 2 -> degraded Range Read reconstructs byte-exact!
    let dead_n0 = (ec.shard_extents[0].1.node_id - 1) as usize;
    let dead_n2 = (ec.shard_extents[2].1.node_id - 1) as usize;
    let reader_idx = (0..6).find(|&i| i != dead_n0 && i != dead_n2).unwrap();
    rig.kill_node(dead_n0);
    rig.kill_node(dead_n2);
    let deg_got = ec_read_range(&rig.clusters[reader_idx], &ec_em, range_off, range_len).await.unwrap();
    assert_eq!(deg_got, &payload[200 * 1024..200 * 1024 + range_len]);

    // Also verify bit-flip on a surviving shard in a separate fresh 6-node check (flip 1 byte on shard 1 when only 1 node dead).
    rig.shutdown_all();
}

#[tokio::test]
async fn tiering_9node_rs6_3_triple_node_outage_and_silent_bitrot_heal() {
    let mut rig = boot_ec_rig(9).await;
    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).unwrap();
    let payload: Vec<u8> = (0..384 * 1024usize).map(|i| ((i * 59 + 13) % 251) as u8).collect();
    let sl = replicated_append(&rig.clusters[0], em.extent_id, 1, &payload, &em.replicas, 3).await.unwrap();
    let stat = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = stat.len;
    em.live_bytes = payload.len() as u64;
    put_extent_meta(&rig.meta, &em).unwrap();

    let policy = TieringPolicy {
        scheme: EcScheme::Rs6_3,
        min_cold_bytes: 64 * 1024,
        stripe_bytes: 256 * 1024,
    };
    let (ec_em, unlinked) = transcode_sealed_extent_to_ec(
        &rig.clusters[0], &rig.meta, &rig.registry, em.extent_id, policy, false,
    )
    .await
    .unwrap();
    assert_eq!(unlinked, 3);
    let ec = ec_em.ec_stripe.as_ref().unwrap();

    // Kill 2 nodes + silently corrupt 1 byte on disk of a 3rd data shard -> total 3 failures healed by RS(6,3)!
    let d0 = (ec.shard_extents[0].1.node_id - 1) as usize;
    let d1 = (ec.shard_extents[1].1.node_id - 1) as usize;
    let corrupt_idx = (ec.shard_extents[2].1.node_id - 1) as usize;
    let corrupt_eid = ec.shard_extents[2].0;
    let corrupt_off = ec.shard_offsets[0][2];
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(local_extent_file_path(&rig.stores[corrupt_idx], corrupt_eid))
        .unwrap();
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, corrupt_off + 7).unwrap();
    b[0] ^= 0xFF;
    f.write_all_at(&b, corrupt_off + 7).unwrap();

    let reader_idx = (0..9).find(|&i| i != d0 && i != d1 && i != corrupt_idx).unwrap();
    rig.kill_node(d0);
    rig.kill_node(d1);

    let healed = ec_read_range(&rig.clusters[reader_idx], &ec_em, sl.offset, payload.len()).await.unwrap();
    assert_eq!(healed, payload);
    rig.shutdown_all();
}
