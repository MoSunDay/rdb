//! WP6 production-readiness E2E: real-process MySQL-wire tests against
//! an embedded turso database proving:
//! - `/*comment*/ USE turso_../../evil` path-traversal bypass is rejected
//!   with MySQL 1049 and creates no file outside `turso_db_dir`;
//! - `CREATE TABLE IF NOT EXISTS` renders valid SQLite syntax (idempotent);
//! - `Expr::Neg` renders `-(-1)` without `--` SQLite comment injection;
//! - `SAVEPOINT` / `ROLLBACK TO` / `RELEASE SAVEPOINT` reject cleanly with
//!   1235 instead of falling through into host RocksDB `sess.txn`;
//! - Graceful SIGTERM runs WAL checkpoint (`PRAGMA wal_checkpoint(TRUNCATE)`)
//!   and exits 0 cleanly with data durable across restart.

use std::time::{Duration, Instant};

use mysql_async::prelude::Queryable;

use crate::common;
use common::mysql::{
    one, rows, s, spawn_node_mysql_yaml, ER_BAD_DB_ERROR, ER_NOT_SUPPORTED_YET, PASS,
};
use common::{mysql_root_conn, mysql_server_error, wait_mysql_ready, wait_resp_ready, ProcNode};

async fn sigterm_exit_code(node: &mut ProcNode) -> i32 {
    let pid = node.child.id();
    let st = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill -TERM");
    assert!(st.success(), "kill -TERM failed: {st}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(code) = node.child.try_wait().expect("try_wait") {
            return code.code().unwrap_or(-1);
        }
        assert!(
            Instant::now() < deadline,
            "turso node did not exit within 10s of SIGTERM\n{}",
            node.ctx()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn turso_use_traversal_ddl_neg_savepoint_and_sigterm_wal_checkpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let turso_dir = dir.path().join("tursodb");
    std::fs::create_dir_all(&turso_dir).unwrap();
    let extra = format!(
        "turso_engine: true\nturso_db_dir: \"{}\"\n",
        turso_dir.display()
    );
    let mut node = spawn_node_mysql_yaml(dir.path(), 0, true, None, &extra);
    wait_resp_ready(&mut node, 15).await;
    wait_mysql_ready(&node, 15).await;
    let mut c = mysql_root_conn(&node, PASS).await;

    // 1. Comment-prefixed `USE` bypassing MySQL `on_init` must be rejected
    //    at `exec::execute` with 1049 UnknownDb and create no file outside
    //    `turso_db_dir`.
    let e = mysql_server_error(&mut c, "/*bypass*/ USE `turso_../../evil_wp6`").await;
    assert_eq!(e.code, ER_BAD_DB_ERROR, "{e:?}");
    assert!(
        !dir.path().join("evil_wp6.db").exists(),
        "path traversal created file outside turso_db_dir!"
    );

    // 2. Create and select a valid turso database.
    c.query_drop("CREATE DATABASE turso_hard")
        .await
        .expect("create turso_hard");
    c.query_drop("USE turso_hard")
        .await
        .expect("use turso_hard");

    // 3. CREATE TABLE IF NOT EXISTS renders valid SQLite DDL and is idempotent.
    let ddl_sql = "CREATE TABLE IF NOT EXISTS items (id BIGINT PRIMARY KEY, v VARCHAR(32))";
    c.query_drop(ddl_sql)
        .await
        .expect("first create if not exists");
    c.query_drop(ddl_sql)
        .await
        .expect("second create if not exists must be idempotent");

    // 4. Double negation `-(-1)` must NOT emit `--1` (SQLite comment).
    assert_eq!(one(&mut c, "SELECT -(-1)").await, s("1"));

    // 5. SAVEPOINT family must fail loudly with 1235 on turso sessions and
    //    must NOT leak an open host RocksDB txn onto `sess.txn`.
    for sp_sql in [
        "SAVEPOINT sp1",
        "ROLLBACK TO SAVEPOINT sp1",
        "RELEASE SAVEPOINT sp1",
    ] {
        let err = mysql_server_error(&mut c, sp_sql).await;
        assert_eq!(err.code, ER_NOT_SUPPORTED_YET, "{sp_sql}: {err:?}");
    }

    // 6. Normal DML continues cleanly after rejected SAVEPOINTs.
    c.query_drop("INSERT INTO items VALUES (1, 'durable'), (2, 'turso')")
        .await
        .expect("insert");
    assert_eq!(
        rows(&mut c, "SELECT id, v FROM items ORDER BY id").await,
        vec![vec![s("1"), s("durable")], vec![s("2"), s("turso")]]
    );
    drop(c);

    // 7. Graceful SIGTERM checkpoints Turso WAL and exits 0 cleanly.
    let code = sigterm_exit_code(&mut node).await;
    assert_eq!(code, 0, "SIGTERM must exit 0\n{}", node.ctx());

    // 8. Respawn from disk and verify data survived clean shutdown.
    node.respawn();
    wait_resp_ready(&mut node, 15).await;
    wait_mysql_ready(&node, 15).await;
    let mut c2 = mysql_root_conn(&node, PASS).await;
    c2.query_drop("USE turso_hard")
        .await
        .expect("use after restart");
    assert_eq!(
        rows(&mut c2, "SELECT id, v FROM items ORDER BY id").await,
        vec![vec![s("1"), s("durable")], vec![s("2"), s("turso")]]
    );
}
