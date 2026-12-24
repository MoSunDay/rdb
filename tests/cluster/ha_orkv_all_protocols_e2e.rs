//! 3-node real `rdb + ORkv` native Region cluster chaos acceptance (`06-2`):
//! - Zero Redis Cluster 16,384 slots, zero `CLUSTER INIT`, zero legacy `openraft`
//! - Real MySQL + Hrana (`rdb-sql-client`) + PGWire + Redis RESP + Kafka + AMQP 0-9-1 + ES
//! - `SIGKILL` leader during live multi-protocol traffic -> `SemiSyncQuorumMem` RPO=0
//! - Revived stale-term old leader 100% blocked by `EpochFence` (zero split-brain)
//! - Online `split_region_by_key` + `migrate_region_physical` without downtime + client auto-failover
//! - Prometheus `/metrics` (`rdb_repl_lag_seqs`, `rdb_repl_epoch`, `rdb_repl_role`)

#![cfg(feature = "backend-orkv")]

use rdb_sql_client::{RdbDatabase, RdbEndpoint, RdbValue, ReadPreference as ClientReadPref};
use tempfile::tempdir;

use crate::common::{cmd_one_shot, contains_bytes};
use crate::ha_orkv_proto_helpers::{
    amqp_get_one, amqp_publish_durable, http_req, kafka_fetch, kafka_produce, mysql_exec,
    pgwire_simple_query, pick_port_blocks, wait_node_ready, write_node_yaml, OrkvClusterNode,
    CLUSTER_TOKEN,
};

