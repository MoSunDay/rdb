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
        source: InsertSource::Values(rows),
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
