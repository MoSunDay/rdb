//! Real TCP loopback integration tests for `19-5` distributed SQL projection &
//! predicate pushdown, bounded `FuturesUnordered` fan-out, and concurrent 2PC.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::net::TcpListener;

use super::gather::{self, scan_local_regions};
use super::participant;
use super::plan::{CommitPlan, ParticipantPlan};
use super::proto::{self, Entry, EntryKind, Req, Resp};
use super::pushdown::{self, PushFilter};
use super::{client, server, twopc};
use crate::sql::exec::relation::CteScope;
use crate::sql::parse;
use crate::sql::storage::catalog::catalog_key;
use crate::sql::storage::row;
use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType, TableSchema, Value};
use crate::state::{testutil, Shared};

fn wide_schema(id: u32, name: &str) -> TableSchema {
    TableSchema {
        id,
        name: name.to_string(),
        columns: vec![
            ColumnDef { name: "id".into(), sql_type: SqlType::Int, nullable: false, default: None },
            ColumnDef { name: "cat".into(), sql_type: SqlType::VarChar, nullable: false, default: None },
            ColumnDef { name: "score".into(), sql_type: SqlType::Int, nullable: false, default: None },
            ColumnDef { name: "payload_a".into(), sql_type: SqlType::VarChar, nullable: true, default: None },
            ColumnDef { name: "payload_b".into(), sql_type: SqlType::VarChar, nullable: true, default: None },
        ],
        pk: vec!["id".to_string()],
        auto_increment: None,
        engine: Engine::Row,
        indexes: vec![],
        key_model: KeyModel::MySql,
        distribution: None,
        ordered_native: false,
        base_column_count: None,
        checks: Vec::new(),
        foreign_keys: Vec::new(),
        raw_sql: None,
    }
}

fn shared_at(bind: &str) -> Arc<Shared> {
    let conf = crate::conf::Config {
        bind: bind.to_string(),
        ..testutil::test_config()
    };
    Arc::new(testutil::shared_with(conf))
}

fn seed_catalog(shared: &Shared, s: &TableSchema) {
    shared
        .raft
        .write()
        .unwrap()
        .kv
        .insert(catalog_key(&s.name), serde_json::to_string(s).unwrap());
}

fn set_topology(shared: &Shared, addrs: &[&str]) {
    let joined = addrs.join(",");
    *shared.topology.write().unwrap() = crate::topology::refresh(&joined);
}

fn register_nodes(shared: &Shared, entries: &[(&str, String)]) {
    let mut map = BTreeMap::new();
    for (resp, sql_rpc) in entries {
        let raft_addr = format!("{resp}-raft");
        map.insert(
            raft_addr.clone(),
            crate::sql::tx::nodes::NodeBinds {
                resp: (*resp).to_string(),
                raft: raft_addr,
                http: format!("{resp}-http"),
                mysql: String::new(),
                sql_rpc: sql_rpc.clone(),
            },
        );
    }
    shared.raft.write().unwrap().kv.insert(
        crate::sql::tx::nodes::SQL_NODES_KEY.to_string(),
        serde_json::to_string(&map).unwrap(),
    );
}

fn put_wide_row(shared: &Shared, s: &TableSchema, id: i64, cat: &str, score: i64, ts: u64) {
    let pk = row::pk_encode(&Value::Int(id)).unwrap();
    let k = row::version_key(s, row::row_slot(s, &pk), &pk, ts);
    let big_a = format!("A{id:04}_") + &"x".repeat(512);
    let big_b = format!("B{id:04}_") + &"y".repeat(512);
    let vals = vec![
        Value::Int(id),
        Value::Str(cat.to_string()),
        Value::Int(score),
        Value::Str(big_a),
        Value::Str(big_b),
    ];
    let v = row::encode_row(s, &vals).unwrap();
    let mut batch = crate::store::WriteBatch::default();
    batch.put(k, v);
    crate::store::ops::batch_write(&shared.store, batch).unwrap();
}

async fn spawn_rpc(shared: Arc<Shared>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _ = server::serve_on(listener, shared).await;
    });
    addr
}

