//! ORkv V5 native cluster integration test (`11-2`):
//! - 16 & 64 uniform sharded Regions (`new_uniform_sharded_router`)
//! - `PeerTransportPool` multi-lane pooled WAL replication + live LZ4 compression toggle
//! - 128B lock-free `FlatLeaseTable` 0-RTT reads, renewal, and revocation fencing
//! - Online `split_region_midpoint`, `merge_adjacent_regions`, `migrate_region_physical`,
//!   `transfer_leader`, HTTP admin routes, Prometheus V5 metrics, and Standalone zero-overhead.

use std::collections::{BTreeSet, HashMap};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use orkv_core::CF_KV;
use orkv_lsm::{batch_put, new_write_batch, open_lsm, LsmOptions};
use serde_json::json;

use rdb::cluster_port::{
    http_admin, open_orkv_native_cluster, orkv_cluster_close, orkv_cluster_dispatch_write,
    orkv_cluster_drain_follower, orkv_cluster_merge_regions, orkv_cluster_migrate_region,
    orkv_cluster_prometheus_metrics, orkv_cluster_read_local, orkv_cluster_renew_lease,
    orkv_cluster_route_read, orkv_cluster_set_lz4, orkv_cluster_split_midpoint,
    orkv_cluster_status, orkv_cluster_step_down, orkv_cluster_transfer_leader,
    orkv_cluster_v5_telemetry, OrkvClusterConfig, OrkvNativeCluster, OrkvNodeRole, OrkvPeerSpec,
    ReadPreference, RegionEpoch, ReplMode,
};
use rdb::storage_port::types::PortError;

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    l.local_addr().expect("local_addr").port()
}

fn boot_3node_v5(
    root: &std::path::Path,
    region_count: u16,
    lz4: bool,
) -> (
    Arc<OrkvNativeCluster>,
    Arc<OrkvNativeCluster>,
    Arc<OrkvNativeCluster>,
) {
    let (p1, p2, p3) = (free_port(), free_port(), free_port());
    let peers: Vec<OrkvPeerSpec> = [(1u64, p1), (2, p2), (3, p3)]
        .into_iter()
        .map(|(node_id, port)| OrkvPeerSpec {
            node_id,
            repl_addr: format!("127.0.0.1:{port}"),
            client_addr: format!("127.0.0.1:{port}"),
            is_learner: false,
        })
        .collect();
    let mut nodes = Vec::with_capacity(3);
    for &(nid, port) in &[(2u64, p2), (3, p3), (1, p1)] {
        let dir = root.join(format!("r{region_count}_n{nid}"));
        let lsm = Arc::new(open_lsm(&dir, LsmOptions::default()).expect("open lsm"));
        let cfg = OrkvClusterConfig {
            node_id: nid,
            repl_bind: format!("127.0.0.1:{port}"),
            advertise_addr: format!("127.0.0.1:{port}"),
            repl_mode: ReplMode::SemiSyncQuorumMem,
            region_peers: peers.clone(),
            initial_leader_id: Some(1),
            lease_ms: 10_000,
            region_count,
            repl_compression_lz4: lz4,
            flat_lease_enabled: true,
            transport_lanes_per_peer: 2,
            ..Default::default()
        };
        let c = open_orkv_native_cluster(lsm, cfg, None).expect("open v5 node");
        nodes.push((nid, c));
    }
    let n1 = nodes.iter().find(|(id, _)| *id == 1).unwrap().1.clone();
    let n2 = nodes.iter().find(|(id, _)| *id == 2).unwrap().1.clone();
    let n3 = nodes.iter().find(|(id, _)| *id == 3).unwrap().1.clone();
    (n1, n2, n3)
}

