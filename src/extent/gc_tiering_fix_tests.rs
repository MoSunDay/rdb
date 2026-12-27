//! Deterministic regression tests for `26-1` GC CAS-orphan / rotation reset & EC abort cleanup.

use std::sync::Arc;

use tempfile::TempDir;

use super::erasure::EcScheme;
use super::gc::{compact_dead_s3_extents, compact_dead_s3_extents_with_hook, CompactOpts};
use super::local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore};
use super::meta_plane::{
    delete_object_cas, get_extent_meta, get_object, list_extent_metas, list_gc_queue,
    open_meta_plane, put_extent_meta, put_object_cas, ExtentMetaPlane,
};
use super::meta_schema::{ChunkRef, ObjectManifest};
use super::placement::{
    allocate_open_extent, new_placement_registry, upsert_storage_node, PlacementRegistry,
    StorageNodeInfo,
};
use super::repl_client::{
    new_replicated_extent_cluster, replicated_append, replicated_read_range, replicated_seal,
    ReplicatedExtentCluster,
};
use super::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use super::tiering::{transcode_sealed_extent_to_ec, TieringPolicy};
use super::types::{ExtentConfig, ExtentState, SyncMode};
use crate::storage_port::open_orkv_port;

struct FixRig {
    _root: TempDir,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
}

async fn boot_fix_rig(nodes: usize, segment_max_bytes: u64) -> FixRig {
    let root = tempfile::tempdir().expect("tempdir");
    let port = Arc::new(open_orkv_port(&root.path().join("orkv")).expect("orkv"));
    let meta = open_meta_plane(port).expect("meta");
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        segment_max_bytes,
        ..ExtentConfig::default()
    };
    let (mut stores, mut servers) = (Vec::new(), Vec::new());
    for i in 1..=nodes {
        let st = open_local_extent_store(&root.path().join(format!("n{i}")), cfg.clone()).expect("st");
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.expect("srv");
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: i as u64, addr: srv.local_addr.to_string(), rack: format!("r{i}"),
            free_bytes: 64 << 30, total_bytes: 64 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        stores.push(st);
        servers.push(Some(srv));
    }
    let clusters = (0..nodes)
        .map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), cfg.clone()))
        .collect();
    FixRig { _root: root, stores, servers, clusters, meta, registry }
}

fn shutdown(rig: FixRig) {
    for s in rig.servers.into_iter().flatten() { stop_extent_server(&s); }
}

fn count_ext_files(stores: &[Arc<LocalExtentStore>]) -> usize {
    stores.iter().map(|st| {
        std::fs::read_dir(&st.root).into_iter().flatten().flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "ext")).count()
    }).sum()
}