#[tokio::test]
async fn scan_pushdown_cuts_wire_bytes_over_60_pct_and_matches_exact_rows() {
    let s = wide_schema(77, "wide_t");
    let peer = shared_at("127.0.0.1:35202");
    seed_catalog(&peer, &s);
    for id in 1..=80i64 {
        let cat = if id % 4 == 0 { "hot" } else { "cold" };
        put_wide_row(&peer, &s, id, cat, id * 2, 10);
    }
    let rpc_addr = spawn_rpc(Arc::clone(&peer)).await;

    let full_req = Req::ScanBand {
        table_id: s.id,
        slot_lo: 0,
        slot_hi: 16383,
        read_ts: 10,
        projected_cols: None,
        push_filter: None,
    };
    let full_resp = client::request_authed(&rpc_addr, &peer.conf.raft_token, &full_req)
        .await
        .unwrap();
    let full_wire_bytes = serde_json::to_vec(&full_resp).unwrap().len();

    // Projection-only pushdown: only (id, score) needed out of 5 wide columns.
    let proj_req = Req::ScanBand {
        table_id: s.id,
        slot_lo: 0,
        slot_hi: 16383,
        read_ts: 10,
        projected_cols: Some(vec![0, 2]),
        push_filter: None,
    };
    let proj_resp = client::request_authed(&rpc_addr, &peer.conf.raft_token, &proj_req)
        .await
        .unwrap();
    let proj_wire_bytes = serde_json::to_vec(&proj_resp).unwrap().len();
    let proj_reduction = (1.0 - (proj_wire_bytes as f64 / full_wire_bytes as f64)) * 100.0;
    assert!(
        proj_reduction >= 85.0,
        "expected >= 85% projection wire reduction, got {proj_reduction:.1}% ({proj_wire_bytes} vs {full_wire_bytes})"
    );

    // Projection + predicate pushdown via ScanRegion as well.
    let filter = PushFilter::And(vec![
        PushFilter::Eq { col: 1, val: Value::Str("hot".into()) },
        PushFilter::Ge { col: 2, val: Value::Int(80) },
    ]);
    let pushed_req = Req::ScanRegion {
        table_id: s.id,
        region_ids: vec![1],
        read_ts: 10,
        projected_cols: Some(vec![0, 2]),
        push_filter: Some(filter),
    };
    let pushed_resp = client::request_authed(&rpc_addr, &peer.conf.raft_token, &pushed_req)
        .await
        .unwrap();
    let pushed_wire_bytes = serde_json::to_vec(&pushed_resp).unwrap().len();
    let pushed_reduction = (1.0 - (pushed_wire_bytes as f64 / full_wire_bytes as f64)) * 100.0;
    assert!(
        pushed_reduction >= 95.0,
        "expected >= 95% proj+filter wire reduction, got {pushed_reduction:.1}%"
    );
    let Resp::BandRows { rows, error } = pushed_resp else {
        panic!("expected BandRows");
    };
    assert!(error.is_empty());
    // id in 1..=80 where id % 4 == 0 and id*2 >= 80 -> id in {40,44,...,80} = 11 rows.
    assert_eq!(rows.len(), 11);
    for (_pk, raw) in &rows {
        let (_hdr, vals) = row::decode_version(&s, raw).unwrap();
        assert_eq!(vals.len(), 5);
        assert!(matches!(vals[0], Value::Int(id) if id >= 40 && id % 4 == 0));
        assert_eq!(vals[1], Value::Null);
        assert!(matches!(vals[2], Value::Int(sc) if sc >= 80));
        assert_eq!(vals[3], Value::Null);
        assert_eq!(vals[4], Value::Null);
    }

    // End-to-end gather::materialize_query across 4 nodes (1 local + 3 remote TCP).
    let coord = shared_at("127.0.0.1:35201");
    let p2 = shared_at("127.0.0.1:35202");
    let p3 = shared_at("127.0.0.1:35203");
    let p4 = shared_at("127.0.0.1:35204");
    for node in [&coord, &p2, &p3, &p4] {
        seed_catalog(node, &s);
    }
    let addrs = [
        "127.0.0.1:35201",
        "127.0.0.1:35202",
        "127.0.0.1:35203",
        "127.0.0.1:35204",
    ];
    set_topology(&coord, &addrs);
    let (r2, r3, r4) = (
        spawn_rpc(Arc::clone(&p2)).await,
        spawn_rpc(Arc::clone(&p3)).await,
        spawn_rpc(Arc::clone(&p4)).await,
    );
    register_nodes(
        &coord,
        &[
            ("127.0.0.1:35202", r2),
            ("127.0.0.1:35203", r3),
            ("127.0.0.1:35204", r4),
        ],
    );
    let bands = gather::gatherable(&coord, &crate::sql::parse::ast::TableRef::Table {
        name: "wide_t".into(),
        alias: None,
        index_hint: crate::sql::parse::ast::IndexHint::Auto,
    })
    .unwrap();
    for id in 1..=60i64 {
        let pk = row::pk_encode(&Value::Int(id)).unwrap();
        let slot = row::row_slot(&s, &pk);
        let owner = bands
            .iter()
            .find(|b| slot >= b.lo && slot <= b.hi)
            .unwrap()
            .owner
            .as_str();
        let target = match owner {
            "127.0.0.1:35201" => &coord,
            "127.0.0.1:35202" => &p2,
            "127.0.0.1:35203" => &p3,
            _ => &p4,
        };
        let cat = if id % 3 == 0 { "hot" } else { "cold" };
        put_wide_row(target, &s, id, cat, id * 10, 20);
    }
    let stmt = parse::parse_statement(
        "SELECT id, score FROM wide_t WHERE cat = 'hot' AND score >= 300",
    )
    .unwrap();
    let parse::ast::Statement::Select(cq) = stmt else {
        panic!("expected select");
    };
    let src = gather::materialize_query(&coord, &cq, 20, None, &CteScope::default())
        .await
        .unwrap();
    // id in {30, 33, 36, ..., 60} = 11 rows.
    assert_eq!(src.rows.len(), 11);
    for r in &src.rows {
        assert_eq!(r[3], Value::Null);
        assert_eq!(r[4], Value::Null);
    }
    let _ = scan_local_regions(&peer, s.id, 10, &[1]).unwrap();
}

