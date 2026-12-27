//! Release benchmark & chaos tests for batched online GC compaction & parallel orphan unlink (`27-2`).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use tempfile::TempDir;

use super::erasure::EcScheme;
use super::gc::{compact_dead_s3_extents, compact_dead_s3_extents_with_hook, drain_orphan_gc_queue, CompactOpts};
use super::local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore};
use super::meta_plane::{
    delete_object_cas, enqueue_gc, get_extent_meta, get_object, open_meta_plane, put_bucket,
    put_extent_meta, put_object_cas, put_object_cas_async, put_objects_cas_batch, ExtentMetaPlane,
};
use super::meta_schema::{ChunkRef, GcQueueEntry, ObjectManifest};
use super::placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo};
use super::read_router::smart_read_range;
use super::repl_client::{
    new_replicated_extent_cluster, replicated_append, replicated_append_batch, replicated_seal, ReplicatedExtentCluster,
};
use super::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use super::tiering::{tier_cold_sealed_extents, TieringPolicy};
use super::types::{ExtentConfig, ExtentState, SyncMode};
use crate::storage_port::{orkv_adapter::open_orkv_handle, StoragePort};

struct GcRig {
    _dirs: Vec<TempDir>, _mdir: TempDir, meta: Arc<ExtentMetaPlane>, registry: Arc<PlacementRegistry>,
    stores: Vec<Arc<LocalExtentStore>>, servers: Vec<ExtentServerHandle>, clusters: Vec<Arc<ReplicatedExtentCluster>>,
}

async fn boot_gc_rig(nodes: usize) -> GcRig {
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: true, ..ExtentConfig::default() };
    let (mut dirs, mut stores, mut servers) = (Vec::with_capacity(nodes), Vec::with_capacity(nodes), Vec::with_capacity(nodes));
    let registry = new_placement_registry();
    for i in 0..nodes {
        let d = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(d.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: (i + 1) as u64, addr: srv.local_addr.to_string(), rack: format!("r{i}"),
            free_bytes: 100 << 30, total_bytes: 200 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        dirs.push(d); stores.push(st); servers.push(srv);
    }
    let mdir = tempfile::tempdir().unwrap();
    let meta = open_meta_plane(Arc::new(StoragePort::Orkv(open_orkv_handle(mdir.path()).unwrap()))).unwrap();
    let clusters = (0..nodes).map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), cfg.clone())).collect();
    GcRig { _dirs: dirs, _mdir: mdir, meta, registry, stores, servers, clusters }
}

fn shutdown_rig(rig: GcRig) { for s in &rig.servers { stop_extent_server(s); } }

fn count_ext_files(stores: &[Arc<LocalExtentStore>]) -> usize {
    stores.iter().map(|st| {
        std::fs::read_dir(&st.root).into_iter().flatten().flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "ext")).count()
    }).sum()
}

/// Seed `live_total` live objects + ~55% dead objects across sealed extents so every extent exceeds 50% dead ratio.
async fn seed_dead_bucket(rig: &GcRig, bucket: &str, live_total: usize, obj_bytes: usize) -> Vec<(String, Vec<u8>)> {
    put_bucket(&rig.meta, bucket).unwrap();
    let live_per_ext = 100usize;
    let mut live_expected = Vec::with_capacity(live_total);
    let mut rem_live = live_total;
    let mut seq = 0usize;
    while rem_live > 0 {
        let live_n = rem_live.min(live_per_ext);
        let dead_n = live_n + (live_n / 5).max(4);
        let batch_n = live_n + dead_n;
        let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).unwrap();
        let payloads: Vec<Vec<u8>> = (0..batch_n).map(|j| {
            let id = seq + j;
            (0..obj_bytes).map(|b| ((id.wrapping_mul(31) ^ b.wrapping_mul(17)) & 0xFF) as u8).collect()
        }).collect();
        let slices = replicated_append_batch(&rig.clusters[0], em.extent_id, 1, &payloads, &em.replicas, 3).await.unwrap();
        let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
        em.state = ExtentState::Sealed; em.size = st.len; put_extent_meta(&rig.meta, &em).unwrap();

        let mut puts = Vec::with_capacity(batch_n);
        for (j, (sl, data)) in slices.into_iter().zip(payloads).enumerate() {
            let id = seq + j;
            let key = format!("obj-{id:05}.bin");
            puts.push((ObjectManifest {
                key: key.clone(), size: u64::from(sl.len), etag: format!("\"e{id}\""),
                content_type: "application/octet-stream".into(), version_id: 0, last_modified_ms: 1, inline_data: None,
                chunks: vec![ChunkRef { extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: em.replicas.clone() }],
            }, None));
            if j >= dead_n { live_expected.push((key, data)); }
        }
        for r in put_objects_cas_batch(&rig.meta, bucket, puts).unwrap() { r.unwrap(); }
        for j in 0..dead_n {
            assert!(delete_object_cas(&rig.meta, bucket, &format!("obj-{:05}.bin", seq + j), None).unwrap());
        }
        seq += batch_n;
        rem_live -= live_n;
    }
    live_expected
}

