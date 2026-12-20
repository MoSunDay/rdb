//! 03-4 MySQL Wire full-protocol conformance suite via real TCP `mysql_async`
//! over 64KB `BufWriter` + `SinglePacketReader` (anti-UAF guard preserved).

use mysql_async::prelude::*;
use mysql_async::{Params, Value as MVal};

use crate::common::mysql::connect_root;
use crate::common::{spawn_node_mysql, wait_mysql_ready, wait_resp_ready};

#[tokio::test]
async fn mysql_wire_full_protocol_conformance_via_mysql_async() {
    let dir = std::env::temp_dir().join(format!("rdb-034-wire-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut node = spawn_node_mysql(&dir, 0, true, None);
    wait_resp_ready(&mut node, 15).await;
    wait_mysql_ready(&node, 15).await;
    let mut conn = connect_root(&node).await;

    // 1) COM_PING + COM_INIT_DB + Session vars + SET NAMES / autocommit
    conn.ping().await.unwrap();
    conn.query_drop("USE rdb").await.unwrap();
    let bad_db = conn.query_drop("USE no_such_db_034").await.unwrap_err();
    match bad_db {
        mysql_async::Error::Server(se) => assert_eq!(se.code, 1049),
        other => panic!("expected 1049 for unknown db, got {other:?}"),
    }
    conn.query_drop("SET NAMES utf8mb4").await.unwrap();
    conn.query_drop("SET autocommit = 1").await.unwrap();
    let vars: Vec<(String, String, String, String, i64, i64)> = conn
        .query("SELECT @@version, @@version_comment, @@transaction_isolation, @@session.tx_isolation, @@autocommit, @@max_allowed_packet")
        .await
        .unwrap();
    assert_eq!(vars[0].1, "rdb");
    assert_eq!(vars[0].4, 1);
    assert!(vars[0].5 >= 67_108_864);

    // 2) DDL + Prepared Statements (COM_STMT_PREPARE / EXECUTE / CLOSE) + >8 col NULL bitmap
    conn.query_drop(
        "CREATE TABLE wire_t (\
            id BIGINT PRIMARY KEY AUTO_INCREMENT, \
            c1 INT, c2 DOUBLE, c3 VARCHAR(64), c4 BLOB, \
            c5 INT, c6 INT, c7 INT, c8 INT, c9 INT)",
    )
    .await
    .unwrap();
    let stmt = conn
        .prep("INSERT INTO wire_t (c1, c2, c3, c4, c5, c6, c7, c8, c9) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .await
        .unwrap();
    conn.exec_drop(
        &stmt,
        Params::Positional(vec![
            MVal::Int(11),
            MVal::Double(2.5),
            MVal::Bytes(b"hello".to_vec()),
            MVal::Bytes(vec![0, 1, 2]),
            MVal::NULL,
            MVal::NULL,
            MVal::NULL,
            MVal::NULL,
            MVal::Int(99),
        ]),
    )
    .await
    .unwrap();
    conn.close(stmt).await.unwrap();

    // ROW_COUNT() right after DML returns affected rows; SELECT resets ROW_COUNT() to -1
    let rc: Vec<i64> = conn.query("SELECT ROW_COUNT()").await.unwrap();
    assert_eq!(rc, vec![1]);
    let lid: Vec<i64> = conn.query("SELECT LAST_INSERT_ID()").await.unwrap();
    assert_eq!(lid, vec![1]);
    let rc_after_sel: Vec<i64> = conn.query("SELECT ROW_COUNT()").await.unwrap();
    assert_eq!(rc_after_sel, vec![-1]);

    // Binary SELECT with all 10 columns verifies binary NULL bitmap across byte boundary (>8 cols)
    let sel = conn
        .prep("SELECT id, c1, c2, c3, c4, c5, c6, c7, c8, c9 FROM wire_t WHERE id = ?")
        .await
        .unwrap();
    type WireRow = (
        i64,
        i64,
        f64,
        String,
        Vec<u8>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        i64,
    );
    let got: Vec<WireRow> = conn.exec(&sel, (1i64,)).await.unwrap();
    assert_eq!(
        got,
        vec![(
            1,
            11,
            2.5,
            "hello".to_string(),
            vec![0, 1, 2],
            None,
            None,
            None,
            None,
            99
        )]
    );
    conn.close(sel).await.unwrap();

    // 3) Metadata introspection: SHOW DATABASES / TABLES / COLUMNS / FULL COLUMNS / INDEX / CREATE TABLE + information_schema
    assert!(!conn
        .query::<String, _>("SHOW DATABASES")
        .await
        .unwrap()
        .is_empty());
    assert!(conn
        .query::<String, _>("SHOW TABLES")
        .await
        .unwrap()
        .contains(&"wire_t".to_string()));
    let cols: Vec<mysql_async::Row> = conn.query("SHOW COLUMNS FROM wire_t").await.unwrap();
    assert_eq!(cols.len(), 10);
    assert_eq!(cols[0].columns_ref().len(), 6);
    let full_cols: Vec<mysql_async::Row> =
        conn.query("SHOW FULL COLUMNS FROM wire_t").await.unwrap();
    assert_eq!(full_cols.len(), 10);
    assert_eq!(full_cols[0].columns_ref().len(), 9);
    let idxs: Vec<mysql_async::Row> = conn.query("SHOW INDEX FROM wire_t").await.unwrap();
    assert!(!idxs.is_empty());
    let create_ddl: Vec<(String, String)> = conn.query("SHOW CREATE TABLE wire_t").await.unwrap();
    assert_eq!(create_ddl[0].0, "wire_t");
    assert!(create_ddl[0].1.contains("CREATE TABLE"));
    let is_tbls: Vec<(String, String)> = conn
        .query("SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.tables WHERE TABLE_NAME = 'wire_t'")
        .await
        .unwrap();
    assert_eq!(
        is_tbls,
        vec![("wire_t".to_string(), "BASE TABLE".to_string())]
    );
    let is_cols: Vec<(String, String)> = conn
        .query("SELECT COLUMN_NAME, COLUMN_KEY FROM information_schema.columns WHERE TABLE_NAME = 'wire_t' AND COLUMN_NAME = 'id'")
        .await
        .unwrap();
    assert_eq!(is_cols, vec![("id".to_string(), "PRI".to_string())]);

    // 4) Standard MySQL error codes over wire: 1054, 1062, 1146, 1451, 1452
    conn.query_drop("CREATE TABLE p (id INT PRIMARY KEY, code VARCHAR(32) UNIQUE)")
        .await
        .unwrap();
    conn.query_drop(
        "CREATE TABLE ch (id INT PRIMARY KEY, pid INT REFERENCES p(id) ON DELETE RESTRICT)",
    )
    .await
    .unwrap();
    conn.query_drop("INSERT INTO p VALUES (1, 'A')")
        .await
        .unwrap();
    conn.query_drop("INSERT INTO ch VALUES (10, 1)")
        .await
        .unwrap();
    for (sql, want_code) in [
        ("SELECT nope_col FROM p", 1054u16),
        ("INSERT INTO p VALUES (2, 'A')", 1062u16),
        ("SELECT * FROM missing_tbl", 1146u16),
        ("DELETE FROM p WHERE id = 1", 1451u16),
        ("INSERT INTO ch VALUES (11, 999)", 1452u16),
    ] {
        let e = conn.query_drop(sql).await.expect_err(sql);
        match e {
            mysql_async::Error::Server(se) => assert_eq!(se.code, want_code, "{sql}: got {se:?}"),
            other => panic!("expected server error {want_code} for {sql}, got {other:?}"),
        }
    }

    drop(conn);
    node.kill_now();
}