#[tokio::test]
async fn gc_cas_skip_reclaims_empty_orphan_target_extent_zero_leak() {
    let rig = boot_fix_rig(3, 4 * 1024 * 1024).await;
    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
    let dead_data = vec![0x11u8; 64 * 1024];
    let live_v1 = vec![0x22u8; 32 * 1024];
    let s_dead = replicated_append(&rig.clusters[0], em.extent_id, 1, &dead_data, &em.replicas, 3).await.unwrap();
    let s_live = replicated_append(&rig.clusters[0], em.extent_id, 1, &live_v1, &em.replicas, 3).await.unwrap();
    let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = st.len;
    put_extent_meta(&rig.meta, &em).unwrap();

    for (k, sl) in [("dead-k", s_dead), ("live-k", s_live)] {
        put_object_cas(&rig.meta, "bkt", ObjectManifest {
            key: k.into(), size: u64::from(sl.len), etag: "\"e\"".into(),
            content_type: "application/octet-stream".into(), version_id: 0, last_modified_ms: 1,
            inline_data: None,
            chunks: vec![ChunkRef {
                extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c,
                replicas: em.replicas.clone(),
            }],
        }, None).unwrap();
    }
    delete_object_cas(&rig.meta, "bkt", "dead-k", None).unwrap();

    // Deterministically overwrite `live-k` to an inline v2 RIGHT BEFORE compaction's CAS!
    let meta_hook = Arc::clone(&rig.meta);
    let stats = compact_dead_s3_extents_with_hook(
        &rig.meta, &rig.clusters[0], &rig.registry, CompactOpts { bucket: "bkt", dead_ratio_threshold: 0.50, rf: 3, epoch: 1 },
        move |key| {
            if key == "live-k" {
                put_object_cas(&meta_hook, "bkt", ObjectManifest {
                    key: "live-k".into(), size: 8, etag: "\"v2\"".into(),
                    content_type: "application/octet-stream".into(), version_id: 0,
                    last_modified_ms: 2, inline_data: Some(b"new-v2!!".to_vec()), chunks: vec![],
                }, None).unwrap();
            }
        },
    ).await.unwrap();

    assert_eq!(stats.objects_cas_skipped, 1);
    assert_eq!(stats.objects_relocated, 0);
    // BOTH the old dead extent AND the empty CAS-skipped compaction target must be unlinked!
    assert_eq!(count_ext_files(&rig.stores), 0, "leaked .ext files after CAS-skipped compaction");
    let got = get_object(&rig.meta, "bkt", "live-k").unwrap().unwrap();
    assert_eq!(got.inline_data.as_deref(), Some(&b"new-v2!!"[..]));
    shutdown(rig);
}

#[tokio::test]
async fn gc_compaction_rotation_resets_target_written_no_fragmentation() {
    let rig = boot_fix_rig(3, 96 * 1024).await;
    // Create 3 sealed source extents (each <= 96 KiB): 1 dead 50 KiB + 1 surviving 36 KiB (dead_ratio > 58%).
    for i in 0..3u8 {
        let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
        let s_dead = replicated_append(&rig.clusters[0], em.extent_id, 1, &vec![0xAAu8; 50 * 1024], &em.replicas, 3).await.unwrap();
        let s_live = replicated_append(&rig.clusters[0], em.extent_id, 1, &vec![0x30 + i; 36 * 1024], &em.replicas, 3).await.unwrap();
        let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
        em.state = ExtentState::Sealed;
        em.size = st.len;
        put_extent_meta(&rig.meta, &em).unwrap();
        for (k, sl) in [(format!("dead-{i}"), s_dead), (format!("keep-{i}"), s_live)] {
            put_object_cas(&rig.meta, "rot", ObjectManifest {
                key: k, size: u64::from(sl.len), etag: "\"e\"".into(),
                content_type: "application/octet-stream".into(), version_id: 0, last_modified_ms: 1,
                inline_data: None,
                chunks: vec![ChunkRef {
                    extent_id: sl.extent_id, offset: sl.offset, len: sl.len,
                    crc32c: sl.crc32c, replicas: em.replicas.clone(),
                }],
            }, None).unwrap();
        }
        delete_object_cas(&rig.meta, "rot", &format!("dead-{i}"), None).unwrap();
    }

    let stats = compact_dead_s3_extents(&rig.meta, &rig.clusters[0], &rig.registry, "rot", 0.50, 3, 1).await.unwrap();
    assert_eq!(stats.objects_relocated, 3);
    // 3 surviving 36 KiB objects with max_seg=96 KiB pack cleanly into 2 compacted extents (72 KiB + 36 KiB)!
    let live_exts: Vec<_> = list_extent_metas(&rig.meta).unwrap().into_iter().filter(|e| e.refcount > 0).collect();
    assert_eq!(live_exts.len(), 2, "expected 2 compacted targets, got {}", live_exts.len());
    assert_eq!(count_ext_files(&rig.stores), 6); // 2 extents × 3 replicas
    shutdown(rig);
}