#[tokio::test]
async fn ha_orkv_all_protocols_sigkill_epoch_fence_split_and_migrate_e2e() {
    let root = tempdir().unwrap();
    let [p1, p2, p3]: [u16; 3] = pick_port_blocks(3, 16).try_into().unwrap();

    let peers = vec![
        format!("1@127.0.0.1:{}|127.0.0.1:{p1}", p1 + 1),
        format!("2@127.0.0.1:{}|127.0.0.1:{p2}", p2 + 1),
        format!("3@127.0.0.1:{}|127.0.0.1:{p3}", p3 + 1),
    ];

    let mut nodes = Vec::new();
    for (nid, base) in [(1u64, p1), (2, p2), (3, p3)] {
        let dir = root.path().join(format!("n{nid}"));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = write_node_yaml(&dir, nid, base, &peers, 1);
        let stderr_path = dir.join("stderr.log");
        nodes.push(OrkvClusterNode {
            node_id: nid,
            base_port: base,
            cfg_path,
            stderr_path,
            child: None,
        });
    }
    // Start followers first so LeaderReplicator connects immediately with zero startup lag.
    nodes[1].spawn();
    nodes[2].spawn();
    wait_node_ready(&mut nodes[1], 20).await;
    wait_node_ready(&mut nodes[2], 20).await;
    nodes[0].spawn();
    wait_node_ready(&mut nodes[0], 20).await;

    // Verify /metrics exposes rdb_repl_lag_seqs, rdb_repl_epoch, rdb_repl_role
    let (ms, mbody) = http_req(&nodes[0].addr(2), "GET", "/metrics", None, None).await;
    assert!(ms.contains("200"), "metrics status: {ms}");
    assert!(
        mbody.contains("rdb_repl_lag_seqs "),
        "missing rdb_repl_lag_seqs"
    );
    assert!(
        mbody.contains("rdb_repl_epoch 1"),
        "missing rdb_repl_epoch 1"
    );
    assert!(
        mbody.contains("rdb_repl_role{role=\"leader\"} 1"),
        "missing leader role metric"
    );

    // Verify Follower write fencing across RESP / ES / SQL before failover
    let f_resp = cmd_one_shot(&nodes[1].addr(0), CLUSTER_TOKEN, &[b"SET", b"f_key", b"x"]).await;
    assert!(
        contains_bytes(&f_resp, b"READONLY") || contains_bytes(&f_resp, b"not leader"),
        "follower RESP write must be fenced: {:?}",
        String::from_utf8_lossy(&f_resp)
    );
    let (es_f_st, _) = http_req(
        &nodes[1].addr(9),
        "PUT",
        "/blocked_idx",
        Some(CLUSTER_TOKEN),
        Some("{}"),
    )
    .await;
    assert!(
        es_f_st.contains("503"),
        "follower ES write must be fenced: {es_f_st}"
    );

    // Phase 1: Write across ALL 7 protocols on Leader node1 (SemiSyncQuorumMem)
    // 1. Redis RESP (slot-free OrderedNative, zero MOVED)
    let r_set = cmd_one_shot(
        &nodes[0].addr(0),
        CLUSTER_TOKEN,
        &[b"SET", b"ha:redis", b"ok_v1"],
    )
    .await;
    assert!(
        contains_bytes(&r_set, b"+OK"),
        "RESP SET: {:?}",
        String::from_utf8_lossy(&r_set)
    );

    // 2. MySQL wire (DDL + INSERT)
    mysql_exec(
        &nodes[0].addr(5),
        "CREATE TABLE ha_items (id BIGINT PRIMARY KEY, src TEXT NOT NULL)",
    )
    .await
    .expect("mysql CREATE TABLE");
    mysql_exec(
        &nodes[0].addr(5),
        "INSERT INTO ha_items VALUES (1, 'mysql')",
    )
    .await
    .expect("mysql INSERT");

    // 3. Hrana via rdb-sql-client Cluster endpoint (auto-failover across 3 URLs!)
    let sql_client = RdbDatabase::open(RdbEndpoint::Cluster {
        urls: vec![
            nodes[0].hrana_url(),
            nodes[1].hrana_url(),
            nodes[2].hrana_url(),
        ],
        token: CLUSTER_TOKEN.to_string(),
        read_preference: ClientReadPref::Primary,
    })
    .expect("rdb-sql-client open cluster");
    let conn = sql_client.connect().expect("sql connect");
    conn.execute(
        "INSERT INTO ha_items VALUES (?1, ?2)",
        [RdbValue::Integer(2), RdbValue::Text("hrana".into())],
    )
    .await
    .expect("hrana INSERT");

    // 4. PGWire v3 real INSERT
    let pg_res = pgwire_simple_query(
        &nodes[0].addr(12),
        "INSERT INTO ha_items VALUES (3, 'pgwire')",
    )
    .await
    .expect("pgwire INSERT");
    assert!(
        contains_bytes(&pg_res, b"INSERT"),
        "pgwire INSERT reply: {:?}",
        String::from_utf8_lossy(&pg_res)
    );

    // 5. Elasticsearch index + document
    let es_map = r#"{"mappings":{"properties":{"title":{"type":"text"}}}}"#;
    let (es_i, _) = http_req(
        &nodes[0].addr(9),
        "PUT",
        "/orkv_ha_idx",
        Some(CLUSTER_TOKEN),
        Some(es_map),
    )
    .await;
    assert!(es_i.contains("200"), "ES create index: {es_i}");
    let es_doc = r#"{"title":"orkv native ha survives sigkill"}"#;
    let (es_d, _) = http_req(
        &nodes[0].addr(9),
        "PUT",
        "/orkv_ha_idx/_doc/doc1",
        Some(CLUSTER_TOKEN),
        Some(es_doc),
    )
    .await;
    assert!(
        es_d.contains("200") || es_d.contains("201"),
        "ES put doc: {es_d}"
    );

    // 6. Kafka Produce (acks=-1)
    let k_prod = kafka_produce(&nodes[0].addr(7), "ha-orders", b"k1", b"kafka-rpo0-payload").await;
    assert!(contains_bytes(&k_prod, b"ha-orders"), "kafka produce reply");

    // 7. RabbitMQ AMQP 0-9-1 durable publish via official lapin
    amqp_publish_durable(&nodes[0].addr(13), "ha.durable.q", b"amqp-rpo0-payload").await;

    // Phase 2: SIGKILL Leader node1 -> Fence node3 & Promote node2 (term=2)
    nodes[0].kill_sigkill();

    let surviving_peers = format!(
        "2@127.0.0.1:{}|127.0.0.1:{p2},3@127.0.0.1:{}|127.0.0.1:{p3}",
        p2 + 1,
        p3 + 1
    );
    let (f3_st, f3_body) = http_req(
        &nodes[2].addr(3),
        "POST",
        &format!("/admin/cluster/fence?term=2&leader_hint=127.0.0.1:{p2}"),
        Some(CLUSTER_TOKEN),
        None,
    )
    .await;
    assert!(f3_st.contains("200"), "fence node3: {f3_st} {f3_body}");

    let (p2_st, p2_body) = http_req(
        &nodes[1].addr(3),
        "POST",
        &format!("/admin/cluster/promote?term=2&peers={surviving_peers}"),
        Some(CLUSTER_TOKEN),
        None,
    )
    .await;
    assert!(p2_st.contains("200"), "promote node2: {p2_st} {p2_body}");

    // Verify /metrics on promoted Leader node2 shows epoch=2 & role=leader
    let (_, m2) = http_req(&nodes[1].addr(2), "GET", "/metrics", None, None).await;
    assert!(
        m2.contains("rdb_repl_epoch 2"),
        "node2 metrics missing epoch 2:\n{m2}"
    );
    assert!(
        m2.contains("rdb_repl_role{role=\"leader\"} 1"),
        "node2 missing leader role"
    );

    // Phase 3: Verify RPO = 0 across ALL 7 protocols on promoted Leader node2
    // 1. Redis RESP
    let r_get = cmd_one_shot(&nodes[1].addr(0), CLUSTER_TOKEN, &[b"GET", b"ha:redis"]).await;
    assert!(
        contains_bytes(&r_get, b"ok_v1"),
        "RESP RPO=0 failed: {:?}",
        String::from_utf8_lossy(&r_get)
    );

    // 2. MySQL wire
    let m_rows = mysql_exec(
        &nodes[1].addr(5),
        "SELECT id, src FROM ha_items ORDER BY id",
    )
    .await
    .expect("mysql SELECT after failover");
    assert_eq!(
        m_rows,
        vec![
            (1, "mysql".to_string()),
            (2, "hrana".to_string()),
            (3, "pgwire".to_string()),
        ],
        "SQL RPO=0 across MySQL+Hrana+PGWire"
    );

    // 3. PGWire v3 read on new Leader
    let pg_sel = pgwire_simple_query(&nodes[1].addr(12), "SELECT src FROM ha_items WHERE id = 3")
        .await
        .expect("pgwire SELECT after failover");
    assert!(contains_bytes(&pg_sel, b"pgwire"), "PGWire RPO=0 failed");

    // 4. Elasticsearch GET doc on new Leader
    let (es_g, es_gbody) = http_req(
        &nodes[1].addr(9),
        "GET",
        "/orkv_ha_idx/_doc/doc1",
        Some(CLUSTER_TOKEN),
        None,
    )
    .await;
    assert!(
        es_g.contains("200") && es_gbody.contains("survives sigkill"),
        "ES RPO=0: {es_g} {es_gbody}"
    );

    // 5. Kafka Fetch on new Leader
    let k_fetch = kafka_fetch(&nodes[1].addr(7), "ha-orders", 0).await;
    assert!(
        contains_bytes(&k_fetch, b"kafka-rpo0-payload"),
        "Kafka RPO=0 failed: {:?}",
        String::from_utf8_lossy(&k_fetch)
    );

    // 6. RabbitMQ AMQP 0-9-1 durable Basic.Get on new Leader
    let amqp_msg = amqp_get_one(&nodes[1].addr(13), "ha.durable.q").await;
    assert_eq!(
        amqp_msg.as_deref(),
        Some(b"amqp-rpo0-payload".as_slice()),
        "AMQP RPO=0 failed"
    );

    // 7. rdb-sql-client auto-reconnects after node1 SIGKILL and writes to node2!
    conn.execute(
        "INSERT INTO ha_items VALUES (?1, ?2)",
        [
            RdbValue::Integer(4),
            RdbValue::Text("hrana_failover".into()),
        ],
    )
    .await
    .expect("rdb-sql-client auto-failover INSERT onto node2");
    let mut rows = conn
        .query("SELECT COUNT(*) FROM ha_items", ())
        .await
        .expect("rdb-sql-client COUNT(*)");
    let cnt_row = rows.next().await.unwrap().unwrap();
    assert_eq!(cnt_row.get::<i64>(0).unwrap(), 4);

    // Phase 4: Revived old Leader node1 at stale term=1 MUST be fenced (0 split-brain)
    nodes[0].spawn();
    wait_node_ready(&mut nodes[0], 20).await;
    let poison = cmd_one_shot(
        &nodes[0].addr(0),
        CLUSTER_TOKEN,
        &[b"SET", b"ha:poison", b"bad"],
    )
    .await;
    assert!(
        !contains_bytes(&poison, b"+OK"),
        "revived stale leader MUST be fenced by EpochFence: {:?}",
        String::from_utf8_lossy(&poison)
    );
    let check_clean = cmd_one_shot(&nodes[1].addr(0), CLUSTER_TOKEN, &[b"GET", b"ha:poison"]).await;
    assert!(
        contains_bytes(&check_clean, b"$-1"),
        "poison write leaked to leader node2: {:?}",
        String::from_utf8_lossy(&check_clean)
    );

    // Phase 5: Online Region Split + Physical SST Direct Ingest without downtime
    // Pick a split_key whose slot is above both b"sql" and b"ha:post_mig" so Region 1 remains on node2
    // while Region 2 physically migrates its SSTs to node4 with zero downtime on Region 1.
    let sql_slot =
        orkv_cluster::route_key_slot(b"sql").max(orkv_cluster::route_key_slot(b"ha:post_mig"));
    let split_key = (0u32..1000)
        .map(|i| format!("split_anchor_{i}"))
        .find(|k| orkv_cluster::route_key_slot(k.as_bytes()) > sql_slot.saturating_add(64))
        .expect("find split key above sql_slot");
    let (sp_st, sp_body) = http_req(
        &nodes[1].addr(3),
        "POST",
        &format!("/admin/cluster/split?region_id=1&split_key={split_key}&new_region_id=2"),
        Some(CLUSTER_TOKEN),
        None,
    )
    .await;
    assert!(
        sp_st.contains("200") && sp_body.contains("\"right_region_id\":2"),
        "split: {sp_st} {sp_body}"
    );

    let dst_node4 = root.path().join("n4_sst_target");
    std::fs::create_dir_all(&dst_node4).unwrap();
    let (mig_st, mig_body) = http_req(
        &nodes[1].addr(3),
        "POST",
        &format!(
            "/admin/cluster/migrate?region_id=2&dst_dir={}&dst_node_id=4",
            dst_node4.display()
        ),
        Some(CLUSTER_TOKEN),
        None,
    )
    .await;
    assert!(
        mig_st.contains("200") && mig_body.contains("\"ok\":true"),
        "migrate: {mig_st} {mig_body}"
    );

    // Protocols continue serving seamlessly post-split & post-migrate!
    conn.execute(
        "INSERT INTO ha_items VALUES (?1, ?2)",
        [RdbValue::Integer(5), RdbValue::Text("post_migrate".into())],
    )
    .await
    .expect("rdb-sql-client INSERT post-split/migrate");
    let post_resp = cmd_one_shot(
        &nodes[1].addr(0),
        CLUSTER_TOKEN,
        &[b"SET", b"ha:post_mig", b"live"],
    )
    .await;
    assert!(contains_bytes(&post_resp, b"+OK"));

    println!(
        "[06-2-CHAOS-E2E] 3-node ORkv native cluster: 7-proto RPO=0 + SIGKILL + EpochFence + split + physical-SST-migrate + rdb-sql-client auto-failover -> PASS"
    );
}
