//! 03-3 E2E (Part 2): PRAGMA suite, `sqlite_master`/`sqlite_schema`/`sqlite_sequence`
//! monotonic AUTOINCREMENT high-water mark, `BEGIN CONCURRENT`, and `VACUUM INTO`
//! online checkpoint + path-traversal / active-store security redlines.

use std::sync::{Arc, RwLock};

use rdb::sql::exec::{self, ExecOutcome, SqlSession};
use rdb::sql::parse::{bind_placeholders, parse_statement, placeholder_count};
use rdb::sql::storage::catalog;
use rdb::sql::storage::schema::Value;
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, monitor, state, store, topology};

fn shared(tag: &str) -> state::Shared {
    let dir = std::env::temp_dir().join(format!("rdb-033-pv-{}-{tag}", std::process::id()));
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

async fn q(sh: &state::Shared, s: &mut SqlSession, sql: &str) -> Vec<Vec<Value>> {
    match ok(sh, s, sql).await {
        ExecOutcome::Rows { rows, .. } => rows,
        other => panic!("expected Rows for {sql}, got {other:?}"),
    }
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

#[tokio::test]
async fn pragma_sqlite_master_sqlite_sequence_and_begin_concurrent() {
    let sh = shared("33004");
    let mut se = SqlSession::default();
    ok(&sh, &mut se, "PRAGMA journal_mode = WAL").await;
    ok(&sh, &mut se, "PRAGMA synchronous = NORMAL").await;
    ok(&sh, &mut se, "PRAGMA foreign_keys = ON").await;
    ok(&sh, &mut se, "PRAGMA busy_timeout = 3000").await;
    ok(&sh, &mut se, "PRAGMA user_version = 7").await;
    assert_eq!(
        q(&sh, &mut se, "PRAGMA foreign_keys").await,
        vec![vec![Value::Int(1)]]
    );
    assert_eq!(
        q(&sh, &mut se, "PRAGMA busy_timeout").await,
        vec![vec![Value::Int(3000)]]
    );

    let mut se2 = SqlSession::default();
    assert_eq!(
        q(&sh, &mut se2, "PRAGMA user_version").await,
        vec![vec![Value::Int(7)]]
    );
    assert_eq!(
        q(&sh, &mut se, "PRAGMA wal_checkpoint(TRUNCATE)").await,
        vec![vec![Value::Int(0), Value::Int(0), Value::Int(0)]],
    );

    ok(&sh, &mut se, "CREATE TABLE docs (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL DEFAULT 'hi')").await;
    ok(
        &sh,
        &mut se,
        "CREATE UNIQUE INDEX idx_docs_title ON docs (title)",
    )
    .await;
    assert_eq!(q(&sh, &mut se, "PRAGMA table_info(docs)").await.len(), 2);
    assert_eq!(
        q(&sh, &mut se, "PRAGMA index_list(docs)").await[0][1],
        s("idx_docs_title")
    );
    assert_eq!(
        q(&sh, &mut se, "PRAGMA index_info(idx_docs_title)").await[0][2],
        s("title")
    );
    assert!(q(&sh, &mut se, "PRAGMA foreign_key_list(docs)")
        .await
        .is_empty());
    assert_eq!(
        q(&sh, &mut se, "PRAGMA integrity_check").await,
        vec![vec![s("ok")]]
    );

    let meta = q(
        &sh,
        &mut se,
        "SELECT type, name FROM sqlite_master WHERE tbl_name = 'docs' ORDER BY type",
    )
    .await;
    assert_eq!(
        meta,
        vec![
            vec![s("index"), s("idx_docs_title")],
            vec![s("table"), s("docs")]
        ]
    );
    assert!(!q(
        &sh,
        &mut se,
        "SELECT name FROM sqlite_schema WHERE type = 'table'"
    )
    .await
    .is_empty());

    ok(&sh, &mut se, "INSERT INTO docs (title) VALUES ('a'), ('b')").await;
    assert_eq!(
        q(
            &sh,
            &mut se,
            "SELECT name, seq FROM sqlite_sequence WHERE name = 'docs'"
        )
        .await,
        vec![vec![s("docs"), Value::Int(2)]],
    );
    ok(&sh, &mut se, "DELETE FROM docs").await;
    assert_eq!(
        q(
            &sh,
            &mut se,
            "SELECT seq FROM sqlite_sequence WHERE name = 'docs'"
        )
        .await,
        vec![vec![Value::Int(2)]]
    );
    ok(&sh, &mut se, "INSERT INTO docs (title) VALUES ('c')").await;
    let Value::Int(next_id) = q(&sh, &mut se, "SELECT id FROM docs WHERE title = 'c'").await[0][0]
    else {
        panic!("id");
    };
    assert!(next_id > 2);

    for begin_sql in [
        "BEGIN DEFERRED",
        "BEGIN IMMEDIATE",
        "BEGIN EXCLUSIVE",
        "BEGIN CONCURRENT",
    ] {
        ok(&sh, &mut se, begin_sql).await;
        ok(&sh, &mut se, "ROLLBACK").await;
    }
    ok(&sh, &mut se, "BEGIN CONCURRENT").await;
    ok(&sh, &mut se, "INSERT INTO docs (title) VALUES ('tx')").await;
    ok(&sh, &mut se, "COMMIT").await;
    assert_eq!(
        q(&sh, &mut se, "SELECT COUNT(*) FROM docs").await,
        vec![vec![Value::Int(2)]]
    );
}

#[tokio::test]
async fn vacuum_into_hot_backup_and_security_guards() {
    let sh = shared("33005");
    let mut se = SqlSession::default();
    ok(&sh, &mut se, "CREATE TABLE kv (id INT PRIMARY KEY, v TEXT)").await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO kv VALUES (1, 'snap-ok'), (2, 'snap-2')",
    )
    .await;

    assert!(err(&sh, &mut se, "VACUUM INTO '../escape-snap'")
        .await
        .contains("traversal"));
    assert!(err(&sh, &mut se, "VACUUM INTO ''")
        .await
        .contains("non-empty"));
    assert!(err(
        &sh,
        &mut se,
        &format!("VACUUM INTO '{}'", sh.conf.store_path)
    )
    .await
    .contains("exists"));
    assert!(err(
        &sh,
        &mut se,
        &format!("VACUUM INTO '{}/sub-inside'", sh.conf.store_path)
    )
    .await
    .contains("active store"));

    let dest = std::env::temp_dir().join(format!("rdb-033-vacuum-snap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    let mut stmt = parse_statement("VACUUM INTO ?1").unwrap();
    assert_eq!(placeholder_count(&stmt), 1);
    bind_placeholders(&mut stmt, &[s(dest.to_str().unwrap())]).unwrap();
    exec::execute(&sh, &mut se, stmt).await.unwrap();
    assert!(dest.exists());
    assert!(
        err(&sh, &mut se, &format!("VACUUM INTO '{}'", dest.display()))
            .await
            .contains("already exists")
    );

    let reopened = store::open(dest.to_str().unwrap()).expect("reopen checkpoint");
    let schema = catalog::lookup(&sh, "kv").unwrap().unwrap();
    let rows = rdb::sql::exec::scan::visible_rows(&reopened, &schema, u64::MAX).unwrap();
    assert_eq!(rows.len(), 2);
    let _ = std::fs::remove_dir_all(&dest);
}
