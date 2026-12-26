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

#[tokio::test]
async fn t09_t12_shared_ast_cache_sync_modes_and_batched_fk_check() {
    let dir = std::env::temp_dir().join(format!(
        "rdb-t09-t12-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);

    // 1. Default strict FULL synchronous mode + shared AST cache across short connections
    let db = EmbeddedDb::open(&dir, EmbeddedOpts::default()).expect("open default FULL");
    let c0 = db.connect();
    let sync_row = c0
        .query_row("PRAGMA synchronous", &[])
        .await
        .expect("pragma sync");
    assert_eq!(sync_row.values.first(), Some(&EmbeddedValue::Integer(2)));

    c0.execute(
        "CREATE TABLE parents (id BIGINT PRIMARY KEY, name TEXT NOT NULL)",
        &[],
    )
    .await
    .unwrap();
    c0.execute(
        "CREATE TABLE children (id BIGINT PRIMARY KEY, pid BIGINT NOT NULL REFERENCES parents(id), score BIGINT NOT NULL CHECK (score >= 0))",
        &[],
    )
    .await
    .unwrap();
    c0.execute(
        "INSERT INTO parents (id, name) VALUES (1, 'p1'), (2, 'p2')",
        &[],
    )
    .await
    .unwrap();

    // T09: 20 fresh short-lived connections share the exact same AstCache entry
    let (h0, m0) =
        crate::sql::parse::ast_cache::cache_stats(crate::state::sql_ast_cache(&db.shared));
    for i in 0..20 {
        let short_conn = db.connect();
        let r = short_conn
            .query_row(
                "SELECT name FROM parents WHERE id = ?",
                &[EmbeddedValue::Integer((i % 2) + 1)],
            )
            .await
            .unwrap();
        assert!(!r.values.is_empty());
    }
    let (h1, m1) =
        crate::sql::parse::ast_cache::cache_stats(crate::state::sql_ast_cache(&db.shared));
    assert_eq!(
        m1 - m0,
        1,
        "short-lived connections must parse template once"
    );
    assert!(
        h1 - h0 >= 19,
        "short-lived connections must hit shared AST cache"
    );

    // T12: multi-row INSERT with batched FK & CHECK validation
    let mut vals = Vec::new();
    for i in 1..=64 {
        vals.push(format!("({i}, {}, {})", (i % 2) + 1, i * 10));
    }
    let bulk_sql = format!(
        "INSERT INTO children (id, pid, score) VALUES {}",
        vals.join(", ")
    );
    c0.execute(&bulk_sql, &[])
        .await
        .expect("valid bulk FK+CHECK");
    assert!(
        c0.execute(
            "INSERT INTO children (id, pid, score) VALUES (900, 1, 5), (901, 999, 5)",
            &[]
        )
        .await
        .is_err(),
        "missing parent FK in multi-row batch must fail"
    );
    assert!(
        c0.execute(
            "INSERT INTO children (id, pid, score) VALUES (902, 1, 5), (903, 1, -1)",
            &[]
        )
        .await
        .is_err(),
        "CHECK violation in multi-row batch must fail"
    );

    // T10: PRAGMA synchronous = NORMAL coalesces 8 concurrent writers safely
    let mut handles = Vec::new();
    for w in 0..8i64 {
        let db_c = db.clone();
        handles.push(tokio::spawn(async move {
            let conn = db_c.connect();
            conn.execute("PRAGMA synchronous = NORMAL", &[])
                .await
                .unwrap();
            for j in 0..5i64 {
                let id = 1000 + w * 100 + j;
                conn.execute(
                    "INSERT INTO children (id, pid, score) VALUES (?, 1, ?)",
                    &[EmbeddedValue::Integer(id), EmbeddedValue::Integer(j)],
                )
                .await
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    drop(c0);
    drop(db);

    // Reopen with SyncMode::Normal and verify 100% persistence of all 64 + 40 rows
    let db2 = EmbeddedDb::open(
        &dir,
        EmbeddedOpts {
            synchronous: crate::store::SyncMode::Normal,
            ..Default::default()
        },
    )
    .expect("reopen SyncMode::Normal");
    let c2 = db2.connect();
    let sync2 = c2.query_row("PRAGMA synchronous", &[]).await.unwrap();
    assert_eq!(sync2.values.first(), Some(&EmbeddedValue::Integer(1)));
    let cnt = c2
        .query_row("SELECT COUNT(*) FROM children", &[])
        .await
        .unwrap();
    assert_eq!(cnt.values.first(), Some(&EmbeddedValue::Integer(104)));
    drop(c2);
    drop(db2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sync_mode_normal_50_restart_persistence_stress() {
    let dir = std::env::temp_dir().join(format!(
        "rdb-normal-50-restart-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let opts = EmbeddedOpts {
        synchronous: crate::store::SyncMode::Normal,
        ..Default::default()
    };
    {
        let db = EmbeddedDb::open(&dir, opts.clone()).expect("init open");
        let c = db.connect();
        c.execute(
            "CREATE TABLE restarts (id BIGINT PRIMARY KEY, round BIGINT NOT NULL)",
            &[],
        )
        .await
        .unwrap();
    }
    for round in 1..=50i64 {
        let db = EmbeddedDb::open(&dir, opts.clone()).expect("reopen round");
        let c = db.connect();
        c.execute(
            "INSERT INTO restarts (id, round) VALUES (?, ?)",
            &[EmbeddedValue::Integer(round), EmbeddedValue::Integer(round)],
        )
        .await
        .unwrap();
        let cnt = c
            .query_row("SELECT COUNT(*) FROM restarts", &[])
            .await
            .unwrap();
        assert_eq!(cnt.values.first(), Some(&EmbeddedValue::Integer(round)));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn projected_scan_inside_explicit_read_tx_preserves_all_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = EmbeddedDb::open(dir.path().join("proj_tx.rdb"), EmbeddedOpts::default()).unwrap();
    let conn = db.connect();
    conn.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, writer INTEGER);
         CREATE TABLE other(k INTEGER PRIMARY KEY, v TEXT);
         INSERT INTO items(writer) VALUES (0), (1), (2), (3), (4);",
    )
    .await
    .unwrap();

    // Case 1: read-only BEGIN transaction selecting non-PK column only
    conn.execute("BEGIN", &[]).await.unwrap();
    let res = conn
        .query("SELECT COUNT(*), COUNT(DISTINCT writer) FROM items", &[])
        .await
        .unwrap();
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], EmbeddedValue::Integer(5));
    assert_eq!(res.rows[0][1], EmbeddedValue::Integer(5));
    // Case 2: txn has writes to another table only
    conn.execute("INSERT INTO other(k, v) VALUES (1, 'x')", &[])
        .await
        .unwrap();
    let res2 = conn
        .query("SELECT COUNT(*), COUNT(DISTINCT writer) FROM items", &[])
        .await
        .unwrap();
    assert_eq!(res2.rows[0][0], EmbeddedValue::Integer(5));
    assert_eq!(res2.rows[0][1], EmbeddedValue::Integer(5));
    // Case 3: txn also writes to items itself
    conn.execute("INSERT INTO items(writer) VALUES (5)", &[])
        .await
        .unwrap();
    let res3 = conn
        .query("SELECT COUNT(*), COUNT(DISTINCT writer) FROM items", &[])
        .await
        .unwrap();
    assert_eq!(res3.rows[0][0], EmbeddedValue::Integer(6));
    assert_eq!(res3.rows[0][1], EmbeddedValue::Integer(6));
    conn.execute("COMMIT", &[]).await.unwrap();
}

#[tokio::test]
async fn insert_stream_preserves_hwm_query_only_changes_and_point_int_update_guards() {
    let dir = tempfile::tempdir().unwrap();
    let db = EmbeddedDb::open(dir.path().join("stream_18_1.rdb"), EmbeddedOpts::default()).unwrap();
    let conn = db.connect();
    conn.execute_batch(
        "CREATE TABLE items(id INT PRIMARY KEY, v INT, name TEXT);
         CREATE INDEX idx_items_name ON items(name);",
    )
    .await
    .unwrap();

    // 1. Multi-row literal INSERT >= 64 bytes whose 2nd row has a type mismatch ('oops' for INT):
    //    must fall back cleanly WITHOUT poisoning monotone_pk_hwm to 12.
    let bad = conn
        .execute(
            "INSERT INTO items VALUES (10, 1, 'alpha_long_row'), (11, 'oops', 'beta_long_row'), (12, 3, 'gamma_long_row')",
            &[],
        )
        .await;
    assert!(bad.is_err(), "type-mismatched bulk INSERT must error");

    // 2. Insert PK 10 normally, then attempt bulk INSERT starting at PK 10:
    //    duplicate PK MUST still be rejected (proving HWM was not poisoned).
    conn.execute("INSERT INTO items VALUES (10, 1, 'row10')", &[])
        .await
        .unwrap();
    let dup = conn
        .execute(
            "INSERT INTO items VALUES (10, 2, 'dup_long_row_10'), (11, 2, 'ok_long_row_11'), (12, 3, 'ok_long_row_12')",
            &[],
        )
        .await;
    assert!(dup.is_err(), "duplicate PK 10 must be rejected after fallback");

    // 3. Valid streaming bulk INSERT under PRAGMA synchronous = FULL (ELR path)
    //    must update CHANGES() and TOTAL_CHANGES().
    conn.execute("PRAGMA synchronous = FULL", &[]).await.unwrap();
    let n = conn
        .execute(
            "INSERT INTO items VALUES (100, 10, 'r100_stream'), (101, 20, 'r101_stream'), (102, 30, 'r102_stream'), (103, 40, 'r103_stream')",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(n, 4);
    let ch = conn.query("SELECT CHANGES(), TOTAL_CHANGES()", &[]).await.unwrap();
    assert_eq!(ch.rows[0][0], EmbeddedValue::Integer(4));
    assert_eq!(ch.rows[0][1], EmbeddedValue::Integer(5));
    // Nested CHANGES() expression must also preserve last_row_count.
    let ch2 = conn.query("SELECT CHANGES() + 0", &[]).await.unwrap();
    assert_eq!(ch2.rows[0][0], EmbeddedValue::Integer(4));
    let ch3 = conn.query("SELECT CHANGES()", &[]).await.unwrap();
    assert_eq!(ch3.rows[0][0], EmbeddedValue::Integer(4));

    // 4. PRAGMA query_only = ON must reject both streaming bulk INSERT and fast point UPDATE.
    conn.execute("PRAGMA query_only = ON", &[]).await.unwrap();
    let ro_ins = conn
        .execute(
            "INSERT INTO items VALUES (200, 1, 'ro_row_200'), (201, 2, 'ro_row_201'), (202, 3, 'ro_row_202')",
            &[],
        )
        .await;
    assert!(ro_ins.is_err(), "query_only must block streaming bulk INSERT");
    let ro_upd = conn
        .execute("UPDATE items SET v = v + 1 WHERE id = 100", &[])
        .await;
    assert!(ro_upd.is_err(), "query_only must block fast point UPDATE");
    let cnt = conn.query("SELECT COUNT(*) FROM items", &[]).await.unwrap();
    assert_eq!(cnt.rows[0][0], EmbeddedValue::Integer(5));

    // 5. Disable query_only: fast point UPDATE + strict_pk no-op count + i64 overflow fallback.
    conn.execute("PRAGMA query_only = OFF", &[]).await.unwrap();
    assert_eq!(
        conn.execute("UPDATE items SET v = v + 5 WHERE id = 100", &[])
            .await
            .unwrap(),
        1
    );
    let v100 = conn.query("SELECT v FROM items WHERE id = 100", &[]).await.unwrap();
    assert_eq!(v100.rows[0][0], EmbeddedValue::Integer(15));
    // No-op UPDATE on strict_pk embedded session still reports 1 matched row.
    assert_eq!(
        conn.execute("UPDATE items SET v = 15 WHERE id = 100", &[])
            .await
            .unwrap(),
        1
    );
    // Overflow fallback: v = i64::MAX then v + 1 must not panic.
    conn.execute("UPDATE items SET v = 9223372036854775807 WHERE id = 101", &[])
        .await
        .unwrap();
    let _ = conn.execute("UPDATE items SET v = v + 1 WHERE id = 101", &[]).await;
}