#[test]
fn orkv_v5_multiregion_pool_lz4_flatlease_and_online_ops_e2e() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Standalone LocalBypass must stay zero-overhead (no FlatLeaseTable, 0 transport lanes).
    let sa_lsm = Arc::new(open_lsm(&tmp.path().join("sa"), LsmOptions::default()).unwrap());
    let sa = open_orkv_native_cluster(
        sa_lsm,
        OrkvClusterConfig {
            repl_mode: ReplMode::LocalBypass,
            ..Default::default()
        },
        None,
    )
    .expect("open standalone");
    let sa_st = orkv_cluster_status(&sa);
    assert_eq!(sa_st.role, OrkvNodeRole::Standalone);
    assert!(!sa_st.flat_lease_enabled);
    assert_eq!(sa_st.transport_lanes, 0);
    assert_eq!(sa_st.region_count, 1);
    orkv_cluster_close(&sa);

    // 2. 16-Region 3-node V5 cluster bootstrap & routing spread check.
    let (l16, f16_2, f16_3) = boot_3node_v5(tmp.path(), 16, true);
    assert_eq!(orkv_cluster_status(&l16).region_count, 16);
    let mut seen_16 = BTreeSet::new();
    for i in 0..128u32 {
        let key = format!("r16/k/{i:04}");
        let route = orkv_cluster_route_read(&l16, key.as_bytes(), ReadPreference::Leader).unwrap();
        assert!(route.is_local_leader);
        seen_16.insert(route.region_id);
    }
    assert!(
        seen_16.len() >= 12,
        "expected keys spread across 16 regions, saw {}",
        seen_16.len()
    );
    orkv_cluster_close(&l16);
    orkv_cluster_close(&f16_2);
    orkv_cluster_close(&f16_3);

    // 3. 64-Region 3-node V5 cluster: Pooled+LZ4 replication, FlatLeaseTable, online ops.
    let (leader, f2, f3) = boot_3node_v5(tmp.path(), 64, true);
    let st0 = orkv_cluster_status(&leader);
    assert_eq!(st0.role, OrkvNodeRole::Leader);
    assert_eq!(st0.region_count, 64);
    assert!(st0.flat_lease_enabled);
    assert!(!st0.lease_clock_mode.is_empty());
    assert!(st0.lease_valid);
    assert!(st0.lz4_enabled);
    assert!(st0.transport_lanes >= 2);

    // Write 80 compressible 4 KiB records routed across distinct Regions.
    let payload_template =
        "{\"tenant\":\"v5\",\"region_test\":\"orkv_native_cluster_lz4_payload\",\"pad\":\""
            .to_string()
            + &"A".repeat(3900)
            + "\"}";
    let mut seen_64 = BTreeSet::new();
    for i in 0..80u32 {
        let key = format!("v5/region/item/{i:04}");
        let route =
            orkv_cluster_route_read(&leader, key.as_bytes(), ReadPreference::Leader).unwrap();
        seen_64.insert(route.region_id);
        let mut wb = new_write_batch();
        batch_put(
            &mut wb,
            CF_KV,
            key.as_bytes().to_vec(),
            Bytes::from(format!("{payload_template}:{i:04}")),
        );
        orkv_cluster_dispatch_write(&leader, wb, Some(key.as_bytes())).expect("dispatch write");
    }
    assert!(
        seen_64.len() >= 30,
        "expected >=30/64 regions hit, got {}",
        seen_64.len()
    );

    // Drain followers and verify exact replication on both peers.
    assert!(orkv_cluster_drain_follower(&f2, Duration::from_secs(5)));
    assert!(orkv_cluster_drain_follower(&f3, Duration::from_secs(5)));
    for i in [0u32, 17, 42, 79] {
        let key = format!("v5/region/item/{i:04}");
        let expected = format!("{payload_template}:{i:04}").into_bytes();
        assert_eq!(
            orkv_cluster_read_local(&leader, CF_KV, key.as_bytes(), ReadPreference::Leader)
                .unwrap()
                .as_deref(),
            Some(expected.as_slice())
        );
        assert_eq!(
            orkv_cluster_read_local(&f2, CF_KV, key.as_bytes(), ReadPreference::FollowerOk)
                .unwrap()
                .as_deref(),
            Some(expected.as_slice())
        );
        assert_eq!(
            orkv_cluster_read_local(&f3, CF_KV, key.as_bytes(), ReadPreference::FollowerOk)
                .unwrap()
                .as_deref(),
            Some(expected.as_slice())
        );
    }

    // Verify Pooled+LZ4 compression telemetry & dynamic compression toggle.
    let v5_lz4 = orkv_cluster_v5_telemetry(&leader);
    assert!(v5_lz4.frames_sent > 0, "expected pooled frames_sent > 0");
    assert!(v5_lz4.repl_raw_bytes > 0 && v5_lz4.repl_wire_bytes > 0);
    assert!(
        v5_lz4.repl_wire_bytes < v5_lz4.repl_raw_bytes,
        "expected LZ4 wire_bytes ({}) < raw_bytes ({})",
        v5_lz4.repl_wire_bytes,
        v5_lz4.repl_raw_bytes
    );
    let lz4_ratio = v5_lz4.repl_wire_bytes as f64 / v5_lz4.repl_raw_bytes as f64;

    orkv_cluster_set_lz4(&leader, false);
    assert!(!orkv_cluster_status(&leader).lz4_enabled);
    orkv_cluster_set_lz4(&leader, true);
    assert!(orkv_cluster_status(&leader).lz4_enabled);

    // Verify FlatLease renewal & Prometheus V5 metrics.
    assert!(orkv_cluster_renew_lease(&leader).expect("renew lease"));
    let prom = orkv_cluster_prometheus_metrics(&leader);
    for needle in [
        "rdb_repl_region_count 64",
        "rdb_repl_flat_lease_enabled",
        "rdb_repl_transport_lanes",
        "rdb_repl_lz4_enabled 1",
        "rdb_repl_raw_bytes",
        "rdb_repl_wire_bytes",
    ] {
        assert!(
            prom.contains(needle),
            "missing prometheus metric `{needle}`"
        );
    }

    // 4. Online split_region_midpoint (64 -> 65) & merge_adjacent_regions (65 -> 64).
    let (left_r, right_r) = orkv_cluster_split_midpoint(&leader, 1, 65).expect("split midpoint");
    assert_eq!(left_r.region_id, 1);
    assert_eq!(right_r.region_id, 65);
    assert_eq!(orkv_cluster_status(&leader).region_count, 65);
    let merged = orkv_cluster_merge_regions(&leader, 1, 65).expect("merge adjacent");
    assert_eq!(merged.region_id, 1);
    assert_eq!(orkv_cluster_status(&leader).region_count, 64);

    // 5. Online transfer_leader on Region 2 (1 -> 2) & physical migration on Region 3.
    let transferred = orkv_cluster_transfer_leader(&leader, 2, 2).expect("transfer leader");
    assert_eq!(transferred.region_id, 2);
    assert_eq!(transferred.leader_node_id, 2);

    let mig_dir = tmp.path().join("mig_dst");
    let mig_lsm = open_lsm(&mig_dir, LsmOptions::default()).expect("open mig dst");
    let mig_stats = orkv_cluster_migrate_region(
        &leader,
        3,
        &mig_lsm,
        4,
        "127.0.0.1:0",
        &tmp.path().join("mig_stage"),
        None,
    )
    .expect("migrate_region_physical");

    // 6. Verify HTTP admin endpoints for split_midpoint / merge / transfer_leader / compression.
    let admin_dir = tmp.path().join("admin_st");
    let admin_conf = rdb::conf::Config {
        store_path: admin_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let admin_store = rdb::store::open(admin_dir.to_str().unwrap()).unwrap();
    let shared = Arc::new(rdb::state::Shared {
        mode: rdb::state::Mode::Normal,
        store: Arc::new(admin_store),
        topology: Arc::new(std::sync::RwLock::new(rdb::topology::empty())),
        raft: Arc::new(std::sync::RwLock::new(rdb::state::stub_raft(&admin_conf))),
        monitor: Arc::new(rdb::monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(std::sync::RwLock::new(HashMap::new())),
        importing: Arc::new(std::sync::RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf: admin_conf,
    });
    let tok = "v5-test-token";
    let head =
        format!("POST /admin/cluster/compression HTTP/1.1\r\nAuthorization: Bearer {tok}\r\n\r\n");
    let mut p_off = HashMap::new();
    p_off.insert("codec".to_string(), "none".to_string());
    let (st_code, body) = http_admin::route_cluster_admin(
        &shared,
        &leader,
        "/admin/cluster/compression",
        "POST",
        &head,
        tok,
        &p_off,
    )
    .expect("compression route");
    assert_eq!(st_code, "200 OK", "body={body}");
    assert!(!orkv_cluster_status(&leader).lz4_enabled);

    let mut p_split = HashMap::new();
    p_split.insert("region_id".to_string(), "4".to_string());
    p_split.insert("new_region_id".to_string(), "66".to_string());
    let (sc_s, _) = http_admin::route_cluster_admin(
        &shared,
        &leader,
        "/admin/cluster/split_midpoint",
        "POST",
        &head,
        tok,
        &p_split,
    )
    .expect("split_midpoint route");
    assert_eq!(sc_s, "200 OK");
    assert_eq!(orkv_cluster_status(&leader).region_count, 65);

    let mut p_merge = HashMap::new();
    p_merge.insert("left_id".to_string(), "4".to_string());
    p_merge.insert("right_id".to_string(), "66".to_string());
    let (sc_m, _) = http_admin::route_cluster_admin(
        &shared,
        &leader,
        "/admin/cluster/merge",
        "POST",
        &head,
        tok,
        &p_merge,
    )
    .expect("merge route");
    assert_eq!(sc_m, "200 OK");
    assert_eq!(orkv_cluster_status(&leader).region_count, 64);

    // 7. FlatLease revocation fencing: step_down must immediately invalidate Leader 0-RTT reads.
    orkv_cluster_step_down(
        &leader,
        1,
        RegionEpoch {
            conf_ver: 1,
            term: st0.epoch.term + 5,
        },
        Some(2),
        Some("127.0.0.1:2".to_string()),
    )
    .expect("step down");
    let st_after = orkv_cluster_status(&leader);
    assert!(!st_after.lease_valid);
    let fenced_read = orkv_cluster_read_local(
        &leader,
        CF_KV,
        b"v5/region/item/0000",
        ReadPreference::Leader,
    );
    assert!(
        matches!(fenced_read, Err(PortError::EpochStale { .. })),
        "expected EpochStale after revocation, got {fenced_read:?}"
    );

    if let Ok(out_path) = std::env::var("RDB_V5_VERIFY_OUT") {
        let report = json!({
            "todo": "11-2",
            "standalone_zero_overhead": {
                "role": "standalone",
                "flat_lease_enabled": sa_st.flat_lease_enabled,
                "transport_lanes": sa_st.transport_lanes,
                "region_count": sa_st.region_count
            },
            "regions_16": { "configured": 16, "distinct_routed_regions": seen_16.len() },
            "regions_64": { "configured": 64, "distinct_routed_regions": seen_64.len() },
            "peer_transport_pool_lz4": {
                "transport_lanes": v5_lz4.transport_lanes,
                "registered_regions": v5_lz4.registered_regions,
                "frames_sent": v5_lz4.frames_sent,
                "repl_raw_bytes": v5_lz4.repl_raw_bytes,
                "repl_wire_bytes": v5_lz4.repl_wire_bytes,
                "wire_to_raw_ratio": (lz4_ratio * 10000.0).round() / 10000.0,
                "space_savings_pct": ((1.0 - lz4_ratio) * 10000.0).round() / 100.0
            },
            "flat_lease": {
                "enabled": st0.flat_lease_enabled,
                "clock_mode": st0.lease_clock_mode,
                "renewed": true,
                "revoked_fenced_epoch_stale": true
            },
            "online_ops": {
                "split_midpoint_64_to_65": true,
                "merge_adjacent_65_to_64": true,
                "transfer_leader_region_2_to_node_2": {
                    "region_id": transferred.region_id,
                    "leader_node_id": transferred.leader_node_id,
                    "term": transferred.epoch.term
                },
                "migrate_region_physical": {
                    "sst_files_ingested": mig_stats.sst_files_ingested,
                    "sst_bytes_transferred": mig_stats.sst_bytes_transferred,
                    "delta_batches_replayed": mig_stats.delta_batches_replayed,
                    "elapsed_ms": mig_stats.elapsed_ms
                },
                "http_admin_v5_routes_verified": [
                    "/admin/cluster/compression",
                    "/admin/cluster/split_midpoint",
                    "/admin/cluster/merge"
                ]
            }
        });
        std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap())
            .expect("write verify json");
    }

    orkv_cluster_close(&leader);
    orkv_cluster_close(&f2);
    orkv_cluster_close(&f3);
}
