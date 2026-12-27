//! Unit & integration tests for `21-2` (PGWire fast_wire, MySQL fast_wire_dml, HTAP dict cap).

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use bytes::BytesMut;

use crate::sql::exec::{execute, SqlSession};
use crate::sql::front::fast_wire_dml::{try_stage_fast_update, FastDmlOutcome};
use crate::sql::parse::parse_statement;
use crate::sql::pg::fast_wire::{
    parse_fast_pk_template, try_encode_pg_extended_pk, try_encode_pg_simple_query, PgFastWireState,
};
use crate::sql::storage::catalog;
use crate::sql::storage::latest::decode_shadow;
use crate::sql::storage::row;
use crate::sql::storage::schema::Value;
use crate::state::{stub_raft, Mode, Shared};
use crate::store::SyncMode;

pub(super) async fn open_test_shared(tag: &str) -> (Arc<Shared>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let conf = crate::conf::Config {
        bind: format!("127.0.0.1:{tag}"),
        store_path: dir.path().to_string_lossy().into_owned(),
        keyspace_layout: crate::storage_port::keyspace::KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let path = dir.path().join(tag);
    let store = crate::store::open_with_sync(path.to_str().expect("path"), SyncMode::Full)
        .expect("open store");
    let shared = Arc::new(Shared {
        mode: Mode::Normal,
        store: Arc::new(store),
        topology: Arc::new(RwLock::new(crate::topology::empty())),
        raft: Arc::new(RwLock::new(stub_raft(&conf))),
        monitor: Arc::new(crate::monitor::new_collector()),
        latch: crate::ds::latch::Latch::new(),
        wait_hub: crate::ds::wait::WaitHub::new(),
        lite: Arc::new(crate::lite::new_runtime()),
        sql_ts: Arc::new(crate::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
        conf,
    });
    (shared, dir)
}

async fn run_sql(shared: &Arc<Shared>, sess: &mut SqlSession, sql: &str) -> Vec<Vec<Value>> {
    let stmt = parse_statement(sql).expect("parse sql");
    match execute(shared, sess, stmt).await.expect("exec sql") {
        crate::sql::exec::ExecOutcome::Rows { rows, .. } => rows,
        _ => Vec::new(),
    }
}

fn count_pg_data_rows(buf: &[u8]) -> usize {
    let (mut off, mut rows) = (0usize, 0usize);
    while off + 5 <= buf.len() {
        let tag = buf[off];
        let len =
            u32::from_be_bytes([buf[off + 1], buf[off + 2], buf[off + 3], buf[off + 4]]) as usize;
        if tag == b'D' {
            rows += 1;
        }
        off += 1 + len;
    }
    rows
}

#[tokio::test]
async fn pg_fast_wire_simple_range_idx_extended_and_ddl_eviction() {
    let (shared, _dir) = open_test_shared("pg_fw").await;
    let mut sess = SqlSession::default();
    run_sql(
        &shared,
        &mut sess,
        "CREATE TABLE pg_t (pk BIGINT PRIMARY KEY, c1 VARCHAR(32), c2 BIGINT)",
    )
    .await;
    run_sql(&shared, &mut sess, "CREATE INDEX idx_pg_t_c2 ON pg_t (c2)").await;
    run_sql(
        &shared,
        &mut sess,
        "INSERT INTO pg_t VALUES (1,'a',10),(2,'b',42),(3,'c',42),(4,'d',99)",
    )
    .await;

    let mut state = PgFastWireState::default();
    let mut out = BytesMut::new();

    // Simple PK point hit + warm dense cache hit.
    assert!(try_encode_pg_simple_query(
        &shared,
        b"SELECT * FROM pg_t WHERE pk = 2\0",
        b'I',
        &mut state,
        &mut out,
    ));
    assert_eq!(count_pg_data_rows(&out), 1);
    assert!(out.windows(2).any(|w| w == b"42"));

    // PK BETWEEN hit.
    assert!(try_encode_pg_simple_query(
        &shared,
        b"SELECT * FROM pg_t WHERE pk BETWEEN 1 AND 3\0",
        b'I',
        &mut state,
        &mut out,
    ));
    assert_eq!(count_pg_data_rows(&out), 3);

    // Secondary-index equality hit.
    assert!(try_encode_pg_simple_query(
        &shared,
        b"SELECT * FROM pg_t WHERE c2 = 42\0",
        b'I',
        &mut state,
        &mut out,
    ));
    assert_eq!(count_pg_data_rows(&out), 2);

    // Extended Query template + execution.
    assert_eq!(
        parse_fast_pk_template("SELECT * FROM pg_t WHERE pk = $1"),
        Some(("pg_t".to_string(), "pk".to_string()))
    );
    out.clear();
    assert!(try_encode_pg_extended_pk(
        &shared, "pg_t", "pk", 4, &mut state, &mut out
    ));
    assert_eq!(count_pg_data_rows(&out), 1);
    assert!(out.windows(2).any(|w| w == b"99"));

    // UPDATE invalidates cached dense bytes immediately.
    run_sql(&shared, &mut sess, "UPDATE pg_t SET c2 = 777 WHERE pk = 2").await;
    assert!(try_encode_pg_simple_query(
        &shared,
        b"SELECT * FROM pg_t WHERE pk = 2\0",
        b'I',
        &mut state,
        &mut out,
    ));
    assert!(out.windows(3).any(|w| w == b"777"));

    // DROP + recreate evicts stale cached schema/bytes.
    run_sql(&shared, &mut sess, "DROP TABLE pg_t").await;
    run_sql(
        &shared,
        &mut sess,
        "CREATE TABLE pg_t (pk BIGINT PRIMARY KEY, c1 VARCHAR(32), c2 BIGINT)",
    )
    .await;
    run_sql(
        &shared,
        &mut sess,
        "INSERT INTO pg_t VALUES (2,'new',888)",
    )
    .await;
    assert!(try_encode_pg_simple_query(
        &shared,
        b"SELECT * FROM pg_t WHERE pk = 2\0",
        b'I',
        &mut state,
        &mut out,
    ));
    assert!(out.windows(3).any(|w| w == b"888"));
}

#[tokio::test]
async fn mysql_fast_wire_dml_rpo0_and_safety_fallbacks() {
    let (shared, _dir) = open_test_shared("mysql_fw_dml").await;
    let mut sess = SqlSession::default();
    run_sql(
        &shared,
        &mut sess,
        "CREATE TABLE t_dml (pk BIGINT PRIMARY KEY, c1 VARCHAR(32), c2 BIGINT, c3 BIGINT)",
    )
    .await;
    run_sql(&shared, &mut sess, "CREATE INDEX idx_tdml_c3 ON t_dml (c3)").await;
    run_sql(
        &shared,
        &mut sess,
        "INSERT INTO t_dml VALUES (1,'hello',10,100),(2,'world',20,200)",
    )
    .await;

    // 1. Add update stages RPO=0 ELR and updates row in-place.
    match try_stage_fast_update(&shared, &sess, b"UPDATE t_dml SET c2 = c2 + 5 WHERE pk = 1") {
        Some(FastDmlOutcome::PendingElr { rx, affected }) => {
            assert_eq!(affected, 1);
            rx.await.expect("elr rx").expect("elr durable");
        }
        _ => panic!("expected PendingElr for simple PK UPDATE"),
    }
    let rows = run_sql(&shared, &mut sess, "SELECT c2 FROM t_dml WHERE pk = 1").await;
    assert_eq!(rows, vec![vec![Value::Int(15)]]);

    // 2. Assign update persists directly to shadow row.
    match try_stage_fast_update(&shared, &sess, b"UPDATE t_dml SET c2 = 99 WHERE pk = 2") {
        Some(FastDmlOutcome::PendingElr { rx, affected }) => {
            assert_eq!(affected, 1);
            rx.await.expect("elr rx").expect("elr durable");
        }
        _ => panic!("expected PendingElr for assign UPDATE"),
    }
    let schema = catalog::lookup_arc(&shared, "t_dml")
        .expect("cat")
        .expect("schema");
    let mut lkey = [0u8; 14];
    lkey[0] = crate::sql::storage::latest::LATEST_ROW_TAG;
    lkey[1..5].copy_from_slice(&schema.id.to_be_bytes());
    lkey[5] = 0x02;
    lkey[6..14].copy_from_slice(&((2i64 as u64) ^ (1u64 << 63)).to_be_bytes());
    let raw_buf = crate::store::get_physical_bytes(&shared.store, &lkey)
        .expect("get")
        .expect("shadow");
    let (_, raw) = decode_shadow(&raw_buf).expect("decode shadow");
    let (_, vals) = row::decode_version(&schema, raw).expect("decode row");
    assert_eq!(vals[2], Value::Int(99));

    // 3. Missing PK returns ImmediateOk(0).
    assert!(matches!(
        try_stage_fast_update(&shared, &sess, b"UPDATE t_dml SET c2 = c2 + 1 WHERE pk = 999"),
        Some(FastDmlOutcome::ImmediateOk(0))
    ));

    // 4. Updating indexed column must fall back (None).
    assert!(try_stage_fast_update(
        &shared,
        &sess,
        b"UPDATE t_dml SET c3 = c3 + 1 WHERE pk = 1"
    )
    .is_none());

    // 5. Table with UPDATE trigger must fall back (None).
    run_sql(&shared, &mut sess, "CREATE TABLE audit (n BIGINT PRIMARY KEY)").await;
    run_sql(
        &shared,
        &mut sess,
        "CREATE TRIGGER tr_upd AFTER UPDATE ON t_dml BEGIN INSERT INTO audit VALUES (1); END",
    )
    .await;
    assert!(try_stage_fast_update(
        &shared,
        &sess,
        b"UPDATE t_dml SET c2 = c2 + 1 WHERE pk = 1"
    )
    .is_none());

    // 6. Table with CHECK constraint must fall back (None).
    run_sql(
        &shared,
        &mut sess,
        "CREATE TABLE t_chk (pk BIGINT PRIMARY KEY, c2 BIGINT CHECK (c2 > 0))",
    )
    .await;
    run_sql(&shared, &mut sess, "INSERT INTO t_chk VALUES (1, 10)").await;
    assert!(try_stage_fast_update(
        &shared,
        &sess,
        b"UPDATE t_chk SET c2 = -5 WHERE pk = 1"
    )
    .is_none());
}

#[tokio::test]
async fn htap_high_cardinality_text_cap_and_dense_int_groupby() {
    let (shared, _dir) = open_test_shared("htap_cap").await;
    let mut sess = SqlSession::default();
    run_sql(
        &shared,
        &mut sess,
        "CREATE TABLE htap_syms (id BIGINT PRIMARY KEY, repo_id BIGINT NOT NULL, name VARCHAR(64) NOT NULL)",
    )
    .await;
    for chunk in (0..17_000usize).step_by(500) {
        let vals: Vec<String> = (chunk..chunk + 500)
            .map(|i| format!("({}, {}, 'uniq_sym_{i:06}')", i + 1, (i % 10) + 1))
            .collect();
        run_sql(
            &shared,
            &mut sess,
            &format!("INSERT INTO htap_syms VALUES {}", vals.join(",")),
        )
        .await;
    }
    let r1 = run_sql(
        &shared,
        &mut sess,
        "SELECT repo_id, COUNT(*) FROM htap_syms GROUP BY repo_id ORDER BY repo_id",
    )
    .await;
    let r2 = run_sql(
        &shared,
        &mut sess,
        "SELECT repo_id, COUNT(*) FROM htap_syms GROUP BY repo_id ORDER BY repo_id",
    )
    .await;
    assert_eq!(r1.len(), 10);
    assert_eq!(r1, r2);
    assert_eq!(r1[0], vec![Value::Int(1), Value::Int(1700)]);
}
