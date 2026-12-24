//! Shared node bootstrap & HTAP AnalyticalLearner verification helpers (`11-3`).

use std::collections::HashMap;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use orkv_columnar::{
    write_segment_v2, AggOp, AggQuery, AggResult, ColDef, ColType, ColValue, ColumnBatch,
    ColumnVector, ProjectQuery, SegmentWriteOptions, TableSchema as ColTableSchema,
};
use orkv_io::{new_io_engine, IoMode};
use serde_json::{json, Value as JsonValue};

use rdb::cluster_port::{
    open_orkv_native_cluster, orkv_cluster_attach_learner, orkv_cluster_close,
    orkv_cluster_learner_aggregate, orkv_cluster_learner_drain, orkv_cluster_learner_htap_stats,
    orkv_cluster_learner_ingest_segment, orkv_cluster_learner_project,
    orkv_cluster_make_store_dispatcher, orkv_cluster_register_learner,
    orkv_cluster_route_analytical_read, orkv_cluster_status, OrkvClusterConfig, OrkvNativeCluster,
    OrkvNodeRole, OrkvPeerSpec, ReplMode,
};
use rdb::sql::exec::{execute, ExecOutcome, SqlSession};
use rdb::sql::parse::parse_statement;
use rdb::sql::storage::schema::Value;
use rdb::state::{self, Mode, Shared};
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::store::{self, Store};

