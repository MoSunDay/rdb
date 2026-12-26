//! Unit & correctness tests for Index-Only `GROUP BY`, projected scalar agg,
//! and fast literal multi-row `INSERT` (`13-2`).

use crate::embedded::{EmbeddedDb, EmbeddedOpts, EmbeddedValue, SyncMode};
use crate::sql::parse::{parse_statement, InsertSource, Statement};

#[tokio::test]
async fn index_only_group_by_count_and_projected_scalar_agg_accuracy() {
    let dir = std::env::temp_dir().join(format!(
        "rdb-13-2-grp-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);

    let db = EmbeddedDb::open(
        &dir,
        EmbeddedOpts {
            synchronous: SyncMode::Off,
            ..Default::default()
        },
    )
    .expect("open db");
    let c = db.connect();

    c.execute(
        "CREATE TABLE syms (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, score INTEGER NOT NULL, tag TEXT)",
        &[],
    )
    .await
    .unwrap();
    c.execute("CREATE INDEX idx_syms_repo ON syms (repo_id)", &[])
        .await
        .unwrap();

    // Empty table edge case
    let empty_g = c
        .query("SELECT repo_id, COUNT(*) FROM syms GROUP BY repo_id", &[])
        .await
        .unwrap();
    assert!(empty_g.rows.is_empty());
    let empty_avg = c.query("SELECT AVG(score) FROM syms", &[]).await.unwrap();
    assert_eq!(empty_avg.rows[0][0], EmbeddedValue::Null);

    // Multi-row literal INSERT (triggers fast literal INSERT parser + fast row builder!)
    let mut vals = Vec::new();
    for i in 1..=140i64 {
        let rid = (i % 14) + 1;
        let tag = if i % 5 == 0 {
            "NULL".to_string()
        } else {
            format!("'t''{}'", i % 3)
        };
        vals.push(format!("({i},{rid},{},{tag})", i * 10));
    }
    c.execute(&format!("INSERT INTO syms VALUES {}", vals.join(",")), &[])
        .await
        .unwrap();

    // Delete 14 rows (1 per repo) to verify deleted tombstones stay excluded from index-only GROUP BY
    c.execute("DELETE FROM syms WHERE id <= 14", &[])
        .await
        .unwrap();

    let rs = c
        .query(
            "SELECT repo_id, COUNT(*) AS cnt FROM syms GROUP BY repo_id ORDER BY repo_id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rs.rows.len(), 14);
    for (idx, r) in rs.rows.iter().enumerate() {
        assert_eq!(r[0], EmbeddedValue::Integer((idx + 1) as i64));
        assert_eq!(r[1], EmbeddedValue::Integer(9));
    }

    // Uncommitted transaction write overlay must NOT read stale autocommit index!
    c.execute("BEGIN", &[]).await.unwrap();
    c.execute("INSERT INTO syms VALUES (999, 1, 500, 'tmp')", &[])
        .await
        .unwrap();
    let in_tx = c
        .query(
            "SELECT repo_id, COUNT(*) AS cnt FROM syms GROUP BY repo_id ORDER BY repo_id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(in_tx.rows[0][1], EmbeddedValue::Integer(10));
    c.execute("ROLLBACK", &[]).await.unwrap();

    // Nullable column GROUP BY (no index, NULL group must be preserved!)
    let null_g = c
        .query("SELECT tag, COUNT(*) FROM syms GROUP BY tag", &[])
        .await
        .unwrap();
    assert!(null_g.rows.iter().any(|r| r[0] == EmbeddedValue::Null));

    // Projected scalar AVG / SUM / MIN / MAX
    let sum_rs = c.query("SELECT SUM(score) FROM syms", &[]).await.unwrap();
    let expected_sum: i64 = (15..=140).map(|i| i * 10).sum();
    assert_eq!(sum_rs.rows[0][0], EmbeddedValue::Integer(expected_sum));
    let min_rs = c.query("SELECT MIN(score) FROM syms", &[]).await.unwrap();
    assert_eq!(min_rs.rows[0][0], EmbeddedValue::Integer(150));
    let max_rs = c.query("SELECT MAX(score) FROM syms", &[]).await.unwrap();
    assert_eq!(max_rs.rows[0][0], EmbeddedValue::Integer(1400));

    drop(c);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fast_insert_parser_handles_literals_and_defers_complex_sql() {
    let sql = "INSERT INTO syms (id, name, score) VALUES (1, 'a''b,c', -3.5), (2, NULL, 42);";
    let stmt = parse_statement(sql).expect("fast insert parse");
    let Statement::Insert {
        table,
        columns,
        source: InsertSource::LiteralValues(rows),
        ..
    } = stmt
    else {
        panic!("expected Insert");
    };
    assert_eq!(table, "syms");
    assert_eq!(columns, vec!["id", "name", "score"]);
    assert_eq!(rows.len(), 2);

    // Complex expression / ON CONFLICT must fall back cleanly to sqlparser and still succeed!
    let complex = "INSERT INTO syms (id, name) VALUES (1 + 2, 'x') ON CONFLICT(id) DO NOTHING";
    assert!(parse_statement(complex).is_ok());
}

#[tokio::test]
async fn bulk_indexed_delete_preserves_counts_indexes_reinsert_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().to_str().unwrap();
    let (table_id, other_col_pos);
    {
        let db = crate::embedded::EmbeddedDb::open(
            db_path,
            crate::embedded::EmbeddedOpts {
                synchronous: crate::embedded::SyncMode::Off,
                ..Default::default()
            },
        )
        .unwrap();
        let c = db.connect();
        c.execute(
            "CREATE TABLE syms (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, name TEXT NOT NULL)",
            &[],
        )
        .await
        .unwrap();
        c.execute("CREATE INDEX idx_repo ON syms (repo_id)", &[])
            .await
            .unwrap();
        c.execute("CREATE INDEX idx_name ON syms (name)", &[])
            .await
            .unwrap();

        // Insert 600 rows across repo_id=1 (300 rows) and repo_id=2 (300 rows).
        let mut vals = Vec::with_capacity(600);
        for i in 1..=600i64 {
            let repo = if i <= 300 { 1 } else { 2 };
            vals.push(format!("({i}, {repo}, 'sym_{i:04}')"));
        }
        c.execute(&format!("INSERT INTO syms VALUES {}", vals.join(",")), &[])
            .await
            .unwrap();

        // Transactional >= 256-row indexed DELETE hits BulkIndexDelete fast path.
        c.execute("BEGIN", &[]).await.unwrap();
        let del = c
            .execute("DELETE FROM syms WHERE repo_id = 1", &[])
            .await
            .unwrap();
        assert_eq!(del, 300);
        c.execute("COMMIT", &[]).await.unwrap();

        // Verify exact counts, point lookups, secondary index lookups, GROUP BY, and re-insert.
        let cnt = c.query("SELECT COUNT(*) FROM syms", &[]).await.unwrap();
        assert_eq!(cnt.rows, vec![vec![crate::embedded::EmbeddedValue::Integer(300)]]);

        let gone_pk = c.query("SELECT id FROM syms WHERE id = 42", &[]).await.unwrap();
        assert!(gone_pk.rows.is_empty());
        let live_pk = c.query("SELECT id FROM syms WHERE id = 350", &[]).await.unwrap();
        assert_eq!(live_pk.rows.len(), 1);

        let gone_name = c
            .query("SELECT id FROM syms WHERE name = 'sym_0042'", &[])
            .await
            .unwrap();
        assert!(gone_name.rows.is_empty());
        let gone_name_cnt = c
            .query("SELECT COUNT(*) FROM syms WHERE name = 'sym_0042'", &[])
            .await
            .unwrap();
        assert_eq!(
            gone_name_cnt.rows,
            vec![vec![crate::embedded::EmbeddedValue::Integer(0)]]
        );
        let grp = c
            .query("SELECT repo_id, COUNT(*) FROM syms GROUP BY repo_id", &[])
            .await
            .unwrap();
        assert_eq!(
            grp.rows,
            vec![vec![
                crate::embedded::EmbeddedValue::Integer(2),
                crate::embedded::EmbeddedValue::Integer(300)
            ]]
        );

        // Re-inserting a deleted PK must succeed and be immediately readable.
        c.execute("INSERT INTO syms VALUES (42, 3, 'sym_reborn')", &[])
            .await
            .unwrap();
        let reborn = c
            .query("SELECT name FROM syms WHERE id = 42", &[])
            .await
            .unwrap();
        assert_eq!(
            reborn.rows,
            vec![vec![crate::embedded::EmbeddedValue::Text("sym_reborn".into())]]
        );

        let schema = crate::sql::storage::catalog::lookup(&db.shared, "syms")
            .unwrap()
            .unwrap();
        table_id = schema.id;
        other_col_pos = schema.column_index("name").unwrap() as u32;
    }

    // Reopen fresh DB + Oracle: 0x1C durable markers MUST reload and preserve exact query semantics!
    let db2 = crate::embedded::EmbeddedDb::open(
        db_path,
        crate::embedded::EmbeddedOpts {
            synchronous: crate::embedded::SyncMode::Off,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(db2.shared
        .sql_ts
        .is_shadow_invalidated(&db2.shared.store, table_id));
    assert!(db2.shared
        .sql_ts
        .is_index_dirty(&db2.shared.store, table_id, other_col_pos));
    let c2 = db2.connect();
    let cnt2 = c2.query("SELECT COUNT(*) FROM syms", &[]).await.unwrap();
    assert_eq!(cnt2.rows, vec![vec![crate::embedded::EmbeddedValue::Integer(301)]]);
    let gone2 = c2
        .query("SELECT id FROM syms WHERE name = 'sym_0042'", &[])
        .await
        .unwrap();
    assert!(gone2.rows.is_empty());
    let reborn2 = c2
        .query("SELECT name FROM syms WHERE id = 42", &[])
        .await
        .unwrap();
    assert_eq!(
        reborn2.rows,
        vec![vec![crate::embedded::EmbeddedValue::Text("sym_reborn".into())]]
    );
}
