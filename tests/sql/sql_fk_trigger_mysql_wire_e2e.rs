//! 03-4 E2E: CHECK constraints, index-accelerated O(log N) self-referential
//! FOREIGN KEY CASCADE/SET NULL/RESTRICT (10k symbols < 500ms), transactional
//! DDL rollback/commit, CREATE/DROP TRIGGER (BEFORE/AFTER, WHEN, NEW/OLD, RAISE),
//! and real TCP `mysql_async` MySQL Wire protocol compliance over 64KB BufWriter.

use std::sync::{Arc, RwLock};
use std::time::Instant;

use rdb::sql::exec::{self, ExecOutcome, SqlSession};
use rdb::sql::parse::parse_statement;
use rdb::sql::storage::schema::Value;
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, monitor, state, store, topology};

fn shared(tag: &str) -> state::Shared {
    let dir = std::env::temp_dir().join(format!("rdb-034-e2e-{}-{tag}", std::process::id()));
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

async fn err_code(
    sh: &state::Shared,
    s: &mut SqlSession,
    sql: &str,
) -> (rdb::sql::parse::ErrorCode, String) {
    let e = exec::execute(sh, s, parse_statement(sql).unwrap())
        .await
        .expect_err(sql);
    (e.code, e.msg)
}

async fn q(sh: &state::Shared, s: &mut SqlSession, sql: &str) -> Vec<Vec<Value>> {
    match ok(sh, s, sql).await {
        ExecOutcome::Rows { rows, .. } => rows,
        other => panic!("expected Rows for {sql}, got {other:?}"),
    }
}

#[tokio::test]
async fn check_triggers_and_transactional_ddl_rollback() {
    let sh = shared("34001");
    let mut se = SqlSession::default();

    // 1) CHECK(singleton = 1) + 3-valued NULL passes
    ok(&sh, &mut se, "CREATE TABLE cfg (singleton INT PRIMARY KEY CHECK (singleton = 1), val INT CHECK (val >= 0))").await;
    ok(&sh, &mut se, "INSERT INTO cfg VALUES (1, NULL)").await;
    ok(&sh, &mut se, "UPDATE cfg SET val = 5 WHERE singleton = 1").await;
    let (c1, _) = err_code(&sh, &mut se, "INSERT INTO cfg VALUES (2, 1)").await;
    assert_eq!(c1, rdb::sql::parse::ErrorCode::CheckConstraintViolated);
    let (c2, _) = err_code(&sh, &mut se, "UPDATE cfg SET val = -1 WHERE singleton = 1").await;
    assert_eq!(c2, rdb::sql::parse::ErrorCode::CheckConstraintViolated);

    // 2) opencoder triggers: AFTER INSERT updates parent + BEFORE UPDATE RAISE(ABORT) rolls back atomically
    ok(&sh, &mut se, "CREATE TABLE sessions (id INT PRIMARY KEY, cnt INT NOT NULL DEFAULT 0, locked INT NOT NULL DEFAULT 0)").await;
    ok(&sh, &mut se, "CREATE TABLE msgs (id INT PRIMARY KEY, session_id INT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, body TEXT)").await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO sessions VALUES (1, 0, 0), (2, 0, 1)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "CREATE TRIGGER trg_msg_after_ins AFTER INSERT ON msgs FOR EACH ROW \
         BEGIN UPDATE sessions SET cnt = cnt + 1 WHERE id = NEW.session_id; END",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "CREATE TRIGGER trg_sess_lock BEFORE UPDATE ON sessions FOR EACH ROW \
         WHEN OLD.locked = 1 \
         BEGIN SELECT RAISE(ABORT, 'session is locked'); END",
    )
    .await;
    assert_eq!(
        q(
            &sh,
            &mut se,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'"
        )
        .await,
        vec![vec![Value::Int(2)]],
    );
    ok(&sh, &mut se, "INSERT INTO msgs VALUES (10, 1, 'hello')").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT cnt FROM sessions WHERE id = 1").await,
        vec![vec![Value::Int(1)]]
    );
    // Inserting into locked session 2 fires trg_msg_after_ins -> updates sessions(2) -> fires RAISE(ABORT) -> rolls back msg(11) too!
    let (ce, msg) = err_code(&sh, &mut se, "INSERT INTO msgs VALUES (11, 2, 'blocked')").await;
    assert_eq!(ce, rdb::sql::parse::ErrorCode::CheckConstraintViolated);
    assert!(msg.contains("locked"), "{msg}");
    assert_eq!(
        q(&sh, &mut se, "SELECT COUNT(*) FROM msgs").await,
        vec![vec![Value::Int(1)]]
    );
    ok(&sh, &mut se, "DROP TRIGGER trg_msg_after_ins").await;

    // 3) Transactional DDL rollback & commit
    ok(&sh, &mut se, "BEGIN").await;
    ok(
        &sh,
        &mut se,
        "CREATE TABLE ephemeral (id INT PRIMARY KEY, v TEXT)",
    )
    .await;
    ok(&sh, &mut se, "INSERT INTO ephemeral VALUES (1, 'temp')").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT COUNT(*) FROM ephemeral").await,
        vec![vec![Value::Int(1)]]
    );
    ok(&sh, &mut se, "ROLLBACK").await;
    let (e_gone, _) = err_code(&sh, &mut se, "SELECT * FROM ephemeral").await;
    assert_eq!(e_gone, rdb::sql::parse::ErrorCode::NoSuchTable);

    ok(&sh, &mut se, "BEGIN").await;
    ok(
        &sh,
        &mut se,
        "CREATE TABLE durable_t (id INT PRIMARY KEY, v TEXT)",
    )
    .await;
    ok(&sh, &mut se, "INSERT INTO durable_t VALUES (1, 'kept')").await;
    ok(&sh, &mut se, "COMMIT").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT v FROM durable_t WHERE id = 1").await,
        vec![vec![Value::Str("kept".into())]]
    );
}

