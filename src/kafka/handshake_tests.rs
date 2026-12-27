use super::*;

#[test]
fn advertise_rewrites_wildcards() {
    assert_eq!(
        advertise("0.0.0.0:9092", "", 0),
        ("localhost".to_string(), 9092)
    );
    assert_eq!(
        advertise("10.1.2.3:9099", "", 0),
        ("10.1.2.3".to_string(), 9099)
    );
    assert_eq!(advertise("[::1]:9092", "", 0), ("::1".to_string(), 9092));
    assert_eq!(advertise("bogus", "", 0), ("localhost".to_string(), 9092));
}

#[test]
fn advertise_overrides_win() {
    // The production pattern: wildcard bind + explicit advertisement.
    assert_eq!(
        advertise("0.0.0.0:19092", "broker.example", 9092),
        ("broker.example".to_string(), 9092)
    );
    // Host override alone keeps the bind port.
    assert_eq!(
        advertise("0.0.0.0:19092", "broker.example", 0),
        ("broker.example".to_string(), 19092)
    );
    // Port override alone keeps the (non-wildcard) bind host.
    assert_eq!(
        advertise("10.1.2.3:19092", "", 9092),
        ("10.1.2.3".to_string(), 9092)
    );
}

#[test]
fn api_versions_v0_and_v3_shapes() {
    // The advertised table = implemented_apis() in order (20 rows
    // after P3 added the six coordinator apis, Batch 2 added
    // ListGroups/DeleteGroups and the P3 backfill added the five
    // topic-admin/epoch rows).
    let want = super::super::implemented_apis();
    assert_eq!(want.len(), 22);

    let v0 = api_versions_body(0, 0, false);
    let mut r = Reader::new(&v0);
    assert_eq!(r.i16(), Some(0));
    assert_eq!(r.array_len(), Some(Some(want.len())));
    for (key, lo, hi) in &want {
        assert_eq!(
            [r.i16(), r.i16(), r.i16()],
            [Some(*key), Some(*lo), Some(*hi)]
        );
    }
    assert_eq!(r.remaining(), 0, "no throttle on v0");

    let v3 = api_versions_body(3, 0, false);
    let mut r = Reader::new(&v3);
    assert_eq!(r.i16(), Some(0));
    assert_eq!(r.compact_array_len(), Some(Some(want.len())));
    for (key, lo, hi) in &want {
        assert_eq!(
            [r.i16(), r.i16(), r.i16()],
            [Some(*key), Some(*lo), Some(*hi)]
        );
        assert_eq!(r.skip_tagged_fields(), Some(()));
    }
    assert_eq!(r.i32(), Some(0), "throttle AFTER the array on v3");
    assert_eq!(r.skip_tagged_fields(), Some(()), "trailing tagged section");
    assert_eq!(r.remaining(), 0);
}

#[test]
fn api_versions_sasl_rows_only_when_enabled() {
    // Token on: 22 rows, key-sorted -- SaslHandshake(17) between
    // ListGroups(16) and CreateTopics(19); SaslAuthenticate(36)
    // between DescribeConfigs(32) and CreatePartitions(37).
    let sasl_on = api_versions_body(0, 0, true);
    let mut r = Reader::new(&sasl_on);
    assert_eq!(r.i16(), Some(0));
    assert_eq!(r.array_len(), Some(Some(24)));
    let mut keys = Vec::new();
    for _ in 0..24 {
        keys.push(r.i16().unwrap());
        r.i16();
        r.i16();
    }
    assert_eq!(
        keys,
        vec![
            0, 1, 2, 3, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 32, 36,
            37, 42
        ]
    );
    assert_eq!(r.remaining(), 0);
}