#[tokio::test]
async fn ec_transcode_abort_and_mid_failure_cleanup_orphan_shards_zero_leak() {
    let mut rig = boot_fix_rig(6, 4 * 1024 * 1024).await;
    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
    let payload: Vec<u8> = (0..128 * 1024usize).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let sl = replicated_append(&rig.clusters[0], em.extent_id, 1, &payload, &em.replicas, 3).await.unwrap();
    let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = st.len;
    em.live_bytes = payload.len() as u64;
    put_extent_meta(&rig.meta, &em).unwrap();
    assert_eq!(count_ext_files(&rig.stores), 3);

    // Case 1: Crash injected right before atomic EC meta switch -> ALL 6 orphan EC shards cleaned up immediately!
    let pol = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 32 * 1024, stripe_bytes: 64 * 1024 };
    assert!(transcode_sealed_extent_to_ec(&rig.clusters[0], &rig.meta, &rig.registry, em.extent_id, pol, true).await.is_err());
    assert_eq!(count_ext_files(&rig.stores), 3, "orphan EC shards leaked after abort_before_meta_switch");
    assert!(get_extent_meta(&rig.meta, em.extent_id).unwrap().unwrap().ec_stripe.is_none());
    let orig_read = replicated_read_range(&rig.clusters[0], em.extent_id, sl.offset, payload.len(), Some(sl.crc32c), &em.replicas).await.unwrap();
    assert_eq!(orig_read, payload);

    // Case 2: Kill node-6 before transcode -> write fails on dead target, 5 reachable orphan shards unlinked, dead shard enqueued in gc/!
    if let Some(s) = rig.servers[5].take() { stop_extent_server(&s); }
    assert!(transcode_sealed_extent_to_ec(&rig.clusters[0], &rig.meta, &rig.registry, em.extent_id, pol, false).await.is_err());
    assert_eq!(count_ext_files(&rig.stores), 3, "reachable orphan EC shards leaked after partial node failure");
    assert!(!list_gc_queue(&rig.meta).unwrap().is_empty(), "unreachable shard must be enqueued to gc/");
    // Verify original 3-replica file still untouched on its replica nodes.
    for r in &em.replicas {
        assert!(local_extent_file_path(&rig.stores[(r.node_id - 1) as usize], em.extent_id).exists());
    }
    shutdown(rig);
}

#[tokio::test]
async fn ec_tiering_cas_rejects_concurrent_delete_without_resurrection_or_shard_leak() {
    use super::tiering::transcode_sealed_extent_to_ec_inner;

    let rig = boot_fix_rig(6, 4 * 1024 * 1024).await;
    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
    let payload: Vec<u8> = (0..128 * 1024usize).map(|i| ((i * 37 + 11) % 251) as u8).collect();
    let sl = replicated_append(&rig.clusters[0], em.extent_id, 1, &payload, &em.replicas, 3).await.unwrap();
    let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = st.len;
    put_extent_meta(&rig.meta, &em).unwrap();
    put_object_cas(&rig.meta, "race", ObjectManifest {
        key: "obj1".into(), size: u64::from(sl.len), etag: "\"e1\"".into(),
        content_type: "application/octet-stream".into(), version_id: 0, last_modified_ms: 1,
        inline_data: None,
        chunks: vec![ChunkRef {
            extent_id: sl.extent_id, offset: sl.offset, len: sl.len,
            crc32c: sl.crc32c, replicas: em.replicas.clone(),
        }],
    }, None).unwrap();
    assert_eq!(count_ext_files(&rig.stores), 3);

    // Deterministically delete the sole referencing object RIGHT AFTER EC shards are sealed and
    // RIGHT BEFORE cas_attach_ec_stripe runs -> extent enters Deleting, CAS rejects, 0 shards leak!
    let meta_hook = Arc::clone(&rig.meta);
    let pol = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 32 * 1024, stripe_bytes: 64 * 1024 };
    let res = transcode_sealed_extent_to_ec_inner(
        &rig.clusters[0], &rig.meta, &rig.registry, em.extent_id, pol, false,
        Some(Box::new(move || {
            assert!(delete_object_cas(&meta_hook, "race", "obj1", None).unwrap());
        })),
    ).await;
    assert!(res.is_err(), "CAS must reject attaching EC stripe to concurrently Deleting extent");
    let after = get_extent_meta(&rig.meta, em.extent_id).unwrap().unwrap();
    assert_eq!(after.state, ExtentState::Deleting, "dead extent must NOT be resurrected to Sealed");
    assert!(after.ec_stripe.is_none(), "Deleting extent must NOT acquire ec_stripe");
    assert_eq!(after.refcount, 0);
    // Only the original 3 replicas (awaiting GC unlink) remain; ALL 6 newly written EC shards were cleaned up!
    assert_eq!(count_ext_files(&rig.stores), 3, "newly created EC shards leaked on CAS conflict");
    shutdown(rig);
}

