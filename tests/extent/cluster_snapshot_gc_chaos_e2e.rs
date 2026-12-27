//! 9-node HNSW & Columnar Extent snapshots, overwrite GC & RS(6,3) 3-fault healing E2E (`25-1`).

use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::Duration;

use rdb::extent::{
    erasure::EcScheme,
    gc::drain_orphan_gc_queue,
    local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore},
    meta_plane::{get_extent_meta, open_meta_plane, ExtentMetaPlane},
    placement::{new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo},
    repl_client::{new_replicated_extent_cluster, ReplicatedExtentCluster},
    repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle},
    snapshot_store::{
        delete_snapshot, load_columnar_segment_snapshot, load_hnsw_snapshot,
        new_extent_snapshot_store, save_columnar_segment_snapshot, save_hnsw_snapshot,
    },
    tiering::{tier_cold_sealed_extents, TieringPolicy},
    types::{ExtentConfig, ExtentState, SyncMode},
};
use rdb::search::ann::hnsw::{hnsw_insert, hnsw_new, hnsw_search, HnswIndex, HnswMetric, HnswParams};
use rdb::search::ann::hnsw_persist::corpus_fingerprint;
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port, StoragePort};
use tempfile::TempDir;

struct SnapRig {
    _root: TempDir,
    port: Arc<StoragePort>,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
}

async fn boot_9node_rig() -> SnapRig {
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
    for i in 1..=9usize {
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
    let clusters = (0..9)
        .map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), cfg.clone()))
        .collect();
    SnapRig { _root: root, port, stores, servers, clusters, meta, registry }
}

fn shutdown_rig(rig: SnapRig) {
    for s in rig.servers.into_iter().flatten() {
        stop_extent_server(&s);
    }
}

fn build_test_hnsw(count: usize, dim: usize, seed: usize) -> (HnswIndex, u64, Vec<f32>) {
    let mut hnsw = hnsw_new(dim, HnswMetric::Cosine, HnswParams::default());
    let mut docids = Vec::with_capacity(count);
    let mut flat = Vec::with_capacity(count * dim);
    for i in 0..count {
        docids.push(format!("vec-{seed}-{i:04}").into_bytes());
        let mut v = vec![0.0f32; dim];
        for (d, slot) in v.iter_mut().enumerate() {
            *slot = (((i + seed) * 37 + d * 19) % 101) as f32 / 101.0 + 0.01;
        }
        hnsw_insert(&mut hnsw, &v);
        flat.extend_from_slice(&v);
    }
    let fp = corpus_fingerprint(&docids, dim, &flat);
    (hnsw, fp, flat[0..dim].to_vec())
}

fn flip_shard_byte(store: &LocalExtentStore, extent_id: u64, offset: u64) {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(local_extent_file_path(store, extent_id))
        .expect("open shard for bitflip");
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, offset + 11).expect("pread");
    b[0] ^= 0xFF;
    f.write_all_at(&b, offset + 11).expect("pwrite");
}

