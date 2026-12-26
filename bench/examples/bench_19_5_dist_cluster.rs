//! `19-5` distributed SQL pushdown & concurrent 2PC real TCP loopback verification benchmark.
//!
//! Measures:
//! 1. Multi-node `ScanRegion` / `ScanBand` projection+filter pushdown wire-byte savings
//!    (baseline full-row vs projected-only vs projected+filtered) + 4-node bounded
//!    `FuturesUnordered` concurrent fan-out latency.
//! 2. Concurrent 3-participant 2PC (`twopc::run`) commit throughput & latency over real TCP
//!    `sql_rpc` listeners.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rdb::sql::dist::plan::{CommitPlan, ParticipantPlan};
use rdb::sql::dist::proto::{Entry, EntryKind, Req};
use rdb::sql::dist::pushdown::PushFilter;
use rdb::sql::dist::{client, gather, server, twopc};
use rdb::sql::exec::relation::CteScope;
use rdb::sql::parse;
use rdb::sql::storage::catalog::catalog_key;
use rdb::sql::storage::row;
use rdb::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType, TableSchema, Value};
use rdb::state::{stub_raft, Mode, Shared};
use tokio::net::TcpListener;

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

fn shared_at(root: &std::path::Path, tag: &str, bind: &str) -> Arc<Shared> {
    let dir = root.join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let conf = rdb::conf::Config {
        bind: bind.to_string(),
        store_path: dir.to_str().unwrap().to_string(),
        raft_tcp_address: format!("{bind}-raft"),
        raft_token: "bench-19-5-token".to_string(),
        ..Default::default()
    };
    let path = rdb::store::data_path(&conf.store_path, &conf.bind);
    let st = rdb::store::open(path.to_str().unwrap()).unwrap();
    Arc::new(Shared {
        mode: Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(stub_raft(&conf))),
        monitor: Arc::new(rdb::monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
        conf,
    })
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
    *shared.topology.write().unwrap() = rdb::topology::refresh(&joined);
}

fn register_nodes(shared: &Shared, entries: &[(&str, String)]) {
    let mut map = BTreeMap::new();
    for (resp, sql_rpc) in entries {
        let raft_addr = format!("{resp}-raft");
        map.insert(
            raft_addr.clone(),
            rdb::sql::tx::nodes::NodeBinds {
                resp: (*resp).to_string(),
                raft: raft_addr,
                http: format!("{resp}-http"),
                mysql: String::new(),
                sql_rpc: sql_rpc.clone(),
            },
        );
    }
    shared.raft.write().unwrap().kv.insert(
        rdb::sql::tx::nodes::SQL_NODES_KEY.to_string(),
        serde_json::to_string(&map).unwrap(),
    );
}

fn put_wide_row(shared: &Shared, s: &TableSchema, id: i64, cat: &str, score: i64, ts: u64) {
    let pk = row::pk_encode(&Value::Int(id)).unwrap();
    let k = row::version_key(s, row::row_slot(s, &pk), &pk, ts);
    let big_a = format!("A{id:05}_") + &"x".repeat(512);
    let big_b = format!("B{id:05}_") + &"y".repeat(512);
    let vals = vec![
        Value::Int(id),
        Value::Str(cat.to_string()),
        Value::Int(score),
        Value::Str(big_a),
        Value::Str(big_b),
    ];
    let v = row::encode_row(s, &vals).unwrap();
    let mut batch = rdb::store::WriteBatch::default();
    batch.put(k, v);
    rdb::store::ops::batch_write(&shared.store, batch).unwrap();
}

async fn spawn_rpc(shared: Arc<Shared>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _ = server::serve_on(listener, shared).await;
    });
    addr
}