pub struct NodeCtx {
    pub shared: Arc<Shared>,
    pub cluster: Arc<OrkvNativeCluster>,
    pub bind: String,
    pub sql_rpc: String,
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[allow(clippy::too_many_arguments)]
pub fn build_node(
    dir: &Path,
    node_id: u64,
    bind: String,
    repl_bind: String,
    sql_rpc: String,
    peers: Vec<OrkvPeerSpec>,
    init_leader: Option<u64>,
    repl_mode: ReplMode,
    region_count: u16,
) -> NodeCtx {
    std::fs::create_dir_all(dir).unwrap();
    let st = Arc::new(store::open(dir.to_str().unwrap()).expect("open orkv store"));
    let lsm = Arc::clone(&store::as_orkv_db(&st).expect("orkv db").lsm);
    let cfg = OrkvClusterConfig {
        node_id,
        repl_bind,
        advertise_addr: bind.clone(),
        repl_mode,
        region_peers: peers,
        initial_leader_id: init_leader,
        lease_ms: 15_000,
        region_count,
        repl_compression_lz4: true,
        flat_lease_enabled: true,
        transport_lanes_per_peer: 2,
        ..Default::default()
    };
    let cluster = open_orkv_native_cluster(lsm, cfg, Some(&dir.join("htap"))).unwrap();
    #[allow(irrefutable_let_patterns)]
    if let Store::Orkv(ref os) = *st {
        store::orkv_store::attach_write_dispatcher(
            os,
            orkv_cluster_make_store_dispatcher(Arc::clone(&cluster)),
        );
    }
    state::attach_orkv_cluster(&st, &cluster);
    let conf = rdb::conf::Config {
        bind: bind.clone(),
        store_path: dir.to_string_lossy().into_owned(),
        sql_rpc_bind: sql_rpc.clone(),
        raft_token: "dist-11-3-token".to_string(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let st_now = orkv_cluster_status(&cluster);
    let mut raft = state::stub_raft(&conf);
    raft.is_leader = matches!(st_now.role, OrkvNodeRole::Leader | OrkvNodeRole::Standalone);
    raft.leader_addr = st_now.leader_hint.unwrap_or_else(|| bind.clone());
    raft.local_sink = Some(Arc::clone(&st));
    let shared = Arc::new(Shared {
        mode: Mode::Normal,
        store: Arc::clone(&st),
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(raft)),
        monitor: Arc::new(rdb::monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
        conf,
    });
    state::hydrate_local_catalog(&shared);
    NodeCtx {
        shared,
        cluster,
        bind,
        sql_rpc,
    }
}

pub async fn run_sql(shared: &Shared, sess: &mut SqlSession, sql: &str) -> ExecOutcome {
    let stmt = parse_statement(sql).unwrap_or_else(|e| panic!("parse `{sql}`: {e}"));
    execute(shared, sess, stmt)
        .await
        .unwrap_or_else(|e| panic!("exec `{sql}`: {e}"))
}

pub fn scalar_i64(out: ExecOutcome) -> i64 {
    match out {
        ExecOutcome::Rows { rows, .. } => match &rows[0][0] {
            Value::Int(i) => *i,
            other => panic!("expected Int, got {other:?}"),
        },
        other => panic!("expected Rows, got {other:?}"),
    }
}

/// Verify end-to-end HTAP `AnalyticalLearner` registration, `ORCOL03` columnar
/// segment ingest, AVX2 `GROUP BY` aggregation, projection, and non-blocking OLTP.
pub async fn verify_htap_learner_phase(
    root: &Path,
    leader: &NodeCtx,
    leader_sess: &mut SqlSession,
) -> JsonValue {
    let learner_port = free_port();
    let learner_dir = root.join("htap_learner_n6");
    let spec = OrkvPeerSpec {
        node_id: 6,
        repl_addr: format!("127.0.0.1:{learner_port}"),
        client_addr: format!("127.0.0.1:{learner_port}"),
        is_learner: true,
    };
    let learner_node = build_node(
        &learner_dir,
        6,
        spec.client_addr.clone(),
        spec.repl_addr.clone(),
        String::new(),
        vec![spec.clone()],
        Some(2),
        ReplMode::LocalBypass,
        1,
    );
    let col_schema = ColTableSchema {
        table_id: 99,
        pk_col_idx: 0,
        columns: vec![
            ColDef {
                name: "id".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: true,
            },
            ColDef {
                name: "grp".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: false,
            },
            ColDef {
                name: "amt".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: false,
            },
        ],
    };
    let lp = orkv_cluster_attach_learner(
        &learner_node.cluster,
        "127.0.0.1:0",
        &learner_dir.join("htap_col"),
        col_schema.clone(),
    )
    .unwrap();
    orkv_cluster_register_learner(
        &leader.cluster,
        1,
        OrkvPeerSpec {
            node_id: 6,
            repl_addr: lp.addr,
            client_addr: spec.client_addr,
            is_learner: true,
        },
    )
    .unwrap();
    let ana_route = orkv_cluster_route_analytical_read(&leader.cluster, b"orders/1").unwrap();
    assert_eq!(ana_route.leader_node_id, 6);

    let n_rows = 4000usize;
    let valid = vec![true; n_rows];
    let batch = ColumnBatch {
        num_rows: n_rows,
        columns: vec![
            ColumnVector::Int64 {
                data: (1..=n_rows as i64).collect(),
                valid: valid.clone(),
            },
            ColumnVector::Int64 {
                data: (0..n_rows as i64).map(|i| i % 4).collect(),
                valid: valid.clone(),
            },
            ColumnVector::Int64 {
                data: (0..n_rows as i64).map(|i| (i % 4) + 10).collect(),
                valid,
            },
        ],
    };
    let seg_path = root.join("seg_0001.orcol");
    let io = new_io_engine(IoMode::default());
    write_segment_v2(
        &io,
        &seg_path,
        1,
        &col_schema,
        &batch,
        &SegmentWriteOptions::default(),
    )
    .unwrap();
    let seg_id = orkv_cluster_learner_ingest_segment(&learner_node.cluster, &seg_path).unwrap();

    let (agg_rows, agg_stats) = orkv_cluster_learner_aggregate(
        &learner_node.cluster,
        &AggQuery {
            filters: vec![],
            group_by: vec![1],
            aggs: vec![AggOp::CountAll, AggOp::Sum(2)],
        },
    )
    .unwrap();
    assert_eq!(agg_rows.len(), 4);
    let total_rows: i64 = agg_rows
        .iter()
        .map(|r| match r.values[0] {
            AggResult::Int64(c) => c,
            _ => 0,
        })
        .sum();
    let total_sum: i64 = agg_rows
        .iter()
        .map(|r| match r.values[1] {
            AggResult::Int64(s) => s,
            AggResult::Float64(f) => f as i64,
            _ => 0,
        })
        .sum();
    assert_eq!(total_rows, 4000);
    assert_eq!(total_sum, 46_000);

    let (proj_rows, _) = orkv_cluster_learner_project(
        &learner_node.cluster,
        &ProjectQuery {
            filters: vec![],
            project_cols: vec![0, 2],
            limit: Some(5),
        },
    )
    .unwrap();
    assert_eq!(proj_rows.len(), 5);
    assert!(matches!(proj_rows[0][0], ColValue::Int64(1)));
    assert!(orkv_cluster_learner_drain(
        &learner_node.cluster,
        Duration::from_secs(2)
    ));
    let (_fs, htap_st) = orkv_cluster_learner_htap_stats(&learner_node.cluster).unwrap();
    assert!(htap_st.segment_count >= 1);

    // Stopping Learner must never block OLTP Leader writes.
    orkv_cluster_close(&learner_node.cluster);
    run_sql(
        &leader.shared,
        leader_sess,
        "INSERT INTO orders (note, amt) VALUES ('oltp_unblocked', 1200)",
    )
    .await;
    assert_eq!(
        scalar_i64(run_sql(&leader.shared, leader_sess, "SELECT COUNT(*) FROM orders").await),
        12
    );
    json!({
        "learner_node_id": ana_route.leader_node_id,
        "ingested_segment_id": seg_id,
        "ingested_segments": htap_st.segment_count,
        "agg_groups": agg_rows.len(),
        "agg_total_rows": total_rows,
        "agg_total_sum": total_sum,
        "agg_avx2_used": agg_stats.avx2_used,
        "project_rows": proj_rows.len(),
        "oltp_unblocked_after_learner_stop": true
    })
}
