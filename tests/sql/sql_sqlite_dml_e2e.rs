//! 03-2 E2E: SQLite/Turso/libSQL ON CONFLICT, INSERT OR IGNORE/REPLACE,
//! RETURNING, UPDATE/DELETE subquery LIMIT, DEFAULT (datetime('now')), and
//! zero-rewrite ALTER TABLE ADD COLUMN across 8-column null-bitmap boundaries.

use std::sync::{Arc, RwLock};

use rdb::sql::exec::{self, ExecOutcome, SqlSession};
use rdb::sql::parse::{bind_placeholders, parse_statement, placeholder_count};
use rdb::sql::storage::schema::Value;
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, monitor, state, store, topology};

fn shared(tag: &str) -> state::Shared {
    let dir = std::env::temp_dir().join(format!("rdb-032-e2e-{}-{tag}", std::process::id()));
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
    let st = store::open(
        store::data_path(&conf.store_path, &conf.bind)
            .to_str()
            .unwrap(),
    )
    .unwrap();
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

async fn ok(sh: &state::Shared, s: &mut SqlSession, sql: &str) -> ExecOutcome {
    exec::execute(sh, s, parse_statement(sql).unwrap())
        .await
        .unwrap_or_else(|e| panic!("SQL failed ({sql}): {e:?}"))
}

async fn err(sh: &state::Shared, s: &mut SqlSession, sql: &str) -> String {
    match parse_statement(sql) {
        Err(e) => e.msg,
        Ok(stmt) => exec::execute(sh, s, stmt).await.expect_err(sql).msg,
    }
}

async fn q(sh: &state::Shared, s: &mut SqlSession, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    match ok(sh, s, sql).await {
        ExecOutcome::Rows { columns, rows } => {
            (columns.into_iter().map(|c| c.name).collect(), rows)
        }
        other => panic!("expected Rows for {sql}, got {other:?}"),
    }
}

fn is_utc_dt(v: &Value) -> bool {
    let Value::Str(s) = v else { return false };
    let b = s.as_bytes();
    b.len() == 19 && b[4] == b'-' && b[7] == b'-' && b[10] == b' ' && b[13] == b':' && b[16] == b':'
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

#[tokio::test]
async fn on_conflict_pk_composite_partial_and_returning() {
    let sh = shared("32001");
    let mut se = SqlSession::default();

    // 1) PK ON CONFLICT DO UPDATE & DO NOTHING + RETURNING
    ok(
        &sh,
        &mut se,
        "CREATE TABLE kv (id INT PRIMARY KEY, val TEXT)",
    )
    .await;
    let (cols, rows) = q(
        &sh,
        &mut se,
        "INSERT INTO kv (id, val) VALUES (1, 'a'), (2, 'b') RETURNING id, val",
    )
    .await;
    assert_eq!(cols, vec!["id", "val"]);
    assert_eq!(rows.len(), 2);

    let (_, rows) = q(
        &sh,
        &mut se,
        "INSERT INTO kv (id, val) VALUES (1, 'a2'), (3, 'c') \
         ON CONFLICT(id) DO UPDATE SET val = excluded.val RETURNING id, val",
    )
    .await;
    assert_eq!(
        rows,
        vec![vec![Value::Int(1), s("a2")], vec![Value::Int(3), s("c")]]
    );

    // Skipped rows in DO NOTHING must NOT appear in RETURNING and must NOT overwrite.
    let (cols, rows) = q(
        &sh,
        &mut se,
        "INSERT INTO kv (id, val) VALUES (1, 'nope'), (2, 'nope2') ON CONFLICT DO NOTHING RETURNING id",
    )
    .await;
    assert_eq!(cols, vec!["id"]);
    assert!(rows.is_empty());

    // 2) Exact code-grapher 4-col composite unique index + COALESCE(excluded.*, tbl.*)
    ok(&sh, &mut se, "CREATE TABLE call_edges (id INT PRIMARY KEY, caller_id INT, callee_name TEXT, kind TEXT, source TEXT, line INT)").await;
    ok(
        &sh,
        &mut se,
        "CREATE UNIQUE INDEX uq_call ON call_edges (caller_id, callee_name, kind, source)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO call_edges VALUES (10, 1, 'foo', 'direct', 'ast', 42)",
    )
    .await;
    let (_, r1) = q(
        &sh,
        &mut se,
        "INSERT INTO call_edges VALUES (11, 1, 'foo', 'direct', 'ast', NULL) \
         ON CONFLICT(caller_id, callee_name, kind, source) \
         DO UPDATE SET line = COALESCE(excluded.line, call_edges.line) RETURNING id, line",
    )
    .await;
    assert_eq!(r1, vec![vec![Value::Int(10), Value::Int(42)]]);
    let (_, r2) = q(
        &sh,
        &mut se,
        "INSERT INTO call_edges VALUES (12, 1, 'foo', 'direct', 'ast', 99) \
         ON CONFLICT(caller_id, callee_name, kind, source) \
         DO UPDATE SET line = COALESCE(excluded.line, call_edges.line) RETURNING id, line",
    )
    .await;
    assert_eq!(r2, vec![vec![Value::Int(10), Value::Int(99)]]);

    // 3) Partial unique index + DO UPDATE WHERE guard
    ok(&sh, &mut se, "CREATE TABLE repos (id INT PRIMARY KEY, owner TEXT, slug TEXT, archived INT, locked INT, note TEXT)").await;
    ok(
        &sh,
        &mut se,
        "CREATE UNIQUE INDEX uq_active_slug ON repos (owner, slug) WHERE archived = 0",
    )
    .await;
    ok(&sh, &mut se, "INSERT INTO repos VALUES (1, 'acme', 'rdb', 0, 0, 'v1'), (2, 'acme', 'locked', 0, 1, 'keep')").await;
    let (_, r3) = q(
        &sh,
        &mut se,
        "INSERT INTO repos VALUES (9, 'acme', 'rdb', 0, 0, 'v2'), (10, 'acme', 'locked', 0, 0, 'bad') \
         ON CONFLICT(owner, slug) DO UPDATE SET note = excluded.note WHERE repos.locked = 0 RETURNING id, note",
    )
    .await;
    assert_eq!(r3, vec![vec![Value::Int(1), s("v2")]]);
    assert_eq!(
        q(&sh, &mut se, "SELECT note FROM repos WHERE id = 2")
            .await
            .1,
        vec![vec![s("keep")]]
    );
    ok(
        &sh,
        &mut se,
        "INSERT INTO repos VALUES (3, 'acme', 'rdb', 1, 0, 'archived-copy')",
    )
    .await;
}

#[tokio::test]
async fn insert_or_ignore_and_replace_with_returning() {
    let sh = shared("32002");
    let mut se = SqlSession::default();
    ok(&sh, &mut se, "CREATE TABLE t (id INT PRIMARY KEY, v TEXT)").await;
    ok(&sh, &mut se, "INSERT INTO t VALUES (1, 'orig')").await;

    let (_, r1) = q(
        &sh,
        &mut se,
        "INSERT OR IGNORE INTO t VALUES (1, 'skip'), (2, 'two') RETURNING id, v",
    )
    .await;
    assert_eq!(r1, vec![vec![Value::Int(2), s("two")]]);

    let (_, r2) = q(
        &sh,
        &mut se,
        "INSERT OR REPLACE INTO t VALUES (1, 'rep') RETURNING id, v",
    )
    .await;
    assert_eq!(r2, vec![vec![Value::Int(1), s("rep")]]);

    let out = ok(
        &sh,
        &mut se,
        "INSERT IGNORE INTO t VALUES (1, 'skip'), (3, 'three')",
    )
    .await;
    assert_eq!(out, ExecOutcome::Affected(1));
}

#[tokio::test]
async fn update_delete_subquery_limit_and_returning() {
    let sh = shared("32003");
    let mut se = SqlSession::default();
    ok(&sh, &mut se, "CREATE TABLE tasks (id INT PRIMARY KEY, repo_id INT NOT NULL, status TEXT NOT NULL DEFAULT 'pending', claimed_at TEXT)").await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO tasks (id, repo_id) VALUES (1, 100), (2, 101), (3, 102)",
    )
    .await;

    // Exact code-grapher tasks::claim pattern with prepared placeholder LIMIT ?
    let sql = "UPDATE tasks SET status = 'running', claimed_at = datetime('now') \
               WHERE id IN (SELECT id FROM tasks WHERE status = 'pending' ORDER BY id LIMIT ?) \
               RETURNING id, repo_id, status, claimed_at";
    let mut parsed = parse_statement(sql).unwrap();
    assert_eq!(placeholder_count(&parsed), 1);
    bind_placeholders(&mut parsed, &[Value::Int(2)]).unwrap();
    let ExecOutcome::Rows {
        columns,
        rows: claimed,
    } = exec::execute(&sh, &mut se, parsed).await.unwrap()
    else {
        panic!("expected Rows");
    };
    let cols: Vec<String> = columns.into_iter().map(|c| c.name).collect();
    assert_eq!(cols, vec!["id", "repo_id", "status", "claimed_at"]);
    assert_eq!(claimed.len(), 2);
    assert_eq!(
        (&claimed[0][0], &claimed[0][2]),
        (&Value::Int(1), &s("running"))
    );
    assert!(is_utc_dt(&claimed[0][3]) && is_utc_dt(&claimed[1][3]));

    let (_, del) = q(
        &sh,
        &mut se,
        "DELETE FROM tasks WHERE id IN (SELECT id FROM tasks WHERE status = 'pending' ORDER BY id LIMIT 1) RETURNING id, status",
    )
    .await;
    assert_eq!(del, vec![vec![Value::Int(3), s("pending")]]);

    let (cols, none) = q(
        &sh,
        &mut se,
        "DELETE FROM tasks WHERE id = 9999 RETURNING id",
    )
    .await;
    assert_eq!(cols, vec!["id"]);
    assert!(none.is_empty());
}

#[tokio::test]
async fn defaults_and_alter_table_add_column_across_bitmap_boundary() {
    let sh = shared("32004");
    let mut se = SqlSession::default();
    ok(&sh, &mut se, "CREATE TABLE items (id INT PRIMARY KEY, status TEXT NOT NULL DEFAULT 'pending', retries INT NOT NULL DEFAULT 0, created_at TEXT NOT NULL DEFAULT (datetime('now')), note TEXT)").await;
    ok(&sh, &mut se, "INSERT INTO items (id) VALUES (1)").await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO items (id, status, note) VALUES (2, 'done', NULL)",
    )
    .await;

    let (_, rows) = q(
        &sh,
        &mut se,
        "SELECT id, status, retries, created_at, note FROM items ORDER BY id",
    )
    .await;
    assert_eq!(
        (&rows[0][1], &rows[0][2], &rows[0][4]),
        (&s("pending"), &Value::Int(0), &Value::Null)
    );
    assert!(is_utc_dt(&rows[0][3]));
    assert_eq!((&rows[1][1], &rows[1][4]), (&s("done"), &Value::Null));

    // Grow 5 -> 11 columns across the 8-column null-bitmap byte boundary.
    for ddl in [
        "ALTER TABLE items ADD COLUMN c6 TEXT NOT NULL DEFAULT 'd6'",
        "ALTER TABLE items ADD COLUMN c7 INT NOT NULL DEFAULT 7",
        "ALTER TABLE items ADD COLUMN c8 TEXT DEFAULT 'd8'",
        "ALTER TABLE items ADD COLUMN c9 INT NOT NULL DEFAULT 9",
        "ALTER TABLE items ADD COLUMN c10 INT NOT NULL DEFAULT 42",
        "ALTER TABLE items ADD COLUMN c11 TEXT NOT NULL DEFAULT (datetime('now'))",
        "ALTER TABLE items ADD COLUMN IF NOT EXISTS c6 TEXT DEFAULT 'ignored'",
    ] {
        ok(&sh, &mut se, ddl).await;
    }
    assert!(err(
        &sh,
        &mut se,
        "ALTER TABLE items ADD COLUMN bad TEXT NOT NULL"
    )
    .await
    .contains("NOT NULL"));
    assert!(err(
        &sh,
        &mut se,
        "ALTER TABLE items ADD COLUMN bad2 TEXT NOT NULL DEFAULT NULL"
    )
    .await
    .contains("NOT NULL"));

    ok(&sh, &mut se, "INSERT INTO items (id, c10) VALUES (3, 99)").await;
    let (_, all) = q(
        &sh,
        &mut se,
        "SELECT id, c6, c7, c9, c10, c11 FROM items ORDER BY id",
    )
    .await;
    assert_eq!(all.len(), 3);
    assert_eq!(
        (&all[0][1], &all[0][2], &all[0][3], &all[0][4]),
        (&s("d6"), &Value::Int(7), &Value::Int(9), &Value::Int(42))
    );
    assert!(is_utc_dt(&all[0][5]) && is_utc_dt(&all[2][5]));
    assert_eq!((&all[2][1], &all[2][4]), (&s("d6"), &Value::Int(99)));

    ok(&sh, &mut se, "UPDATE items SET c10 = 77 WHERE id = 1").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT id, c6, c10 FROM items WHERE id = 1")
            .await
            .1,
        vec![vec![Value::Int(1), s("d6"), Value::Int(77)]]
    );
}