#[tokio::test]
async fn ec_tiering_cas_preserves_concurrent_copy_and_ec_source_copy_survives_delete() {
    use super::meta_coalesce::{copy_object_atomic, CopyObjectAtomicReq};
    use super::read_router::smart_read_range;
    use super::tiering::transcode_sealed_extent_to_ec_inner;

    let rig = boot_fix_rig(6, 4 * 1024 * 1024).await;
    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
    let payload: Vec<u8> = (0..128 * 1024usize).map(|i| ((i * 41 + 3) % 251) as u8).collect();
    let sl = replicated_append(&rig.clusters[0], em.extent_id, 1, &payload, &em.replicas, 3).await.unwrap();
    let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = st.len;
    put_extent_meta(&rig.meta, &em).unwrap();
    put_object_cas(&rig.meta, "bcopy", ObjectManifest {
        key: "src".into(), size: u64::from(sl.len), etag: "\"ec1\"".into(),
        content_type: "application/octet-stream".into(), version_id: 0, last_modified_ms: 1,
        inline_data: None,
        chunks: vec![ChunkRef {
            extent_id: sl.extent_id, offset: sl.offset, len: sl.len,
            crc32c: sl.crc32c, replicas: em.replicas.clone(),
        }],
    }, None).unwrap();

    // Concurrent atomic CopyObject increments refcount 1 -> 2 right before EC attach!
    let meta_hook = Arc::clone(&rig.meta);
    let pol = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 32 * 1024, stripe_bytes: 64 * 1024 };
    let (updated, unlinked) = transcode_sealed_extent_to_ec_inner(
        &rig.clusters[0], &rig.meta, &rig.registry, em.extent_id, pol, false,
        Some(Box::new(move || {
            let copied = copy_object_atomic(&meta_hook, CopyObjectAtomicReq {
                src_bucket: "bcopy".into(), src_key: "src".into(),
                dst_bucket: "bcopy".into(), dst_key: "dst".into(),
                replace_content_type: None, src_if_match: None, src_if_none_match: None,
                dst_if_match: None, dst_if_none_match: None,
            }).unwrap();
            assert_eq!(copied.key, "dst");
        })),
    ).await.unwrap();
    assert_eq!(unlinked, 3);
    assert_eq!(updated.refcount, 2, "EC CAS attach must preserve concurrent CopyObject refcount=2");
    assert!(updated.ec_stripe.is_some());

    // Delete original source -> refcount drops 2 -> 1, EC extent stays Sealed, and dst reads byte-exact!
    assert!(delete_object_cas(&rig.meta, "bcopy", "src", None).unwrap());
    let em_after = get_extent_meta(&rig.meta, em.extent_id).unwrap().unwrap();
    assert_eq!(em_after.refcount, 1);
    assert_eq!(em_after.state, ExtentState::Sealed);

    let dst = get_object(&rig.meta, "bcopy", "dst").unwrap().unwrap();
    let got = smart_read_range(
        &rig.clusters[0], &rig.meta, dst.chunks[0].extent_id,
        dst.chunks[0].offset, dst.chunks[0].len as usize, Some(dst.chunks[0].crc32c), &dst.chunks[0].replicas,
    ).await.unwrap();
    assert_eq!(got, payload);
    shutdown(rig);
}
