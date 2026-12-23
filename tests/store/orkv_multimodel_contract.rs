//! Native ORkv multi-model & ops verification suite (`06-1`):
//! exercises `orkv-tx` (OCC-FCW conflict + Savepoint + 2PC), `orkv-jsonb`
//! (`ORJB02/03` + `CF_JSON_IDX` secondary index), `orkv-search` (BMW + AVX2
//! HNSW + RRF hybrid), `orkv-columnar` (StarRocks HTAP aggregate), and
//! `orkv_checkpoint` / `orkv_scrub` / `orkv_prometheus_metrics` / `orkv_healthz` / `orkv_readyz`.

#![cfg(feature = "backend-orkv")]

use orkv::ProbeStatus;
use orkv_columnar::{
    AggOp, AggQuery, AggResult, ColDef, ColType, ColValue, FilterExpr, PagePredicate, TableSchema,
};
use orkv_jsonb::JsonPathIndexSpec;
use orkv_search::{DistanceMetric, FusionMode, HnswConfig, TokenizerConfig};
use serde_json::json;

use rdb::storage_port::keyspace::CF_KV;
use rdb::storage_port::orkv_adapter::{
    create_checkpoint, healthz, native_tx_begin, native_tx_commit, native_tx_commit_2pc,
    native_tx_get, native_tx_prepare_2pc, native_tx_put, native_tx_rollback_2pc,
    native_tx_rollback_to, native_tx_savepoint, open_orkv_handle, prometheus_metrics, readyz,
    run_scrub,
};
use rdb::storage_port::orkv_multimodel::{
    aggregate_htap, hybrid_query, hybrid_upsert_doc, ingest_htap_rows, json_extract_path,
    json_put_indexed, json_query_eq, open_htap_table, open_hybrid_index,
};
use rdb::storage_port::types::PortError;

#[test]
fn orkv_native_mvcc_occ_fcw_savepoint_and_2pc() {
    let dir = tempfile::tempdir().expect("tempdir");
    let h = open_orkv_handle(&dir.path().join("db")).expect("open orkv");

    // Savepoint + Read-Your-Writes + OCC-FCW conflict detection.
    let mut t1 = native_tx_begin(&h).expect("begin t1");
    let mut t2 = native_tx_begin(&h).expect("begin t2");

    native_tx_put(&mut t1, CF_KV, b"acct:1".to_vec(), b"100".to_vec());
    native_tx_savepoint(&mut t1, "sp_a");
    native_tx_put(&mut t1, CF_KV, b"acct:1".to_vec(), b"999".to_vec());
    assert_eq!(
        native_tx_get(&h, &t1, CF_KV, b"acct:1").unwrap(),
        Some(b"999".to_vec())
    );
    native_tx_rollback_to(&mut t1, "sp_a").unwrap();
    assert_eq!(
        native_tx_get(&h, &t1, CF_KV, b"acct:1").unwrap(),
        Some(b"100".to_vec())
    );
    native_tx_commit(&h, t1).expect("t1 commits cleanly");

    // t2 started before t1 committed and writes the same key -> OCC-FCW conflict!
    native_tx_put(&mut t2, CF_KV, b"acct:1".to_vec(), b"200".to_vec());
    assert!(
        matches!(native_tx_commit(&h, t2), Err(PortError::Conflict(_))),
        "concurrent write on same key must trigger OCC-FCW conflict"
    );

    // Binary 2PC prepare -> commit & prepare -> rollback.
    let mut p1 = native_tx_begin(&h).expect("begin 2pc commit");
    native_tx_put(&mut p1, CF_KV, b"twopc:ok".to_vec(), b"yes".to_vec());
    let _prep_ts = native_tx_prepare_2pc(&h, "tx-ok-1".into(), p1, 7).expect("prepare");
    native_tx_commit_2pc(&h, "tx-ok-1", 7).expect("commit 2pc");

    let mut p2 = native_tx_begin(&h).expect("begin 2pc abort");
    native_tx_put(&mut p2, CF_KV, b"twopc:abort".to_vec(), b"no".to_vec());
    native_tx_prepare_2pc(&h, "tx-abort-1".into(), p2, 7).expect("prepare abort");
    native_tx_rollback_2pc(&h, "tx-abort-1").expect("rollback 2pc");

    let check = native_tx_begin(&h).expect("begin check");
    assert_eq!(
        native_tx_get(&h, &check, CF_KV, b"twopc:ok").unwrap(),
        Some(b"yes".to_vec())
    );
    assert_eq!(
        native_tx_get(&h, &check, CF_KV, b"twopc:abort").unwrap(),
        None
    );
}