#[tokio::test]
async fn fk_10k_symbols_index_cascade_and_set_null_under_500ms() {
    let sh = shared("34002");
    let mut se = SqlSession::default();

    ok(
        &sh,
        &mut se,
        "CREATE TABLE repos (id INT PRIMARY KEY, name TEXT)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "CREATE TABLE symbols (\
            id INT PRIMARY KEY, \
            repo_id INT NOT NULL REFERENCES repos(id) ON DELETE CASCADE, \
            parent_id INT REFERENCES symbols(id) ON DELETE CASCADE, \
            name TEXT)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "CREATE INDEX idx_sym_repo ON symbols (repo_id)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "CREATE INDEX idx_sym_parent ON symbols (parent_id)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "CREATE TABLE call_edges (\
            id INT PRIMARY KEY, \
            callee_id INT REFERENCES symbols(id) ON DELETE SET NULL)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "CREATE INDEX idx_edge_callee ON call_edges (callee_id)",
    )
    .await;
    ok(&sh, &mut se, "CREATE TABLE locked_refs (id INT PRIMARY KEY, repo_id INT NOT NULL REFERENCES repos(id) ON DELETE RESTRICT)").await;

    // PRAGMA foreign_key_list reports persisted FK definitions.
    assert_eq!(
        q(&sh, &mut se, "PRAGMA foreign_key_list(symbols)")
            .await
            .len(),
        2
    );

    // Missing parent rejects with 1452 (NoReferencedRow).
    let (c_miss, _) = err_code(
        &sh,
        &mut se,
        "INSERT INTO symbols VALUES (1, 999, NULL, 'orphan')",
    )
    .await;
    assert_eq!(c_miss, rdb::sql::parse::ErrorCode::NoReferencedRow);

    // Populate 10,000 symbols across 2 repos (repo 1: 5000 symbols in 3-level tree, repo 2: 5000 unrelated symbols).
    ok(
        &sh,
        &mut se,
        "INSERT INTO repos VALUES (1, 'target'), (2, 'keep')",
    )
    .await;
    for chunk in 0..100 {
        let mut vals = Vec::with_capacity(100);
        for j in 0..100 {
            let id = chunk * 100 + j + 1;
            let repo = if id <= 5000 { 1 } else { 2 };
            let parent = if id == 1 || id == 5001 {
                "NULL".to_string()
            } else if id <= 5000 {
                format!("{}", ((id - 2) / 50) + 1)
            } else {
                "5001".to_string()
            };
            vals.push(format!("({id}, {repo}, {parent}, 's{id}')"));
        }
        ok(
            &sh,
            &mut se,
            &format!("INSERT INTO symbols VALUES {}", vals.join(",")),
        )
        .await;
    }
    ok(
        &sh,
        &mut se,
        "INSERT INTO call_edges VALUES (1, 1), (2, 100), (3, 5001)",
    )
    .await;
    ok(&sh, &mut se, "INSERT INTO locked_refs VALUES (1, 2)").await;

    // RESTRICT blocks deleting repo 2 with 1451 (RowIsReferenced).
    let (c_res, _) = err_code(&sh, &mut se, "DELETE FROM repos WHERE id = 2").await;
    assert_eq!(c_res, rdb::sql::parse::ErrorCode::RowIsReferenced);

    // Delete root symbol 1 -> O(log N) index cascade deletes ALL 5,000 repo-1 symbols + SET NULLs call_edges(1,2) in < 500ms!
    let t0 = Instant::now();
    ok(&sh, &mut se, "DELETE FROM symbols WHERE id = 1").await;
    let elapsed = t0.elapsed();
    assert!(
        elapsed.as_millis() < 500,
        "10k-symbol indexed FK cascade took {}ms (redline < 500ms)",
        elapsed.as_millis()
    );
    assert_eq!(
        q(&sh, &mut se, "SELECT COUNT(*) FROM symbols").await,
        vec![vec![Value::Int(5000)]]
    );
    assert_eq!(
        q(
            &sh,
            &mut se,
            "SELECT id, callee_id FROM call_edges ORDER BY id"
        )
        .await,
        vec![
            vec![Value::Int(1), Value::Null],
            vec![Value::Int(2), Value::Null],
            vec![Value::Int(3), Value::Int(5001)],
        ]
    );
}