#[test]
fn metadata_request_parses_v0_and_v8() {
    let mut v0 = Vec::new();
    put_i32(&mut v0, -1); // null topic array
    assert!(matches!(
        parse_metadata_req(&mut Reader::new(&v0), 0),
        Some(TopicRequest::All)
    ));
    let mut v8 = Vec::new();
    put_i32(&mut v8, 1);
    put_string(&mut v8, "t1");
    put_bool(&mut v8, true); // allow_auto
    put_bool(&mut v8, false); // include_cluster_authorized_ops
    put_bool(&mut v8, false); // include_topic_authorized_ops (v8+)
    match parse_metadata_req(&mut Reader::new(&v8), 8) {
        Some(TopicRequest::Names(n)) => assert_eq!(n, vec![Some("t1".to_string())]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn metadata_v8_body_layout() {
    let body = metadata_body(
        8,
        vec![TopicMeta {
            name: "t1".into(),
            error: 0,
            partitions: vec![0],
        }],
        &("127.0.0.1".to_string(), 9092),
    );
    let mut r = Reader::new(&body);
    assert_eq!(r.i32(), Some(0)); // throttle
    assert_eq!(r.array_len(), Some(Some(1))); // brokers
    assert_eq!(r.i32(), Some(1)); // node_id
    assert_eq!(r.string(), Some("127.0.0.1".into()));
    assert_eq!(r.i32(), Some(9092));
    assert_eq!(r.nullable_string(), Some(None)); // rack (v1+)
    assert_eq!(r.nullable_string(), Some(Some("rdb-lite".into()))); // cluster_id (v3+)
    assert_eq!(r.i32(), Some(1)); // controller
    assert_eq!(r.array_len(), Some(Some(1))); // topics
    assert_eq!(r.i16(), Some(0)); // topic error
    assert_eq!(r.string(), Some("t1".into()));
    assert_eq!(r.boolean(), Some(false)); // is_internal
    assert_eq!(r.array_len(), Some(Some(1))); // partitions
    assert_eq!(r.i16(), Some(0));
    assert_eq!(r.i32(), Some(0)); // index
    assert_eq!(r.i32(), Some(1)); // leader
    assert_eq!(r.i32(), Some(-1), "leader_epoch (v7+) unknown sentinel");
    assert_eq!(r.array_len(), Some(Some(1))); // replicas
    assert_eq!(r.i32(), Some(1));
    assert_eq!(r.array_len(), Some(Some(1))); // isr
    assert_eq!(r.i32(), Some(1));
    assert_eq!(r.array_len(), Some(Some(0))); // offline
    assert_eq!(r.i32(), Some(i32::MIN)); // topic_authorized_ops
    assert_eq!(r.i32(), Some(i32::MIN)); // cluster_authorized_ops
    assert_eq!(r.remaining(), 0);
}

#[test]
fn multi_broker_metadata_and_coordinator_routing() {
    use crate::cluster_port::ClusterMode;
    use crate::kafka::log_adapter::{durability_for_acks, DurabilityPolicy};
    let mut cfg = crate::state::testutil::test_config();
    cfg.bind = "10.0.0.1:6379".to_string();
    cfg.cluster_mode = ClusterMode::NativeCluster;
    let sh = crate::state::testutil::shared_with(cfg);
    {
        let mut topo = sh.topology.write().unwrap();
        topo.stable_addrs = vec![
            "10.0.0.1:6379".to_string(),
            "10.0.0.2:9092".to_string(),
            "10.0.0.3:9092".to_string(),
        ];
    }
    let ad = ("10.0.0.1".to_string(), 9092);
    let (ctrl, brokers) = cluster_brokers(&sh, &ad);
    assert_eq!(brokers.len(), 3);
    assert_eq!(ctrl, 1);
    assert_eq!(brokers[0].host, "10.0.0.1");
    assert_eq!(brokers[1].host, "10.0.0.2");
    assert_eq!(brokers[2].host, "10.0.0.3");
    let topics = vec![TopicMeta {
        name: "orders".into(),
        error: errors::NONE,
        partitions: vec![0, 1],
    }];
    let leaders = vec![vec![(1, 1), (2, 1)]];
    let body = metadata_body_cluster(7, &topics, ctrl, &brokers, &leaders);
    let mut r = Reader::new(&body);
    assert_eq!(r.i32(), Some(0)); // throttle
    assert_eq!(r.array_len(), Some(Some(3)));
    let c1 = coordinator_broker(&sh, &ad, "grp-alpha");
    let c2 = coordinator_broker(&sh, &ad, "grp-alpha");
    assert_eq!(c1, c2);
    assert_eq!(
        durability_for_acks(-1, ClusterMode::NativeCluster),
        DurabilityPolicy::SyncQuorumDisk
    );
    assert_eq!(
        durability_for_acks(-1, ClusterMode::Standalone),
        DurabilityPolicy::SemiSyncQuorumMem
    );
}