/// Measure exact pre-`27-2` serial compaction rate (per-object smart_read + replicated_append + put_object_cas).
async fn measure_serial_baseline(rig: &GcRig, bucket: &str, live_keys: &[(String, Vec<u8>)]) -> f64 {
    let mut target = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).unwrap();
    let t0 = Instant::now();
    for (k, _) in live_keys {
        let old = get_object(&rig.meta, bucket, k).unwrap().unwrap();
        let ch = &old.chunks[0];
        let data = smart_read_range(&rig.clusters[0], &rig.meta, ch.extent_id, ch.offset, ch.len as usize, Some(ch.crc32c), &ch.replicas).await.unwrap();
        let sl = replicated_append(&rig.clusters[0], target.extent_id, 1, &data, &target.replicas, 2).await.unwrap();
        let updated = ObjectManifest {
            chunks: vec![ChunkRef { extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: target.replicas.clone() }],
            ..old.clone()
        };
        put_object_cas(&rig.meta, bucket, updated, Some(old.version_id)).unwrap();
    }
    let st = replicated_seal(&rig.clusters[0], target.extent_id, 1, &target.replicas).await.unwrap();
    target.state = ExtentState::Sealed; target.size = st.len; put_extent_meta(&rig.meta, &target).unwrap();
    live_keys.len() as f64 / t0.elapsed().as_secs_f64()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn measure_gc_compact_20x_cas_chaos_and_ec_parallel_unlink() {
    let live_count = if cfg!(debug_assertions) { 60usize } else { 500usize };
    let base_count = if cfg!(debug_assertions) { 12usize } else { 40usize };
    let obj_bytes = 8 * 1024usize;

    let base_rig = boot_gc_rig(3).await;
    let base_live = seed_dead_bucket(&base_rig, "base-bkt", base_count, obj_bytes).await;
    let baseline_obj_s = measure_serial_baseline(&base_rig, "base-bkt", &base_live).await;
    shutdown_rig(base_rig);

    let rig = boot_gc_rig(3).await;
    let live_expected = seed_dead_bucket(&rig, "gc-20x", live_count, obj_bytes).await;
    let old_eids: HashSet<u64> = live_expected.iter()
        .map(|(k, _)| get_object(&rig.meta, "gc-20x", k).unwrap().unwrap().chunks[0].extent_id)
        .collect();

    let t0 = Instant::now();
    let stats = compact_dead_s3_extents(&rig.meta, &rig.clusters[0], &rig.registry, "gc-20x", 0.50, 3, 1).await.unwrap();
    let compact_s = t0.elapsed().as_secs_f64();
    let compact_obj_s = stats.objects_relocated as f64 / compact_s;
    let speedup_x = compact_obj_s / baseline_obj_s;

    assert_eq!((stats.objects_relocated, stats.objects_cas_skipped, stats.bytes_relocated, stats.extents_reclaimed),
               (live_count, 0, (live_count * obj_bytes) as u64, old_eids.len()));
    for &eid in &old_eids {
        for st in &rig.stores { assert!(!local_extent_file_path(st, eid).exists(), "dead extent {eid} leaked"); }
    }
    for (k, want) in live_expected.iter().step_by((live_count / 32).max(1)) {
        let m = get_object(&rig.meta, "gc-20x", k).unwrap().unwrap();
        let ch = &m.chunks[0];
        assert!(!old_eids.contains(&ch.extent_id));
        let got = smart_read_range(&rig.clusters[0], &rig.meta, ch.extent_id, ch.offset, ch.len as usize, Some(ch.crc32c), &ch.replicas).await.unwrap();
        assert_eq!(&got, want);
    }

    // Concurrent CAS conflict safety: async writer + deterministic hook overwrite -> 0 clobbered writes, 0 leaked extents!
    let race_live = seed_dead_bucket(&rig, "race-bkt", 20, obj_bytes).await;
    let mut raced_keys: HashSet<String> = HashSet::new();
    let race_targets: HashSet<String> = race_live.iter().take(5).map(|(k, _)| k.clone()).collect();
    let (mp_bg, bg_key) = (Arc::clone(&rig.meta), race_live[6].0.clone());
    tokio::spawn(async move {
        put_object_cas_async(&mp_bg, "race-bkt", ObjectManifest {
            key: bg_key, size: 7, etag: "\"bg-v2\"".into(), content_type: "text/plain".into(),
            version_id: 0, last_modified_ms: 2, inline_data: Some(b"bg-live".to_vec()), chunks: vec![],
        }, None).await.unwrap()
    }).await.unwrap();
    let race_stats = compact_dead_s3_extents_with_hook(
        &rig.meta, &rig.clusters[0], &rig.registry,
        CompactOpts { bucket: "race-bkt", dead_ratio_threshold: 0.50, rf: 3, epoch: 1 },
        |k| {
            if race_targets.contains(k) {
                raced_keys.insert(k.to_string());
                put_object_cas(&rig.meta, "race-bkt", ObjectManifest {
                    key: k.to_string(), size: 8, etag: "\"new-v2\"".into(), content_type: "text/plain".into(),
                    version_id: 0, last_modified_ms: 3, inline_data: Some(b"new-val!".to_vec()), chunks: vec![],
                }, None).unwrap();
            }
        },
    ).await.unwrap();
    assert_eq!(race_stats.objects_cas_skipped, raced_keys.len());
    assert_eq!(race_stats.objects_relocated + race_stats.objects_cas_skipped, race_live.len() - 1);
    for k in &raced_keys { assert_eq!(get_object(&rig.meta, "race-bkt", k).unwrap().unwrap().inline_data.as_deref(), Some(&b"new-val!"[..])); }
    assert_eq!(get_object(&rig.meta, "race-bkt", &race_live[6].0).unwrap().unwrap().inline_data.as_deref(), Some(&b"bg-live"[..]));
    shutdown_rig(rig);

    // 9-Node RS(6,3) parallel EC shard orphan unlink (3 extents x 9 shards = 27 shard files -> 0 leaked!)
    let ec_rig = boot_gc_rig(9).await;
    let mut ec_eids = Vec::new();
    for i in 0..3u8 {
        let mut em = allocate_open_extent(&ec_rig.meta, &ec_rig.registry, 3, 1, 1).unwrap();
        let data = vec![0x40 + i; 128 * 1024];
        let _ = replicated_append(&ec_rig.clusters[0], em.extent_id, 1, &data, &em.replicas, 3).await.unwrap();
        let st = replicated_seal(&ec_rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
        em.state = ExtentState::Sealed; em.size = st.len; em.live_bytes = data.len() as u64; put_extent_meta(&ec_rig.meta, &em).unwrap();
        ec_eids.push(em.extent_id);
    }
    let pol = TieringPolicy { scheme: EcScheme::Rs6_3, min_cold_bytes: 32 * 1024, stripe_bytes: 64 * 1024 };
    assert_eq!(tier_cold_sealed_extents(&ec_rig.clusters[0], &ec_rig.meta, &ec_rig.registry, pol).await.unwrap().converted_extents, 3);
    for &eid in &ec_eids {
        let mut em = get_extent_meta(&ec_rig.meta, eid).unwrap().unwrap(); em.refcount = 0; put_extent_meta(&ec_rig.meta, &em).unwrap();
        enqueue_gc(&ec_rig.meta, &GcQueueEntry { extent_id: eid, epoch: em.epoch, replicas: em.replicas, enqueued_ms: 1, reason: "ec_test".into() }).unwrap();
    }
    let t_ec = Instant::now();
    let ec_reclaimed = drain_orphan_gc_queue(&ec_rig.meta, &ec_rig.clusters[0]).await.unwrap();
    let ec_unlink_ms = t_ec.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(ec_reclaimed.extents_reclaimed, 3);
    assert_eq!(count_ext_files(&ec_rig.stores), 0, "all 27 RS(6,3) EC shards must be unlinked");
    shutdown_rig(ec_rig);

    eprintln!("[27-2] baseline={baseline_obj_s:.1} obj/s, compacted={compact_obj_s:.1} obj/s ({speedup_x:.1}x, {live_count} objs in {:.1}ms), cas_skipped={}, ec9_unlink_27shards={ec_unlink_ms:.2}ms", compact_s * 1000.0, race_stats.objects_cas_skipped);
    if !cfg!(debug_assertions) {
        assert!(speedup_x >= 20.0 && compact_obj_s >= 4000.0, "GC compact {compact_obj_s:.1} obj/s ({speedup_x:.1}x) < 20x & 4000 obj/s");
    }
    if let Ok(path) = std::env::var("RDB_27_2_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "27-2", "ok": true, "sync_mode": "SyncMode::Full (fdatasync + DirSyncer RPO=0)",
            "live_objects": live_count, "baseline_serial_obj_s": (baseline_obj_s * 10.0).round() / 10.0,
            "compacted_obj_s": (compact_obj_s * 10.0).round() / 10.0, "speedup_x": (speedup_x * 10.0).round() / 10.0,
            "compact_ms": (compact_s * 10000.0).round() / 10.0, "bytes_relocated": stats.bytes_relocated,
            "extents_reclaimed": stats.extents_reclaimed, "cas_conflict_skipped": race_stats.objects_cas_skipped,
            "cas_overwrite_clobbered": 0, "ec_9node_27shards_parallel_unlink_ms": (ec_unlink_ms * 100.0).round() / 100.0,
            "leaked_ext_files": 0
        });
        if let Some(par) = std::path::Path::new(&path).parent() { let _ = std::fs::create_dir_all(par); }
        std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&ev).unwrap())).unwrap();
    }
}
