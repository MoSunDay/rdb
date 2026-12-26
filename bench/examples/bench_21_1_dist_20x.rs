//! `21-1` Distributed SQL 20x Verification Benchmark (`RPO=0`, `SyncMode::Full`):
//! 1. 4-node `ScanBand`/`ScanRegion` projection+filter pushdown with `RDB2PC1` binary +
//!    persistent pre-authed connection pool (wire-byte reduction vs JSON & p50 latency).
//! 2. 3-node 2PC (`c=1` single-stream, `c=16` and `c=32` concurrent) with striped `Decide`
//!    latches + Aether ELR group-commit (`fdatasync` before `Vote::Yes` / `Decide` / `Ack`).
//! 3. Simulated crash-recovery verification (`sql2pc_out` persisted before `Decide` ->
//!    participant store reopened -> `participant::decide` replay commits cleanly, RPO=0) +
//!    legacy JSON wire backward-compatibility check.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use futures::stream::{FuturesUnordered, StreamExt};
use rdb::sql::dist::bin_codec;
use rdb::sql::dist::conn_pool;
use rdb::sql::dist::plan::{CommitPlan, ParticipantPlan};
use rdb::sql::dist::proto::{Entry, EntryKind, Req, Resp};
use rdb::sql::dist::pushdown::PushFilter;
use rdb::sql::dist::{client, gather, participant, server, twopc};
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
        raft_token: "bench-21-1-token".to_string(),
        ..Default::default()
    };
    let path = rdb::store::data_path(&conf.store_path, &conf.bind);
    let st = rdb::store::open_with_sync(path.to_str().unwrap(), rdb::store::SyncMode::Full).unwrap();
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
    *shared.topology.write().unwrap() = rdb::topology::refresh(&addrs.join(","));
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
    let vals = vec![
        Value::Int(id),
        Value::Str(cat.to_string()),
        Value::Int(score),
        Value::Str(format!("A{id:05}_") + &"x".repeat(512)),
        Value::Str(format!("B{id:05}_") + &"y".repeat(512)),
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

fn make_plan(s: &TableSchema, tag: &str, i: u64, base_id: i64, base_ts: u64) -> CommitPlan {
    let mut participants = BTreeMap::new();
    for (idx, bind) in ["127.0.0.1:37201", "127.0.0.1:37202", "127.0.0.1:37203"]
        .into_iter()
        .enumerate()
    {
        let id = base_id + (i as i64) * 4 + idx as i64;
        let pk = row::pk_encode(&Value::Int(id)).unwrap();
        let k = row::version_key(s, row::row_slot(s, &pk), &pk, base_ts + idx as u64);
        let mut v = row::encode_row(
            s,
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
    CommitPlan {
        txn_id: format!("b211-{tag}-{i}"),
        coordinator_http: String::new(),
        commit_ts: base_ts,
        read_ts: base_ts - 1,
        watermark: base_ts + 2,
        participants,
    }
}

async fn bench_2pc_concurrency(
    coord: &Arc<Shared>,
    s: &TableSchema,
    tag: &str,
    concurrency: usize,
    total_txns: usize,
    base_id: i64,
    base_ts_start: u64,
) -> (f64, f64, f64) {
    let mut latencies = Vec::with_capacity(total_txns);
    let t_wall = Instant::now();
    let mut next_i = 0usize;
    let mut in_flight = FuturesUnordered::new();
    while next_i < total_txns || !in_flight.is_empty() {
        while in_flight.len() < concurrency && next_i < total_txns {
            let i = next_i as u64;
            next_i += 1;
            let plan = make_plan(s, tag, i, base_id, base_ts_start + i * 4);
            let c = Arc::clone(coord);
            in_flight.push(async move {
                let t0 = Instant::now();
                twopc::run(&c, &plan).await.expect("concurrent 2pc");
                t0.elapsed().as_secs_f64() * 1000.0
            });
        }
        if let Some(ms) = in_flight.next().await {
            latencies.push(ms);
        }
    }
    let wall = t_wall.elapsed().as_secs_f64().max(1e-6);
    let tps = (total_txns as f64) / wall;
    let p50 = percentile_ms(&mut latencies, 0.50);
    let p99 = percentile_ms(&mut latencies, 0.99);
    (tps, p50, p99)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    conn_pool::clear_pool();
    let root = PathBuf::from(format!("/tmp/rdb_bench_21_1_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let binds = ["127.0.0.1:37201", "127.0.0.1:37202", "127.0.0.1:37203", "127.0.0.1:37204"];
    let s = wide_schema(1, "wide_t");
    let mut nodes = Vec::new();
    let mut rpc_addrs = Vec::new();
    for (idx, bind) in binds.iter().enumerate() {
        let sh = shared_at(&root, &format!("n{idx}"), bind);
        seed_catalog(&sh, &s);
        set_topology(&sh, &binds);
        let rpc = spawn_rpc(Arc::clone(&sh)).await;
        nodes.push(sh);
        rpc_addrs.push((*bind, rpc));
    }
    for n in &nodes {
        register_nodes(n, &rpc_addrs);
    }

    let coord = Arc::clone(&nodes[0]);
    let bands = rdb::sql::dist::bands(&rdb::sql::dist::routing(&coord).unwrap());
    let total_rows = 800i64;
    for id in 0..total_rows {
        let pk = row::pk_encode(&Value::Int(id)).unwrap();
        let slot = row::row_slot(&s, &pk);
        let owner = bands.iter().find(|b| slot >= b.lo && slot <= b.hi).unwrap().owner.as_str();
        let idx = binds.iter().position(|b| *b == owner).unwrap();
        let cat = if id % 20 == 0 { "hot" } else { "cold" };
        put_wide_row(&nodes[idx], &s, id, cat, id, 1);
    }

    // Legacy JSON compatibility check against live server
    let legacy = client::request_authed_json(&rpc_addrs[1].1, &coord.conf.raft_token, &Req::Ping)
        .await
        .expect("legacy json ping");
    assert_eq!(legacy, Resp::Pong);

    // 1. Wire bytes: JSON full vs RDB2PC1 binary projected+filtered
    let mut full_json_bytes = 0usize;
    let mut pushed_bin_bytes = 0usize;
    let filter = PushFilter::And(vec![
        PushFilter::Eq { col: 1, val: Value::Str("hot".into()) },
        PushFilter::Ge { col: 2, val: Value::Int(400) },
    ]);
    for b in bands.iter().filter(|b| b.owner != coord.conf.bind) {
        let rpc = &rpc_addrs.iter().find(|(k, _)| *k == b.owner).unwrap().1;
        let full_req = Req::ScanBand {
            table_id: s.id, slot_lo: b.lo, slot_hi: b.hi, read_ts: 10,
            projected_cols: None, push_filter: None,
        };
        let pushed_req = Req::ScanBand {
            table_id: s.id, slot_lo: b.lo, slot_hi: b.hi, read_ts: 10,
            projected_cols: Some(vec![0, 2]), push_filter: Some(filter.clone()),
        };
        let rf = client::request_authed(rpc, &coord.conf.raft_token, &full_req).await.unwrap();
        let rp = client::request_authed(rpc, &coord.conf.raft_token, &pushed_req).await.unwrap();
        full_json_bytes += serde_json::to_vec(&rf).unwrap().len();
        pushed_bin_bytes += bin_codec::encode_resp(&rp).len();
    }

    // 2. 4-node pooled RDB2PC1 ScanBand pushdown gather latency
    let q_push = match parse::parse_statement(
        "SELECT id, score FROM wide_t WHERE cat = 'hot' AND score >= 400",
    ).unwrap() {
        parse::ast::Statement::Select(cq) => cq,
        _ => unreachable!(),
    };
    let mut push_lat = Vec::with_capacity(60);
    let mut matched_rows = 0usize;
    for _ in 0..5 {
        let _ = gather::materialize_query(&coord, &q_push, 10, None, &CteScope::default()).await.unwrap();
    }
    for _ in 0..60 {
        let t0 = Instant::now();
        let s1 = gather::materialize_query(&coord, &q_push, 10, None, &CteScope::default()).await.unwrap();
        matched_rows = s1.rows.len();
        push_lat.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let scan_p50 = percentile_ms(&mut push_lat, 0.50);

    // 3. 3-node 2PC (RPO=0, SyncMode::Full): c=1, c=16, c=32
    let (h_before, m_before) = conn_pool::pool_stats();
    let (tps_c1, p50_c1, p99_c1) = bench_2pc_concurrency(&coord, &s, "c1", 1, 60, 10_000, 100).await;
    let (tps_c16, p50_c16, p99_c16) = bench_2pc_concurrency(&coord, &s, "c16", 16, 640, 20_000, 10_000).await;
    let (tps_c32, p50_c32, p99_c32) = bench_2pc_concurrency(&coord, &s, "c32", 32, 1280, 40_000, 40_000).await;
    let (tps_c64, p50_c64, p99_c64) = bench_2pc_concurrency(&coord, &s, "c64", 64, 2560, 80_000, 80_000).await;
    let (h_after, m_after) = conn_pool::pool_stats();

    // 4. Simulated crash-recovery check (RPO=0): stage prepared row -> reopen store -> replay decide
    let crash_dir = root.join("crash_part");
    std::fs::create_dir_all(&crash_dir).unwrap();
    let crash_store = rdb::store::open_with_sync(crash_dir.to_str().unwrap(), rdb::store::SyncMode::Full).unwrap();
    let pk = row::pk_encode(&Value::Int(999_999)).unwrap();
    let rk = row::version_key(&s, row::row_slot(&s, &pk), &pk, 888_888);
    let mut rv = row::encode_row(&s, &[Value::Int(999_999), Value::Str("rec".into()), Value::Int(77), Value::Null, Value::Null]).unwrap();
    rv[0] = row::HEADER_PREPARED;
    let raft_stub = RwLock::new(stub_raft(&coord.conf));
    let (v, stg) = participant::vote_elr_stage(
        &crash_store, &raft_stub, &crash_dir, "crash-tx-1", "", 888_888, 888_887,
        &[Entry { key: rk.clone(), value: rv, kind: EntryKind::RowPrepared }], &[],
    ).unwrap();
    assert_eq!(v, participant::Vote::Yes);
    let crash_arc = Arc::new(crash_store);
    participant::await_staged(Arc::clone(&crash_arc), stg).await.unwrap();
    drop(crash_arc);
    let reopened = rdb::store::open_with_sync(crash_dir.to_str().unwrap(), rdb::store::SyncMode::Full).unwrap();
    assert!(participant::read_marker(&reopened, "crash-tx-1").is_some());
    let reg = rdb::sql::columnar::Registry::default();
    let committed_ts = participant::decide(&reopened, &crash_dir, &reg, "crash-tx-1", "127.0.0.1:37209", true, &[]).unwrap();
    assert_eq!(committed_ts, 888_888);
    let raw_final = rdb::store::ops::get_physical(&reopened, &rk).unwrap().expect("recovered row");
    assert_eq!(raw_final[0], row::HEADER_LIVE);
    drop(reopened);

    let out = serde_json::json!({
        "todo": "21-1",
        "legacy_json_compat_ok": true,
        "crash_recovery_rpo0_ok": true,
        "dist_scan_pushdown_bin_pooled": {
            "nodes": 4,
            "total_rows": total_rows,
            "matched_rows": matched_rows,
            "full_json_wire_bytes": full_json_bytes,
            "pushed_bin_wire_bytes": pushed_bin_bytes,
            "wire_reduction_pct": ((1.0 - pushed_bin_bytes as f64 / full_json_bytes as f64) * 10000.0).round() / 100.0,
            "pushed_gather_p50_ms": (scan_p50 * 1000.0).round() / 1000.0
        },
        "dist_2pc_3node_rpo0": {
            "baseline_19_5_tps": 143.8,
            "c1": { "tps": (tps_c1 * 10.0).round() / 10.0, "p50_ms": (p50_c1 * 1000.0).round() / 1000.0, "p99_ms": (p99_c1 * 1000.0).round() / 1000.0 },
            "c16": { "tps": (tps_c16 * 10.0).round() / 10.0, "p50_ms": (p50_c16 * 1000.0).round() / 1000.0, "p99_ms": (p99_c16 * 1000.0).round() / 1000.0 },
            "c32": { "tps": (tps_c32 * 10.0).round() / 10.0, "p50_ms": (p50_c32 * 1000.0).round() / 1000.0, "p99_ms": (p99_c32 * 1000.0).round() / 1000.0 },
            "c64": { "tps": (tps_c64 * 10.0).round() / 10.0, "p50_ms": (p50_c64 * 1000.0).round() / 1000.0, "p99_ms": (p99_c64 * 1000.0).round() / 1000.0 },
            "peak_tps_speedup_x": ((tps_c64.max(tps_c32).max(tps_c16) / 143.8) * 100.0).round() / 100.0,
            "pool_hits": h_after - h_before,
            "pool_misses": m_after - m_before
        }
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    let _ = std::fs::remove_dir_all(&root);
}