fn percentile_ms(samples: &mut [f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let idx = (((samples.len() - 1) as f64) * pct).round() as usize;
    samples[idx.min(samples.len() - 1)]
}

#[tokio::main]
async fn main() {
    let root: PathBuf = std::env::temp_dir().join(format!("bench-19-5-dist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let s = wide_schema(77, "wide_t");
    let coord = shared_at(&root, "n1", "127.0.0.1:36201");
    let p2 = shared_at(&root, "n2", "127.0.0.1:36202");
    let p3 = shared_at(&root, "n3", "127.0.0.1:36203");
    let p4 = shared_at(&root, "n4", "127.0.0.1:36204");
    for n in [&coord, &p2, &p3, &p4] {
        seed_catalog(n, &s);
    }
    let addrs = [
        "127.0.0.1:36201",
        "127.0.0.1:36202",
        "127.0.0.1:36203",
        "127.0.0.1:36204",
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
            ("127.0.0.1:36202", r2.clone()),
            ("127.0.0.1:36203", r3.clone()),
            ("127.0.0.1:36204", r4.clone()),
        ],
    );
    let tref = parse::ast::TableRef::Table {
        name: "wide_t".into(),
        alias: None,
        index_hint: parse::ast::IndexHint::Auto,
    };
    let bands = gather::gatherable(&coord, &tref).unwrap();
    let total_rows = 400i64;
    for id in 1..=total_rows {
        let pk = row::pk_encode(&Value::Int(id)).unwrap();
        let slot = row::row_slot(&s, &pk);
        let owner = bands
            .iter()
            .find(|b| slot >= b.lo && slot <= b.hi)
            .unwrap()
            .owner
            .as_str();
        let target = match owner {
            "127.0.0.1:36201" => &coord,
            "127.0.0.1:36202" => &p2,
            "127.0.0.1:36203" => &p3,
            _ => &p4,
        };
        let cat = if id % 4 == 0 { "hot" } else { "cold" };
        put_wide_row(target, &s, id, cat, id * 2, 10);
    }

    // 1. Measure cross-node wire bytes: Full vs Projection-only vs Projection+Filter.
    let mut full_wire_bytes = 0usize;
    let mut proj_wire_bytes = 0usize;
    let mut pushed_wire_bytes = 0usize;
    let filter = PushFilter::And(vec![
        PushFilter::Eq { col: 1, val: Value::Str("hot".into()) },
        PushFilter::Ge { col: 2, val: Value::Int(400) },
    ]);
    for (addr, b) in [(&r2, &bands[1]), (&r3, &bands[2]), (&r4, &bands[3])] {
        let full_req = Req::ScanBand {
            table_id: s.id,
            slot_lo: b.lo,
            slot_hi: b.hi,
            read_ts: 10,
            projected_cols: None,
            push_filter: None,
        };
        let proj_req = Req::ScanBand {
            table_id: s.id,
            slot_lo: b.lo,
            slot_hi: b.hi,
            read_ts: 10,
            projected_cols: Some(vec![0, 2]),
            push_filter: None,
        };
        let pushed_req = Req::ScanBand {
            table_id: s.id,
            slot_lo: b.lo,
            slot_hi: b.hi,
            read_ts: 10,
            projected_cols: Some(vec![0, 2]),
            push_filter: Some(filter.clone()),
        };
        let resp_f = client::request_authed(addr, &coord.conf.raft_token, &full_req).await.unwrap();
        let resp_p = client::request_authed(addr, &coord.conf.raft_token, &proj_req).await.unwrap();
        let resp_pf = client::request_authed(addr, &coord.conf.raft_token, &pushed_req).await.unwrap();
        full_wire_bytes += serde_json::to_vec(&resp_f).unwrap().len();
        proj_wire_bytes += serde_json::to_vec(&resp_p).unwrap().len();
        pushed_wire_bytes += serde_json::to_vec(&resp_pf).unwrap().len();
    }
    let proj_reduction_pct = (1.0 - (proj_wire_bytes as f64 / full_wire_bytes as f64)) * 100.0;
    let pushed_reduction_pct = (1.0 - (pushed_wire_bytes as f64 / full_wire_bytes as f64)) * 100.0;

    // 2. Measure 4-node full gather vs projected+filtered bounded FuturesUnordered gather latency.
    let q_full = match parse::parse_statement("SELECT * FROM wide_t").unwrap() {
        parse::ast::Statement::Select(cq) => cq,
        _ => unreachable!(),
    };
    let q_push = match parse::parse_statement(
        "SELECT id, score FROM wide_t WHERE cat = 'hot' AND score >= 400",
    )
    .unwrap()
    {
        parse::ast::Statement::Select(cq) => cq,
        _ => unreachable!(),
    };
    let mut full_lat = Vec::with_capacity(40);
    let mut push_lat = Vec::with_capacity(40);
    let mut matched_rows = 0usize;
    for _ in 0..40 {
        let t0 = Instant::now();
        let s0 = gather::materialize_query(&coord, &q_full, 10, None, &CteScope::default())
            .await
            .unwrap();
        assert_eq!(s0.rows.len(), total_rows as usize);
        full_lat.push(t0.elapsed().as_secs_f64() * 1000.0);

        let t1 = Instant::now();
        let s1 = gather::materialize_query(&coord, &q_push, 10, None, &CteScope::default())
            .await
            .unwrap();
        matched_rows = s1.rows.len();
        push_lat.push(t1.elapsed().as_secs_f64() * 1000.0);
    }
    let full_p50 = percentile_ms(&mut full_lat, 0.50);
    let push_p50 = percentile_ms(&mut push_lat, 0.50);
    let gather_speedup_x = if push_p50 > 0.0 { full_p50 / push_p50 } else { 0.0 };

    // 3. Measure concurrent 3-participant 2PC commit throughput & p50 latency.
    let mut twopc_lat = Vec::with_capacity(50);
    let t2_start = Instant::now();
    for i in 0..50u64 {
        let base_ts = 100 + i * 10;
        let mut participants = BTreeMap::new();
        for (idx, bind) in ["127.0.0.1:36201", "127.0.0.1:36202", "127.0.0.1:36203"]
            .into_iter()
            .enumerate()
        {
            let id = 10_000 + (i as i64) * 10 + idx as i64;
            let pk = row::pk_encode(&Value::Int(id)).unwrap();
            let k = row::version_key(&s, row::row_slot(&s, &pk), &pk, base_ts + idx as u64);
            let mut v = row::encode_row(
                &s,
                &[
                    Value::Int(id),
                    Value::Str("tx".into()),
                    Value::Int(id),
                    Value::Null,
                    Value::Null,
                ],
            )
            .unwrap();
            v[0] = row::HEADER_PREPARED;
            participants.insert(
                bind.to_string(),
                ParticipantPlan {
                    entries: vec![Entry { key: k, value: v, kind: EntryKind::RowPrepared }],
                    index_ops: vec![],
                    segments: vec![],
                },
            );
        }
        let plan = CommitPlan {
            txn_id: format!("bench-2pc-{i}"),
            coordinator_http: String::new(),
            commit_ts: base_ts,
            read_ts: base_ts - 1,
            watermark: base_ts + 2,
            participants,
        };
        let t0 = Instant::now();
        twopc::run(&coord, &plan).await.expect("concurrent 2pc");
        twopc_lat.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let twopc_wall = t2_start.elapsed().as_secs_f64();
    let twopc_p50 = percentile_ms(&mut twopc_lat, 0.50);
    let twopc_tps = 50.0 / twopc_wall.max(1e-6);

    let out = serde_json::json!({
        "todo": "19-5",
        "dist_scan_pushdown": {
            "nodes": 4,
            "total_rows": total_rows,
            "matched_rows": matched_rows,
            "full_wire_bytes": full_wire_bytes,
            "proj_only_wire_bytes": proj_wire_bytes,
            "proj_and_filter_wire_bytes": pushed_wire_bytes,
            "proj_wire_reduction_pct": (proj_reduction_pct * 100.0).round() / 100.0,
            "proj_filter_wire_reduction_pct": (pushed_reduction_pct * 100.0).round() / 100.0,
            "full_gather_p50_ms": (full_p50 * 1000.0).round() / 1000.0,
            "pushed_gather_p50_ms": (push_p50 * 1000.0).round() / 1000.0,
            "gather_speedup_x": (gather_speedup_x * 100.0).round() / 100.0
        },
        "dist_2pc_concurrent_3node": {
            "txns": 50,
            "tps": (twopc_tps * 10.0).round() / 10.0,
            "p50_ms": (twopc_p50 * 1000.0).round() / 1000.0
        }
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    let _ = std::fs::remove_dir_all(&root);
}