#[test]
fn orkv_native_jsonb_search_columnar_scrub_metrics_and_probes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let h = open_orkv_handle(&dir.path().join("db")).expect("open orkv");

    // 1. Native ORJB02/03 JSONB + CF_JSON_IDX secondary index query.
    let spec = JsonPathIndexSpec {
        name: "idx_role".into(),
        collection: "users".into(),
        path: "$.role".into(),
        multikey: false,
    };
    json_put_indexed(
        &h,
        "users",
        "u1",
        &json!({"name": "alice", "role": "admin"}),
        std::slice::from_ref(&spec),
    )
    .expect("json put u1");
    json_put_indexed(
        &h,
        "users",
        "u2",
        &json!({"name": "bob", "role": "guest"}),
        std::slice::from_ref(&spec),
    )
    .expect("json put u2");
    assert_eq!(
        json_extract_path(&h, "users", "u1", "$.name").unwrap(),
        Some(json!("alice"))
    );
    let admins = json_query_eq(&h, &spec, &json!("admin"), 10).expect("json query eq");
    assert_eq!(admins, vec!["u1".to_string()]);

    // 2. Native orkv-search Block-Max WAND BM25 + AVX2 HNSW + RRF Hybrid Search.
    let hnsw_cfg = HnswConfig {
        dim: 4,
        metric: DistanceMetric::Cosine,
        ..HnswConfig::default()
    };
    let idx = open_hybrid_index(&h, "docs", TokenizerConfig::default(), hnsw_cfg)
        .expect("open hybrid index");
    hybrid_upsert_doc(
        &idx,
        1,
        "rust storage engine orkv",
        &[],
        &[1.0, 0.0, 0.0, 0.0],
    )
    .expect("upsert doc 1");
    hybrid_upsert_doc(&idx, 2, "python web framework", &[], &[0.0, 1.0, 0.0, 0.0])
        .expect("upsert doc 2");
    let hits = hybrid_query(
        &h,
        &idx,
        "rust orkv",
        &[0.98, 0.02, 0.0, 0.0],
        None,
        2,
        FusionMode::Rrf {
            k: 60.0,
            fts_weight: 1.0,
            vec_weight: 1.0,
        },
    )
    .expect("hybrid query");
    assert!(!hits.is_empty());
    assert_eq!(hits[0].doc_id, 1);

    // 3. Native orkv-columnar HTAP table ingest + AVX2 GROUP BY aggregate.
    let schema = TableSchema {
        table_id: 10,
        pk_col_idx: 0,
        columns: vec![
            ColDef {
                name: "id".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: true,
            },
            ColDef {
                name: "region".into(),
                col_type: ColType::Str,
                nullable: false,
                bloom_filter: true,
            },
            ColDef {
                name: "amount".into(),
                col_type: ColType::Float64,
                nullable: false,
                bloom_filter: false,
            },
        ],
    };
    let tbl = open_htap_table(&h, "sales", schema).expect("open htap");
    let rows = vec![
        vec![
            ColValue::Int64(1),
            ColValue::Str("us".into()),
            ColValue::Float64(10.0),
        ],
        vec![
            ColValue::Int64(2),
            ColValue::Str("us".into()),
            ColValue::Float64(25.0),
        ],
        vec![
            ColValue::Int64(3),
            ColValue::Str("eu".into()),
            ColValue::Float64(40.0),
        ],
    ];
    assert!(ingest_htap_rows(&tbl, &rows).expect("ingest") >= 1);
    let q = AggQuery {
        filters: vec![FilterExpr {
            col_idx: 1,
            pred: PagePredicate::Eq(ColValue::Str("us".into())),
        }],
        group_by: vec![1],
        aggs: vec![AggOp::Sum(2)],
    };
    let (groups, _stats) = aggregate_htap(&h, &tbl, &q).expect("htap agg");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].values[0], AggResult::Float64(35.0));

    // 4. Online Checkpoint, CRC32C Scrub, Prometheus /metrics, and /healthz + /readyz.
    let ckpt_dir = dir.path().join("ckpt");
    let summary = create_checkpoint(&h, &ckpt_dir).expect("checkpoint");
    assert!(summary.file_count >= 1);

    let scrub = run_scrub(&h).expect("scrub");
    assert!(scrub.ok, "corrupted: {:?}", scrub.corrupted_files);

    let metrics = prometheus_metrics(&h).expect("metrics");
    assert!(
        metrics.contains("orkv_"),
        "missing orkv_* metrics: {metrics}"
    );

    let hz = healthz(&h).expect("healthz");
    assert_ne!(hz.status, ProbeStatus::Unhealthy);
    let rz = readyz(&h).expect("readyz");
    assert_ne!(rz.status, ProbeStatus::Unhealthy);
}
