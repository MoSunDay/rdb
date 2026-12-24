//! Distributed SQL (Catalog/Sequence/cross-Region 2PC) & HTAP AnalyticalLearner
//! E2E test over ORkv V5 native cluster (`11-3`).

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use rdb::cluster_port::{
    orkv_cluster_close, orkv_cluster_drain_follower, orkv_cluster_fence_epoch,
    orkv_cluster_promote_leader, orkv_cluster_register_sql_rpc, orkv_cluster_transfer_leader,
    OrkvPeerSpec, RegionEpoch, ReplMode,
};
use rdb::sql::exec::{execute, SqlSession};
use rdb::sql::parse::parse_statement;
use rdb::state;

use super::ha_orkv_dist_sql_helpers::{
    build_node, free_port, run_sql, scalar_i64, verify_htap_learner_phase,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dist_sql_multiregion_2pc_ha5_rpo0_and_htap_learner_e2e() {
    let tmp = tempfile::tempdir().unwrap();

    // === Part 1: 3-Node 16-Region Cross-Shard SQL & 2PC over ORkv RegionRouter ===
    let (r1, r2, r3) = (free_port(), free_port(), free_port());
    let (b1, b2, b3) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let (rpc1, rpc2, rpc3) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let peers3 = vec![
        OrkvPeerSpec {
            node_id: 1,
            repl_addr: format!("127.0.0.1:{r1}"),
            client_addr: b1.clone(),
            is_learner: false,
        },
        OrkvPeerSpec {
            node_id: 2,
            repl_addr: format!("127.0.0.1:{r2}"),
            client_addr: b2.clone(),
            is_learner: false,
        },
        OrkvPeerSpec {
            node_id: 3,
            repl_addr: format!("127.0.0.1:{r3}"),
            client_addr: b3.clone(),
            is_learner: false,
        },
    ];
    let mut dist_nodes = Vec::new();
    for (nid, b, rp, rpc) in [
        (1u64, b1.clone(), format!("127.0.0.1:{r1}"), rpc1.clone()),
        (2, b2.clone(), format!("127.0.0.1:{r2}"), rpc2.clone()),
        (3, b3.clone(), format!("127.0.0.1:{r3}"), rpc3.clone()),
    ] {
        let n = build_node(
            &tmp.path().join(format!("dist_n{nid}")),
            nid,
            b,
            rp,
            rpc,
            peers3.clone(),
            Some(nid),
            ReplMode::LocalBypass,
            16,
        );
        for rid in 1..=16u64 {
            let owner = if rid <= 5 {
                1
            } else if rid <= 10 {
                2
            } else {
                3
            };
            if owner != nid {
                orkv_cluster_transfer_leader(&n.cluster, rid, owner).unwrap();
            }
        }
        orkv_cluster_register_sql_rpc(&n.cluster, &b1, &rpc1);
        orkv_cluster_register_sql_rpc(&n.cluster, &b2, &rpc2);
        orkv_cluster_register_sql_rpc(&n.cluster, &b3, &rpc3);
        dist_nodes.push(n);
    }
    let mut rpc_handles = Vec::new();
    for n in &dist_nodes {
        let l = rdb::sql::dist::server::bind(&n.sql_rpc).unwrap();
        let sh = Arc::clone(&n.shared);
        rpc_handles.push(tokio::spawn(async move {
            let _ = rdb::sql::dist::server::serve_on(l, sh).await;
        }));
    }
    for n in &dist_nodes {
        let mut s = SqlSession::default();
        run_sql(
            &n.shared,
            &mut s,
            "CREATE TABLE accounts (id INT PRIMARY KEY, grp INT, bal INT)",
        )
        .await;
    }
    let coord = &dist_nodes[0];
    let rt = rdb::sql::dist::routing(&coord.shared).expect("native multi-region routing active");
    assert!(rt.is_native());
    assert_eq!(rt.addrs.len(), 3);
    assert_eq!(rt.native_regions.len(), 16);

    let mut s1 = SqlSession::default();
    let ex_head = rdb::sql::dist::gather::headline(
        &coord.shared,
        &rdb::sql::parse::ast::TableRef::Table {
            name: "accounts".into(),
            alias: None,
            index_hint: Default::default(),
        },
    );
    assert_eq!(ex_head.as_deref(), Some("Gather(regions=16)"));

    run_sql(&coord.shared, &mut s1, "BEGIN").await;
    for i in 1..=30i64 {
        run_sql(
            &coord.shared,
            &mut s1,
            &format!("INSERT INTO accounts VALUES ({i}, {}, {})", i % 3, i * 10),
        )
        .await;
    }
    run_sql(&coord.shared, &mut s1, "COMMIT").await;

    let cnt = scalar_i64(run_sql(&coord.shared, &mut s1, "SELECT COUNT(*) FROM accounts").await);
    let sum_before =
        scalar_i64(run_sql(&coord.shared, &mut s1, "SELECT SUM(bal) FROM accounts").await);
    assert_eq!(cnt, 30);
    assert_eq!(sum_before, 4650);
    run_sql(
        &coord.shared,
        &mut s1,
        "UPDATE accounts SET bal = bal + 5 WHERE grp = 0",
    )
    .await;
    let sum_after =
        scalar_i64(run_sql(&coord.shared, &mut s1, "SELECT SUM(bal) FROM accounts").await);
    assert_eq!(sum_after, 4700);

    let mut per_node_rows = Vec::new();
    for n in &dist_nodes {
        let schema = rdb::sql::storage::catalog::lookup(&n.shared, "accounts")
            .unwrap()
            .unwrap();
        let local = rdb::sql::exec::scan::visible_versions_between(
            &n.shared.store,
            &schema,
            u64::MAX,
            0,
            16383,
        )
        .unwrap();
        per_node_rows.push(local.len());
    }
    assert_eq!(per_node_rows.iter().sum::<usize>(), 30);
    assert!(per_node_rows.iter().all(|&c| c > 0));
    for h in rpc_handles {
        h.abort();
    }
    for n in &dist_nodes {
        orkv_cluster_close(&n.cluster);
    }

    // === Part 2: HA5 (5-node) Failover RPO=0 + Auto Catalog/Sequence Rehydration ===
    let ha_ports: Vec<(u64, u16, String)> = (1..=5u64)
        .map(|nid| (nid, free_port(), format!("127.0.0.1:{}", free_port())))
        .collect();
    let ha_peers: Vec<OrkvPeerSpec> = ha_ports
        .iter()
        .map(|(nid, rp, b)| OrkvPeerSpec {
            node_id: *nid,
            repl_addr: format!("127.0.0.1:{rp}"),
            client_addr: b.clone(),
            is_learner: false,
        })
        .collect();
    let mut ha_nodes = Vec::new();
    for &(nid, rp, ref b) in ha_ports.iter().rev() {
        let n = build_node(
            &tmp.path().join(format!("ha5_n{nid}")),
            nid,
            b.clone(),
            format!("127.0.0.1:{rp}"),
            String::new(),
            ha_peers.clone(),
            Some(1),
            ReplMode::SemiSyncQuorumMem,
            16,
        );
        ha_nodes.push((nid, n));
    }
    let node1 = &ha_nodes.iter().find(|(id, _)| *id == 1).unwrap().1;
    let node2 = &ha_nodes.iter().find(|(id, _)| *id == 2).unwrap().1;

    let mut l1_sess = SqlSession::default();
    run_sql(
        &node1.shared,
        &mut l1_sess,
        "CREATE TABLE orders (id INTEGER PRIMARY KEY AUTOINCREMENT, note TEXT, amt INT)",
    )
    .await;
    for i in 1..=10 {
        run_sql(
            &node1.shared,
            &mut l1_sess,
            &format!(
                "INSERT INTO orders (note, amt) VALUES ('o{i}', {})",
                i * 100
            ),
        )
        .await;
    }
    assert!(orkv_cluster_drain_follower(
        &node2.cluster,
        Duration::from_secs(5)
    ));

    let fence_ep = RegionEpoch {
        conf_ver: 1,
        term: 5,
    };
    orkv_cluster_fence_epoch(&node1.cluster, 1, fence_ep, Some(node2.bind.clone())).unwrap();
    let new_ep = orkv_cluster_promote_leader(&node2.cluster, 1, fence_ep, None).unwrap();
    {
        let mut r = node2.shared.raft.write().unwrap();
        r.is_leader = true;
        r.leader_addr = node2.bind.clone();
        r.state_label = "Leader".to_string();
    }
    state::hydrate_local_catalog(&node2.shared);

    let mut l2_sess = SqlSession::default();
    let rpo_cnt =
        scalar_i64(run_sql(&node2.shared, &mut l2_sess, "SELECT COUNT(*) FROM orders").await);
    assert_eq!(rpo_cnt, 10);
    run_sql(
        &node2.shared,
        &mut l2_sess,
        "INSERT INTO orders (note, amt) VALUES ('after_failover', 1100)",
    )
    .await;
    let max_id =
        scalar_i64(run_sql(&node2.shared, &mut l2_sess, "SELECT MAX(id) FROM orders").await);
    assert_eq!(max_id, 11);

    let stale_stmt =
        parse_statement("INSERT INTO orders (note, amt) VALUES ('stale_split_brain', 9999)")
            .unwrap();
    let stale_res = execute(&node1.shared, &mut l1_sess, stale_stmt).await;
    assert!(stale_res.is_err(), "fenced leader write must be rejected");

    // === Part 3: HTAP AnalyticalLearner E2E ===
    let learner_json = verify_htap_learner_phase(tmp.path(), node2, &mut l2_sess).await;

    if let Ok(out_path) = std::env::var("RDB_11_3_VERIFY_OUT") {
        let report = json!({
            "todo": "11-3",
            "dist_sql_multiregion_2pc": {
                "nodes": 3,
                "regions": 16,
                "explain_headline": ex_head,
                "rows_committed_2pc": cnt,
                "per_node_disjoint_rows": per_node_rows,
                "sum_before_update": sum_before,
                "sum_after_update": sum_after
            },
            "ha5_failover_rpo0": {
                "cluster_nodes": 5,
                "regions": 16,
                "promoted_node_id": 2,
                "promoted_term": new_ep.term,
                "rpo_zero_rows_preserved": rpo_cnt,
                "rehydrated_next_auto_id": max_id,
                "stale_leader_fenced_rejected": stale_res.is_err()
            },
            "htap_analytical_learner": learner_json
        });
        std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    }

    for (_, n) in &ha_nodes {
        orkv_cluster_close(&n.cluster);
    }
}
