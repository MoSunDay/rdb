//! 03-1 E2E verification: multi-column composite indexes (ASC/DESC), partial
//! indexes (`WHERE`), strict `INDEXED BY` / `NOT INDEXED`, left-prefix + range +
//! `LIKE 'prefix%'` pushdown, covering index scans, `ORDER BY ... LIMIT`
//! early-stop (code-grapher cursor pagination), streaming Top-N, and O(N) Hash
//! `GROUP BY` on slot-free `OrderedNative` tables.

use std::sync::{Arc, RwLock};

use rdb::sql::exec::{self, ExecOutcome, SqlSession};
use rdb::sql::parse::parse_statement;
use rdb::sql::storage::schema::Value;
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, monitor, state, store, topology};

fn ordered_shared(tag: &str) -> state::Shared {
    let dir = std::env::temp_dir().join(format!("rdb-031-e2e-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port: u16 = tag.parse().unwrap();
    let conf = conf::Config {
        bind: format!("127.0.0.1:{port}"),
        store_path: dir.to_str().unwrap().to_string(),
        raft_tcp_address: format!("127.0.0.1:{}", port + 100),
        raft_token: "test-token".into(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let path = store::data_path(&conf.store_path, &conf.bind);
    let st = store::open(path.to_str().unwrap()).unwrap();
    state::Shared {
        mode: state::Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(state::stub_raft(&conf))),
        monitor: Arc::new(monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf,
    }
}

async fn run_ok(sh: &state::Shared, sess: &mut SqlSession, sql: &str) -> ExecOutcome {
    exec::execute(sh, sess, parse_statement(sql).unwrap())
        .await
        .unwrap_or_else(|e| panic!("SQL failed ({sql}): {e:?}"))
}

async fn run_err(sh: &state::Shared, sess: &mut SqlSession, sql: &str) -> String {
    exec::execute(sh, sess, parse_statement(sql).unwrap())
        .await
        .expect_err(&format!("expected error for ({sql})"))
        .msg
}

async fn query_rows(sh: &state::Shared, sess: &mut SqlSession, sql: &str) -> Vec<Vec<Value>> {
    match run_ok(sh, sess, sql).await {
        ExecOutcome::Rows { rows, .. } => rows,
        other => panic!("expected Rows for ({sql}), got {other:?}"),
    }
}

async fn explain_text(sh: &state::Shared, sess: &mut SqlSession, sql: &str) -> String {
    query_rows(sh, sess, &format!("EXPLAIN {sql}"))
        .await
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Value::Str(s)) => Some(s),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn composite_index_left_prefix_desc_and_drop_isolation() {
    let sh = ordered_shared("43101");
    let mut sess = SqlSession::default();
    for sql in [
        "CREATE TABLE call_edges (id BIGINT PRIMARY KEY, repo_id BIGINT NOT NULL, resolution VARCHAR(32) NOT NULL, weight INT NOT NULL)",
        "CREATE INDEX idx_repo_res ON call_edges (repo_id, resolution)",
        "CREATE INDEX idx_repo_weight_desc ON call_edges (repo_id, weight DESC, id ASC)",
        "INSERT INTO call_edges VALUES (1, 10, 'resolved', 5), (2, 10, 'resolved', 50), (3, 10, 'unresolved', 30), (4, 10, 'resolved', 50), (5, 20, 'resolved', 99)",
    ] {
        run_ok(&sh, &mut sess, sql).await;
    }

    let plan = explain_text(
        &sh,
        &mut sess,
        "SELECT id, repo_id, resolution FROM call_edges WHERE repo_id = 10 AND resolution = 'resolved'",
    )
    .await;
    assert!(
        plan.contains("CoveringIndexScan idx_repo_res") || plan.contains("IndexScan idx_repo_res"),
        "expected idx_repo_res, got:\n{plan}"
    );
    let rows = query_rows(
        &sh,
        &mut sess,
        "SELECT id FROM call_edges WHERE repo_id = 10 AND resolution = 'resolved' ORDER BY id",
    )
    .await;
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(4)]
        ]
    );

    let desc_rows = query_rows(
        &sh,
        &mut sess,
        "SELECT id, weight FROM call_edges WHERE repo_id = 10 ORDER BY weight DESC, id ASC LIMIT 3",
    )
    .await;
    assert_eq!(
        desc_rows,
        vec![
            vec![Value::Int(2), Value::Int(50)],
            vec![Value::Int(4), Value::Int(50)],
            vec![Value::Int(3), Value::Int(30)],
        ]
    );

    // Dropping sibling index sharing leading col `repo_id` must NOT wipe `idx_repo_weight_desc`.
    run_ok(&sh, &mut sess, "DROP INDEX idx_repo_res ON call_edges").await;
    let after = query_rows(
        &sh,
        &mut sess,
        "SELECT id, weight FROM call_edges INDEXED BY idx_repo_weight_desc WHERE repo_id = 10 ORDER BY weight DESC, id ASC LIMIT 2",
    )
    .await;
    assert_eq!(
        after,
        vec![
            vec![Value::Int(2), Value::Int(50)],
            vec![Value::Int(4), Value::Int(50)]
        ]
    );
}

#[tokio::test]
async fn composite_unique_and_partial_unique_indexes_enforce_boundaries() {
    let sh = ordered_shared("43102");
    let mut sess = SqlSession::default();
    for sql in [
        "CREATE TABLE tasks (id BIGINT PRIMARY KEY, owner VARCHAR(32) NOT NULL, slug VARCHAR(32), status VARCHAR(16) NOT NULL, updated_at BIGINT NOT NULL)",
        "CREATE UNIQUE INDEX uq_active_task ON tasks (owner, slug) WHERE status != 'done'",
        "CREATE INDEX idx_active_recent ON tasks (updated_at DESC, id DESC) WHERE status = 'active'",
        "INSERT INTO tasks VALUES (1, 'alice', 'deploy', 'active', 100), (2, 'alice', 'deploy', 'done', 90), (3, 'alice', 'deploy', 'done', 95)",
        "INSERT INTO tasks VALUES (4, 'alice', NULL, 'active', 110), (5, 'alice', NULL, 'active', 120)",
    ] {
        run_ok(&sh, &mut sess, sql).await;
    }

    let _ = run_err(
        &sh,
        &mut sess,
        "INSERT INTO tasks VALUES (6, 'alice', 'deploy', 'active', 130)",
    )
    .await;

    // Crossing predicate boundary ('active' -> 'done') frees the partial unique claim.
    run_ok(
        &sh,
        &mut sess,
        "UPDATE tasks SET status = 'done' WHERE id = 1",
    )
    .await;
    run_ok(
        &sh,
        &mut sess,
        "INSERT INTO tasks VALUES (6, 'alice', 'deploy', 'active', 130)",
    )
    .await;
    let _ = run_err(
        &sh,
        &mut sess,
        "UPDATE tasks SET status = 'active' WHERE id = 1",
    )
    .await;

    let plan = explain_text(
        &sh,
        &mut sess,
        "SELECT id, updated_at FROM tasks WHERE status = 'active' ORDER BY updated_at DESC, id DESC LIMIT 2",
    )
    .await;
    assert!(plan.contains("idx_active_recent"), "got:\n{plan}");
    assert_eq!(
        query_rows(
            &sh,
            &mut sess,
            "SELECT id FROM tasks WHERE status = 'active' ORDER BY updated_at DESC, id DESC LIMIT 2",
        )
        .await,
        vec![vec![Value::Int(6)], vec![Value::Int(5)]]
    );
    assert_eq!(
        query_rows(
            &sh,
            &mut sess,
            "SELECT COUNT(*) FROM tasks WHERE updated_at >= 90"
        )
        .await,
        vec![vec![Value::Int(6)]]
    );
}

#[tokio::test]
async fn indexed_by_and_not_indexed_enforce_strict_sqlite_semantics() {
    let sh = ordered_shared("43103");
    let mut sess = SqlSession::default();
    for sql in [
        "CREATE TABLE items (id BIGINT PRIMARY KEY, cat VARCHAR(32) NOT NULL, active INT NOT NULL)",
        "CREATE INDEX idx_cat ON items (cat)",
        "CREATE INDEX idx_cat_active ON items (cat) WHERE active = 1",
        "INSERT INTO items VALUES (1, 'book', 1), (2, 'book', 0), (3, 'game', 1)",
    ] {
        run_ok(&sh, &mut sess, sql).await;
    }

    let p1 = explain_text(
        &sh,
        &mut sess,
        "SELECT id FROM items INDEXED BY idx_cat WHERE cat = 'book'",
    )
    .await;
    assert!(p1.contains("idx_cat"), "got:\n{p1}");
    let p2 = explain_text(
        &sh,
        &mut sess,
        "SELECT id FROM items NOT INDEXED WHERE cat = 'book'",
    )
    .await;
    assert!(p2.contains("SeqScan"), "got:\n{p2}");

    let e1 = run_err(
        &sh,
        &mut sess,
        "SELECT id FROM items INDEXED BY no_such_idx WHERE cat = 'book'",
    )
    .await;
    assert!(e1.contains("no such index"), "{e1}");
    let e2 = run_err(
        &sh,
        &mut sess,
        "SELECT id FROM items INDEXED BY idx_cat_active WHERE cat = 'book'",
    )
    .await;
    assert!(e2.contains("cannot use index"), "{e2}");

    assert_eq!(
        query_rows(
            &sh,
            &mut sess,
            "SELECT id FROM items INDEXED BY idx_cat_active WHERE cat = 'book' AND active = 1",
        )
        .await,
        vec![vec![Value::Int(1)]]
    );
}

#[tokio::test]
async fn code_grapher_cursor_pagination_range_like_and_covering_scan() {
    let sh = ordered_shared("43104");
    let mut sess = SqlSession::default();
    for sql in [
        "CREATE TABLE symbols (id BIGINT PRIMARY KEY, repo_id BIGINT NOT NULL, qual_path VARCHAR(128) NOT NULL, body VARCHAR(64) NOT NULL)",
        "CREATE INDEX idx_repo_id ON symbols (repo_id, id)",
        "CREATE INDEX idx_repo_qual ON symbols (repo_id, qual_path)",
    ] {
        run_ok(&sh, &mut sess, sql).await;
    }

    let vals: Vec<String> = (1..=200i64)
        .map(|i| {
            let repo = if i <= 150 { 1 } else { 2 };
            let qp = if i % 10 == 0 {
                format!("pkg::auth::sym_{i:03}")
            } else {
                format!("pkg::core::sym_{i:03}")
            };
            format!("({i}, {repo}, '{qp}', 'body_{i}')")
        })
        .collect();
    run_ok(
        &sh,
        &mut sess,
        &format!("INSERT INTO symbols VALUES {}", vals.join(", ")),
    )
    .await;

    let cursor_sql =
        "SELECT id, repo_id FROM symbols WHERE repo_id = 1 AND id > 50 ORDER BY id LIMIT 10";
    let plan = explain_text(&sh, &mut sess, cursor_sql).await;
    assert!(
        plan.contains("CoveringIndexScan idx_repo_id -> 10 rows"),
        "got:\n{plan}"
    );
    let expected: Vec<Vec<Value>> = (51..=60)
        .map(|i| vec![Value::Int(i), Value::Int(1)])
        .collect();
    assert_eq!(query_rows(&sh, &mut sess, cursor_sql).await, expected);

    let range_rows = query_rows(
        &sh,
        &mut sess,
        "SELECT id FROM symbols WHERE repo_id = 1 AND id >= 20 AND id < 25 ORDER BY id",
    )
    .await;
    assert_eq!(
        range_rows,
        (20..25).map(|i| vec![Value::Int(i)]).collect::<Vec<_>>()
    );

    let like_sql = "SELECT id, qual_path FROM symbols WHERE repo_id = 1 AND qual_path LIKE 'pkg::auth::%' ORDER BY id";
    let like_plan = explain_text(&sh, &mut sess, like_sql).await;
    assert!(like_plan.contains("idx_repo_qual"), "got:\n{like_plan}");
    let like_rows = query_rows(&sh, &mut sess, like_sql).await;
    assert_eq!(like_rows.len(), 15);
    assert_eq!(like_rows[0][0], Value::Int(10));
    assert_eq!(like_rows[14][0], Value::Int(150));
}

#[tokio::test]
async fn streaming_topn_and_large_hash_group_by() {
    let sh = ordered_shared("43105");
    let mut sess = SqlSession::default();
    run_ok(
        &sh,
        &mut sess,
        "CREATE TABLE metrics (id BIGINT PRIMARY KEY, grp INT NOT NULL, val INT NOT NULL)",
    )
    .await;
    let vals: Vec<String> = (0..1000i64)
        .map(|i| format!("({}, {}, {})", i + 1, i % 250, (i % 250) + 1))
        .collect();
    run_ok(
        &sh,
        &mut sess,
        &format!("INSERT INTO metrics VALUES {}", vals.join(", ")),
    )
    .await;

    let top = query_rows(
        &sh,
        &mut sess,
        "SELECT grp, COUNT(*), SUM(val) FROM metrics GROUP BY grp ORDER BY SUM(val) DESC, grp ASC LIMIT 5 OFFSET 2",
    )
    .await;
    assert_eq!(
        top,
        vec![
            vec![Value::Int(247), Value::Int(4), Value::Int(992)],
            vec![Value::Int(246), Value::Int(4), Value::Int(988)],
            vec![Value::Int(245), Value::Int(4), Value::Int(984)],
            vec![Value::Int(244), Value::Int(4), Value::Int(980)],
            vec![Value::Int(243), Value::Int(4), Value::Int(976)],
        ]
    );
    let distinct = query_rows(&sh, &mut sess, "SELECT DISTINCT grp FROM metrics").await;
    assert_eq!(distinct.len(), 250);
    assert_eq!(distinct[0], vec![Value::Int(0)]);
    assert_eq!(distinct[1], vec![Value::Int(1)]);
}