#[tokio::test]
async fn on_conflict_transaction_rollback_and_commit() {
    let sh = shared("32005");
    let mut se = SqlSession::default();
    ok(
        &sh,
        &mut se,
        "CREATE TABLE acc (id INT PRIMARY KEY, bal INT)",
    )
    .await;
    ok(&sh, &mut se, "INSERT INTO acc VALUES (1, 100)").await;

    ok(&sh, &mut se, "BEGIN").await;
    let (_, r) = q(&sh, &mut se, "INSERT INTO acc VALUES (1, 50) ON CONFLICT(id) DO UPDATE SET bal = acc.bal + excluded.bal RETURNING id, bal").await;
    assert_eq!(r, vec![vec![Value::Int(1), Value::Int(150)]]);
    ok(&sh, &mut se, "ROLLBACK").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT bal FROM acc WHERE id = 1").await.1,
        vec![vec![Value::Int(100)]]
    );

    ok(&sh, &mut se, "BEGIN").await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO acc VALUES (1, 25) ON CONFLICT(id) DO UPDATE SET bal = acc.bal + excluded.bal",
    )
    .await;
    ok(&sh, &mut se, "COMMIT").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT bal FROM acc WHERE id = 1").await.1,
        vec![vec![Value::Int(125)]]
    );
}