#[tokio::test]
async fn concurrent_twopc_commits_and_folds_max_conflict_ts() {
    let s = wide_schema(88, "t2pc");
    let coord = shared_at("127.0.0.1:35301");
    let p2 = shared_at("127.0.0.1:35302");
    let p3 = shared_at("127.0.0.1:35303");
    for n in [&coord, &p2, &p3] {
        seed_catalog(n, &s);
    }
    let r2 = spawn_rpc(Arc::clone(&p2)).await;
    let r3 = spawn_rpc(Arc::clone(&p3)).await;
    register_nodes(&coord, &[("127.0.0.1:35302", r2), ("127.0.0.1:35303", r3)]);

    let make_entry = |id: i64, ts: u64| {
        let pk = row::pk_encode(&Value::Int(id)).unwrap();
        let k = row::version_key(&s, row::row_slot(&s, &pk), &pk, ts);
        let mut v = row::encode_row(
            &s,
            &[
                Value::Int(id),
                Value::Str("ok".into()),
                Value::Int(id),
                Value::Null,
                Value::Null,
            ],
        )
        .unwrap();
        v[0] = row::HEADER_PREPARED;
        Entry { key: k, value: v, kind: EntryKind::RowPrepared }
    };

    // 1) Happy-path concurrent 3-participant commit (self + 2 remote TCP peers).
    let mut participants = BTreeMap::new();
    participants.insert("127.0.0.1:35301".into(), ParticipantPlan {
        entries: vec![make_entry(1, 50)],
        index_ops: vec![],
        segments: vec![],
    });
    participants.insert("127.0.0.1:35302".into(), ParticipantPlan {
        entries: vec![make_entry(2, 51)],
        index_ops: vec![],
        segments: vec![],
    });
    participants.insert("127.0.0.1:35303".into(), ParticipantPlan {
        entries: vec![make_entry(3, 52)],
        index_ops: vec![],
        segments: vec![],
    });
    let plan = CommitPlan {
        txn_id: "t-conc-ok".into(),
        coordinator_http: String::new(),
        commit_ts: 50,
        read_ts: 40,
        watermark: 52,
        participants,
    };
    twopc::run(&coord, &plan).await.expect("concurrent 2PC commit");
    assert_eq!(p2.sql_ts.now(), 52);
    assert_eq!(p3.sql_ts.now(), 52);

    // 2) Both remote peers conflict with different higher timestamps (120 vs 245):
    //    concurrent Prepare must NOT short-circuit and MUST fold max ts 245!
    put_wide_row(&p2, &s, 2, "c2", 2, 120);
    put_wide_row(&p3, &s, 3, "c3", 3, 245);
    let mut p_conf = BTreeMap::new();
    p_conf.insert("127.0.0.1:35302".into(), ParticipantPlan {
        entries: vec![make_entry(2, 60)],
        index_ops: vec![],
        segments: vec![],
    });
    p_conf.insert("127.0.0.1:35303".into(), ParticipantPlan {
        entries: vec![make_entry(3, 61)],
        index_ops: vec![],
        segments: vec![],
    });
    let conflict_plan = CommitPlan {
        txn_id: "t-conc-veto".into(),
        coordinator_http: String::new(),
        commit_ts: 60,
        read_ts: 55,
        watermark: 61,
        participants: p_conf,
    };
    let err = twopc::run(&coord, &conflict_plan).await.unwrap_err();
    assert!(err.msg.contains("conflict:"), "unexpected err: {}", err.msg);
    assert!(
        coord.sql_ts.now() >= 245,
        "expected coordinator sql_ts folded to >= 245, got {}",
        coord.sql_ts.now()
    );
    // Bounded fan-out helper sanity check.
    let futs: Vec<_> = (0..24usize).map(|i| async move { i * 2 }).collect();
    let mut vals = pushdown::run_bounded_fanout(futs, 4).await;
    vals.sort_unstable();
    assert_eq!(vals, (0..24).map(|i| i * 2).collect::<Vec<_>>());
    let _ = (participant::outcome_key("x"), proto::Req::Ping);
}