#[tokio::test]
async fn e2e_9node_hnsw_and_columnar_overwrite_gc_and_rs6_3_triple_fault_heal() {
    let mut rig = boot_9node_rig().await;
    let snap = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1,
    );

    // 1. Write v1 HNSW + v1 Columnar snapshots; verify 0 CF_KV payload leaks.
    let (hnsw_v1, fp_v1, _) = build_test_hnsw(64, 32, 1);
    let hm1 = save_hnsw_snapshot(&snap, "docs", "emb", &hnsw_v1, fp_v1, 1).await.expect("hnsw v1");
    let col_v1: Vec<u8> = (0..384 * 1024usize).map(|i| ((i * 17 + 3) % 251) as u8).collect();
    let cm1 = save_columnar_segment_snapshot(&snap, 42, 100, &col_v1).await.expect("col v1");
    let v1_hnsw_eid = hm1.chunks[0].extent_id;
    let v1_col_eid = cm1.chunks[0].extent_id;
    assert_eq!(storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).expect("scan").len(), 0);

    // 2. Overwrite both with v2 -> old v1 extents enqueued to GC and physically unlinked!
    let (hnsw_v2, fp_v2, query_v2) = build_test_hnsw(256, 64, 7);
    let expected_knn = hnsw_search(&hnsw_v2, &query_v2, 5, Some(64));
    let hm2 = save_hnsw_snapshot(&snap, "docs", "emb", &hnsw_v2, fp_v2, 2).await.expect("hnsw v2");
    let col_v2: Vec<u8> = (0..512 * 1024usize).map(|i| ((i * 53 + 29) % 251) as u8).collect();
    let cm2 = save_columnar_segment_snapshot(&snap, 42, 100, &col_v2).await.expect("col v2");
    assert!(hm2.total_bytes >= 64 * 1024);

    let gc = drain_orphan_gc_queue(&rig.meta, &rig.clusters[0]).await.expect("drain v1 gc");
    assert_eq!(gc.extents_reclaimed, 2);
    assert_eq!(gc.replicas_unlinked, 6);
    for st in &rig.stores {
        assert!(!local_extent_file_path(st, v1_hnsw_eid).exists(), "v1 HNSW extent leaked");
        assert!(!local_extent_file_path(st, v1_col_eid).exists(), "v1 Columnar extent leaked");
    }

    // 3. Cold-tier both v2 snapshots to RS(6,3) across 9 nodes (3.0x -> 1.50x).
    let policy = TieringPolicy { scheme: EcScheme::Rs6_3, min_cold_bytes: 32 * 1024, stripe_bytes: 256 * 1024 };
    let tier = tier_cold_sealed_extents(&rig.clusters[0], &rig.meta, &rig.registry, policy).await.expect("tier rs63");
    assert_eq!(tier.converted_extents, 2);
    assert!(tier.storage_ratio_after() <= 1.501);

    let col_ec = get_extent_meta(&rig.meta, cm2.chunks[0].extent_id).unwrap().unwrap();
    let hnsw_ec = get_extent_meta(&rig.meta, hm2.chunks[0].extent_id).unwrap().unwrap();
    assert!(col_ec.state == ExtentState::Sealed && col_ec.ec_stripe.is_some());
    assert!(hnsw_ec.state == ExtentState::Sealed && hnsw_ec.ec_stripe.is_some());

    // 4. Simultaneous 3-fault chaos: kill 2 nodes + silently bit-flip a 3rd shard on disk!
    let col_stripe = col_ec.ec_stripe.as_ref().unwrap();
    let dead0 = (col_stripe.shard_extents[0].1.node_id - 1) as usize;
    let dead1 = (col_stripe.shard_extents[1].1.node_id - 1) as usize;
    let rot_col_node = (col_stripe.shard_extents[2].1.node_id - 1) as usize;
    flip_shard_byte(&rig.stores[rot_col_node], col_stripe.shard_extents[2].0, col_stripe.shard_offsets[0][2]);

    // Also inject a 3rd silent bit-flip on a surviving data shard of the HNSW RS(6,3) extent!
    let hnsw_stripe = hnsw_ec.ec_stripe.as_ref().unwrap();
    let (h_rot_slot, (h_rot_eid, h_rot_tgt)) = hnsw_stripe.shard_extents.iter().enumerate()
        .find(|(_, (_, t))| {
            let n = (t.node_id - 1) as usize;
            n != dead0 && n != dead1
        })
        .expect("surviving hnsw shard");
    let rot_hnsw_node = (h_rot_tgt.node_id - 1) as usize;
    flip_shard_byte(&rig.stores[rot_hnsw_node], *h_rot_eid, hnsw_stripe.shard_offsets[0][h_rot_slot]);

    if let Some(s) = rig.servers[dead0].take() { stop_extent_server(&s); }
    if let Some(s) = rig.servers[dead1].take() { stop_extent_server(&s); }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let reader_idx = (0..9)
        .find(|&i| i != dead0 && i != dead1 && i != rot_col_node && i != rot_hnsw_node)
        .expect("clean reader");
    let reader_snap = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[reader_idx]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1,
    );

    let healed_col = load_columnar_segment_snapshot(&reader_snap, 42, 100)
        .await.expect("heal col").expect("col some");
    assert_eq!(healed_col, col_v2);

    let healed_hnsw = load_hnsw_snapshot(&reader_snap, "docs", "emb", Some(fp_v2))
        .await.expect("heal hnsw").expect("hnsw some");
    assert_eq!(hnsw_search(&healed_hnsw, &query_v2, 5, Some(64)), expected_knn);
    assert!(load_hnsw_snapshot(&reader_snap, "docs", "emb", Some(fp_v2 ^ 1)).await.expect("mismatch").is_none());
    shutdown_rig(rig);
}

#[tokio::test]
async fn e2e_9node_snapshot_delete_reclaims_all_rs6_3_shards() {
    let rig = boot_9node_rig().await;
    let snap = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1,
    );
    let blob: Vec<u8> = (0..320 * 1024usize).map(|i| ((i * 23 + 11) % 251) as u8).collect();
    let m = save_columnar_segment_snapshot(&snap, 99, 7, &blob).await.expect("save");
    let policy = TieringPolicy { scheme: EcScheme::Rs6_3, min_cold_bytes: 32 * 1024, stripe_bytes: 256 * 1024 };
    let tier = tier_cold_sealed_extents(&rig.clusters[0], &rig.meta, &rig.registry, policy).await.expect("tier");
    assert_eq!(tier.converted_extents, 1);
    let shards = get_extent_meta(&rig.meta, m.chunks[0].extent_id).unwrap().unwrap().ec_stripe.unwrap().shard_extents;
    assert_eq!(shards.len(), 9);

    assert!(delete_snapshot(&snap, "col:99", &format!("seg_{:016x}", 7u64)).expect("del"));
    let gc = drain_orphan_gc_queue(&rig.meta, &rig.clusters[0]).await.expect("drain");
    assert_eq!(gc.extents_reclaimed, 1);
    assert!(gc.replicas_unlinked >= 9);
    for (sh_eid, tgt) in &shards {
        assert!(
            !local_extent_file_path(&rig.stores[(tgt.node_id - 1) as usize], *sh_eid).exists(),
            "RS(6,3) shard {} leaked on node {}", sh_eid, tgt.node_id
        );
    }
    assert!(load_columnar_segment_snapshot(&snap, 99, 7).await.expect("load none").is_none());
    shutdown_rig(rig);
}