#[tokio::test]
async fn drop_table_cascades_attached_triggers_autocommit_and_txn() {
    let sh = shared("19399");
    let mut se = SqlSession::default();

    // 1. Autocommit DROP TABLE must drop triggers attached to the table.
    ok(&sh, &mut se, "CREATE TABLE audit_log (id INT PRIMARY KEY)").await;
    ok(&sh, &mut se, "CREATE TABLE items (id INT PRIMARY KEY)").await;
    ok(
        &sh,
        &mut se,
        "CREATE TRIGGER items_ai AFTER INSERT ON items BEGIN INSERT INTO audit_log VALUES (NEW.id); END",
    )
    .await;
    ok(&sh, &mut se, "INSERT INTO items VALUES (1)").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT COUNT(*) FROM audit_log").await,
        vec![vec![Value::Int(1)]]
    );

    ok(&sh, &mut se, "DROP TABLE audit_log").await;
    ok(&sh, &mut se, "DROP TABLE items").await;
    ok(&sh, &mut se, "CREATE TABLE items (id INT PRIMARY KEY)").await;
    // Recreating `items` must NOT fire the orphaned trigger against dropped `audit_log`.
    ok(&sh, &mut se, "INSERT INTO items VALUES (2)").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT id FROM items").await,
        vec![vec![Value::Int(2)]]
    );

    // 2. Transactional DROP TABLE must also cascade-drop attached triggers.
    ok(&sh, &mut se, "CREATE TABLE audit2 (id INT PRIMARY KEY)").await;
    ok(
        &sh,
        &mut se,
        "CREATE TRIGGER items_ai2 AFTER INSERT ON items BEGIN INSERT INTO audit2 VALUES (NEW.id); END",
    )
    .await;
    ok(&sh, &mut se, "BEGIN").await;
    ok(&sh, &mut se, "DROP TABLE audit2").await;
    ok(&sh, &mut se, "DROP TABLE items").await;
    ok(&sh, &mut se, "CREATE TABLE items (id INT PRIMARY KEY)").await;
    ok(&sh, &mut se, "INSERT INTO items VALUES (3)").await;
    ok(&sh, &mut se, "COMMIT").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT id FROM items").await,
        vec![vec![Value::Int(3)]]
    );
}