#[test]
fn pushdown_filter_handles_decimal_null_three_valued_logic_and_lookup_by_id() {
    let s = wide_schema(91, "edge_t");
    // 1. Cross-type numeric comparison: Decimal(1050, 2) == 10.50 > Int(10) and == Double(10.5).
    let row_dec = vec![
        Value::Int(1),
        Value::Str("a".into()),
        Value::Decimal(1050, 2),
        Value::Null,
        Value::Null,
    ];
    assert!(pushdown::eval_push_filter(&PushFilter::Gt { col: 2, val: Value::Int(10) }, &row_dec));
    assert!(pushdown::eval_push_filter(&PushFilter::Eq { col: 2, val: Value::Double(10.5) }, &row_dec));
    assert!(pushdown::eval_push_filter(
        &PushFilter::Between { col: 2, lo: Value::Int(10), hi: Value::Int(11) },
        &row_dec,
    ));

    // 2. Three-valued NULL logic: NULL != 5, NULL = 5, NULL BETWEEN -> false; IS [NOT] NULL exact.
    let row_null = vec![Value::Int(2), Value::Str("b".into()), Value::Null, Value::Null, Value::Null];
    assert!(!pushdown::eval_push_filter(&PushFilter::Ne { col: 2, val: Value::Int(5) }, &row_null));
    assert!(!pushdown::eval_push_filter(&PushFilter::Eq { col: 2, val: Value::Int(5) }, &row_null));
    assert!(!pushdown::eval_push_filter(
        &PushFilter::Between { col: 2, lo: Value::Int(0), hi: Value::Int(10) },
        &row_null,
    ));
    assert!(pushdown::eval_push_filter(&PushFilter::IsNull { col: 2, negated: false }, &row_null));
    assert!(!pushdown::eval_push_filter(&PushFilter::IsNull { col: 2, negated: true }, &row_null));

    // 3. NOT BETWEEN must NOT be pushed down as Between (left to residual WHERE).
    let stmt = parse::parse_statement("SELECT id FROM edge_t WHERE score NOT BETWEEN 10 AND 20").unwrap();
    let parse::ast::Statement::Select(q) = stmt else { panic!("expected select"); };
    assert!(pushdown::extract_push_filter(&s, None, q.filter.as_ref().unwrap()).is_none());

    // 4. O(1) lookup_by_id_arc tracks drop/invalidate accurately.
    let sh = shared_at("127.0.0.1:35401");
    seed_catalog(&sh, &s);
    let hit1 = crate::sql::storage::catalog::lookup_by_id_arc(&sh, 91).expect("id 91 hit");
    assert_eq!(hit1.name, "edge_t");
    let hit2 = crate::sql::storage::catalog::lookup_by_id_arc(&sh, 91).expect("cached hit");
    assert!(Arc::ptr_eq(&hit1, &hit2));
    sh.raft.write().unwrap().kv.insert(catalog_key("edge_t"), String::new());
    assert!(crate::sql::storage::catalog::lookup_by_id_arc(&sh, 91).is_none());
}
