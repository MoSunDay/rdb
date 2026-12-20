//! Unit tests for `rdb::embedded`: durability across reopen, 16-connection
//! concurrent parallel MVCC transactions, secondary reader catch-up, read-only
//! enforcement, `hot_backup_to`, and RAII MVCC watermark cleanup.

use super::*;

#[tokio::test]
async fn embedded_open_reopen_reader_backup_and_concurrent_mvcc() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("main_db");
    let bk_path = dir.path().join("backup_db");

    {
        let db = EmbeddedDb::open(&db_path, EmbeddedOpts::default()).expect("open");
        let conn = db.connect();
        conn.execute_batch(
            "CREATE TABLE kv (id BIGINT AUTO_INCREMENT PRIMARY KEY, k TEXT NOT NULL, v BLOB);
             CREATE UNIQUE INDEX uq_k ON kv (k);",
        )
        .await
        .expect("ddl");
        let n = conn
            .execute(
                "INSERT INTO kv (k, v) VALUES (?, ?)",
                &[
                    EmbeddedValue::Text("seed".into()),
                    EmbeddedValue::Blob(vec![1, 2, 3]),
                ],
            )
            .await
            .expect("insert");
        assert_eq!(n, 1);
        assert_eq!(conn.changes(), 1);
        assert!(conn.last_insert_rowid() >= 1);

        // Concurrent 16 connections running independent parallel MVCC transactions!
        let mut handles = Vec::new();
        for worker in 0..16i64 {
            let db_c = db.clone();
            handles.push(tokio::spawn(async move {
                let c = db_c.connect();
                let tx = c.transaction(TxBehavior::Concurrent).await.expect("begin");
                tx.execute(
                    "INSERT INTO kv (id, k, v) VALUES ($1, $2, $3)",
                    &[
                        EmbeddedValue::Integer(100 + worker),
                        EmbeddedValue::Text(format!("w-{worker}")),
                        EmbeddedValue::Blob(vec![worker as u8]),
                    ],
                )
                .await
                .expect("tx insert");
                tx.commit().await.expect("commit");
            }));
        }
        for h in handles {
            h.await.expect("join");
        }

        // Live secondary reader coexists with primary writer and catches up.
        let reader = EmbeddedDb::open_reader(&db_path).expect("open_reader");
        let rconn = reader.connect();
        let row = rconn
            .query_row("SELECT count(*) FROM kv", &[])
            .await
            .expect("reader count");
        assert_eq!(row.values[0], EmbeddedValue::Integer(17));
        // Secondary reader refuses writes.
        let ro_err = rconn
            .execute("INSERT INTO kv (id, k) VALUES (999, 'bad')", &[])
            .await
            .unwrap_err();
        assert!(matches!(ro_err, EmbeddedError::ReadOnly(_)));

        // Uncommitted transaction dropped without commit releases MVCC watermark.
        let floor_before = db.shared.sql_ts.now();
        {
            let c = db.connect();
            let tx = c.transaction(TxBehavior::Deferred).await.expect("begin");
            tx.execute(
                "INSERT INTO kv (id, k) VALUES (?, ?)",
                &[
                    EmbeddedValue::Integer(500),
                    EmbeddedValue::Text("abandoned".into()),
                ],
            )
            .await
            .expect("staged");
            // Drop tx without commit -> auto-rollback!
        }
        assert!(db.shared.sql_ts.watermark() >= floor_before);
        let row_500 = conn
            .query_row("SELECT count(*) FROM kv WHERE id = 500", &[])
            .await
            .expect("check 500");
        assert_eq!(row_500.values[0], EmbeddedValue::Integer(0));

        // Online hot backup checkpoint while live.
        let summary = db.hot_backup_to(&bk_path).expect("hot_backup_to");
        assert!(summary.file_count >= 1);
    }

    // Reopen primary AND open backup: both recover durable catalog + all 17 rows.
    for path in [&db_path, &bk_path] {
        let reopened = EmbeddedDb::open(path, EmbeddedOpts::default()).expect("reopen");
        let c = reopened.connect();
        let row = c
            .query_row("SELECT count(*) FROM kv", &[])
            .await
            .expect("reopened count");
        assert_eq!(row.values[0], EmbeddedValue::Integer(17));
    }
}
