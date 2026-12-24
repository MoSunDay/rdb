//! Backend-agnostic `ClusterRuntimePort` & `legacy_guard` contract suite (02-3).

use rdb::cluster_port::{
    advance_region_epoch, check_write_fence, cluster_topology_snapshot, current_epoch,
    health_and_readiness, is_standalone, is_writable_leader, mode, native_cluster_runtime,
    route_read, set_native_ready, split_region_route, standalone_runtime, ClusterMode,
    KeyRegionRoute, ReadPreference, RegionEpoch, WriteFenceResult,
};
use rdb::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
use rdb::storage_port::types::PortError;

#[test]
fn contract_cluster_runtime_standalone_bypass_and_native_epoch_fencing() {
    // 1. Standalone LocalBypass: 0 locks, 0 network, immediate readiness.
    let solo = standalone_runtime(1, "127.0.0.1:6379");
    assert_eq!(mode(&solo), ClusterMode::Standalone);
    assert!(is_standalone(&solo));
    let r = route_read(&solo, b"kv/any_key", ReadPreference::Leader).unwrap();
    assert!(r.is_local_leader);
    let ep = is_writable_leader(&solo, b"kv/any_key").unwrap();
    assert_eq!(ep, current_epoch(&solo));
    assert!(matches!(
        check_write_fence(&solo, b"kv/any_key", Some(ep)),
        WriteFenceResult::Allowed { .. }
    ));
    let hz = health_and_readiness(&solo);
    assert!(hz.alive && hz.ready && hz.mode == ClusterMode::Standalone);
    assert_eq!(cluster_topology_snapshot(&solo).regions.len(), 1);

    // 2. NativeCluster: Key-Range Regions, split, epoch advance, stale fencing.
    let root_region = KeyRegionRoute {
        region_id: 1,
        epoch: RegionEpoch {
            conf_ver: 1,
            term: 1,
        },
        leader_node_id: 1,
        leader_addr: "127.0.0.1:7001".into(),
        is_local_leader: true,
        start_key: Vec::new(),
        end_key: Vec::new(),
    };
    let cluster = native_cluster_runtime(1, "127.0.0.1:7001", vec![root_region]).unwrap();
    assert_eq!(mode(&cluster), ClusterMode::NativeCluster);
    assert!(!is_standalone(&cluster));

    // Split whole keyspace at `kv/m` (zero CRC16 / 16,384-slot hashing).
    let (left, right) = split_region_route(&cluster, 1, b"kv/m".to_vec(), 2).unwrap();
    assert_eq!(left.epoch.conf_ver, 2);
    assert_eq!(right.region_id, 2);
    assert_eq!(
        route_read(&cluster, b"kv/alpha", ReadPreference::Leader)
            .unwrap()
            .region_id,
        1
    );
    assert_eq!(
        route_read(&cluster, b"kv/zeta", ReadPreference::FollowerOk)
            .unwrap()
            .region_id,
        2
    );

    // Stale conf_ver=1 write must be fenced out with StaleEpoch.
    let stale = check_write_fence(
        &cluster,
        b"kv/alpha",
        Some(RegionEpoch {
            conf_ver: 1,
            term: 1,
        }),
    );
    assert!(matches!(stale, WriteFenceResult::StaleEpoch { .. }));

    // Transfer region 2 leadership to node 2 at term=2 -> local writes rejected with leader_hint.
    advance_region_epoch(
        &cluster,
        2,
        RegionEpoch {
            conf_ver: 2,
            term: 2,
        },
        Some((2, "127.0.0.1:7002".into())),
    )
    .unwrap();
    assert!(matches!(
        check_write_fence(&cluster, b"kv/zeta", None),
        WriteFenceResult::NotLeader {
            region_id: 2,
            leader_hint: Some(ref h)
        } if h == "127.0.0.1:7002"
    ));
    assert!(matches!(
        is_writable_leader(&cluster, b"kv/zeta"),
        Err(PortError::EpochStale {
            leader_hint: Some(ref h),
            ..
        }) if h == "127.0.0.1:7002"
    ));

    // Readiness toggle and topology snapshot reflect both peers.
    set_native_ready(&cluster, false);
    assert!(!health_and_readiness(&cluster).ready);
    set_native_ready(&cluster, true);
    assert!(health_and_readiness(&cluster).ready);
    let snap = cluster_topology_snapshot(&cluster);
    assert_eq!(snap.regions.len(), 2);
    assert_eq!(snap.peer_addrs, vec!["127.0.0.1:7001", "127.0.0.1:7002"]);
    assert_eq!(KV_SLOT_FREE_PREFIX, b"kv/");
}

#[cfg(feature = "backend-orkv")]
#[test]
fn orkv_native_cluster_local_bypass_lease_and_metrics_contract() {
    use orkv_core::CF_KV;
    use orkv_lsm::{batch_put, new_write_batch, open_lsm, LsmOptions};
    use rdb::cluster_port::{
        check_write_fence, open_orkv_native_cluster, orkv_cluster_close,
        orkv_cluster_dispatch_write, orkv_cluster_prometheus_metrics, orkv_cluster_read_local,
        orkv_cluster_runtime, orkv_cluster_status, OrkvClusterConfig, OrkvNodeRole, ReadPreference,
        ReplMode, WriteFenceResult,
    };
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let lsm = Arc::new(open_lsm(dir.path(), LsmOptions::default()).unwrap());
    let cfg = OrkvClusterConfig {
        node_id: 1,
        repl_mode: ReplMode::LocalBypass,
        advertise_addr: "127.0.0.1:6379".into(),
        ..Default::default()
    };
    let cl = open_orkv_native_cluster(Arc::clone(&lsm), cfg, None).unwrap();
    assert_eq!(orkv_cluster_status(&cl).role, OrkvNodeRole::Standalone);
    let port = orkv_cluster_runtime(Arc::clone(&cl));
    assert!(matches!(
        check_write_fence(&port, b"kv/alpha", None),
        WriteFenceResult::Allowed { .. }
    ));

    let mut wb = new_write_batch();
    batch_put(
        &mut wb,
        CF_KV,
        b"kv/alpha".to_vec(),
        bytes::Bytes::from_static(b"v1"),
    );
    orkv_cluster_dispatch_write(&cl, wb, Some(b"kv/alpha")).unwrap();
    assert_eq!(
        orkv_cluster_read_local(&cl, CF_KV, b"kv/alpha", ReadPreference::Leader)
            .unwrap()
            .as_deref(),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        orkv_cluster_read_local(&cl, CF_KV, b"kv/alpha", ReadPreference::AnalyticalLearner)
            .unwrap()
            .as_deref(),
        Some(b"v1".as_slice())
    );
    let prom = orkv_cluster_prometheus_metrics(&cl);
    assert!(prom.contains("rdb_repl_lag_seqs "));
    assert!(prom.contains("rdb_repl_epoch 1"));
    assert!(prom.contains(r#"rdb_repl_role{role="standalone"} 0"#));
    orkv_cluster_close(&cl);
}
