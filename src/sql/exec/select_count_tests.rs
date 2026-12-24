use crate::sql::exec::{execute, ExecOutcome, SqlSession};
use crate::sql::parse::parse_statement;
use crate::sql::storage::schema::Value;
use crate::state::testutil;
use crate::storage_port::keyspace::KeyspaceLayout;

async fn exec_sql(shared: &crate::state::Shared, sess: &mut SqlSession, sql: &str) -> ExecOutcome {
    let stmt = parse_statement(sql).unwrap_or_else(|e| panic!("parse `{sql}`: {e}"));
    execute(shared, sess, stmt)
        .await
        .unwrap_or_else(|e| panic!("exec `{sql}`: {e}"))
}

fn rows_of(out: ExecOutcome) -> Vec<Vec<Value>> {
    match out {
        ExecOutcome::Rows { rows, .. } => rows,
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[tokio::test]
async fn streaming_count_and_filtered_wide_scan_preserve_mvcc_and_limits() {
    let mut cfg = testutil::test_config();
    cfg.keyspace_layout = KeyspaceLayout::OrderedNative;
    let shared = testutil::shared_with(cfg);
    let mut s1 = SqlSession::default();
    let mut s2 = SqlSession::default();

    exec_sql(
        &shared,
        &mut s1,
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, repo_id BIGINT, status BIGINT, body VARCHAR(4096))",
    )
    .await;
    exec_sql(
        &shared,
        &mut s1,
        "CREATE INDEX idx_docs_repo ON docs (repo_id)",
    )
    .await;

    let big = "Z".repeat(1024);
    for id in 1..=20 {
        let repo_id = if id <= 12 { 5 } else { 9 };
        let status = if id % 4 == 0 { 1 } else { 0 };
        exec_sql(
            &shared,
            &mut s1,
            &format!(
                "INSERT INTO docs (id, repo_id, status, body) VALUES ({id}, {repo_id}, {status}, '{big}')"
            ),
        )
        .await;
    }

    // Unfiltered COUNT(*) (Path B zero-decode)
    assert_eq!(
        rows_of(exec_sql(&shared, &mut s1, "SELECT COUNT(*) FROM docs").await),
        vec![vec![Value::Int(20)]]
    );
    // Index-covered COUNT(*) (Path A count_index_scan)
    assert_eq!(
        rows_of(
            exec_sql(
                &shared,
                &mut s1,
                "SELECT COUNT(*) FROM docs WHERE repo_id = 5"
            )
            .await
        ),
        vec![vec![Value::Int(12)]]
    );
    // Filtered non-indexed COUNT(*) (streaming projected decode)
    assert_eq!(
        rows_of(
            exec_sql(
                &shared,
                &mut s1,
                "SELECT COUNT(*) FROM docs WHERE status = 1"
            )
            .await
        ),
        vec![vec![Value::Int(5)]]
    );
    // LIMIT 0 / OFFSET 1 on COUNT(*)
    assert!(
        rows_of(exec_sql(&shared, &mut s1, "SELECT COUNT(*) FROM docs LIMIT 0").await).is_empty()
    );
    assert!(rows_of(
        exec_sql(
            &shared,
            &mut s1,
            "SELECT COUNT(*) FROM docs LIMIT 1 OFFSET 1"
        )
        .await
    )
    .is_empty());

    // MVCC REPEATABLE READ: open txn s2 must NOT see s1's subsequent commit!
    exec_sql(&shared, &mut s2, "BEGIN").await;
    assert_eq!(
        rows_of(
            exec_sql(
                &shared,
                &mut s2,
                "SELECT COUNT(*) FROM docs WHERE repo_id = 5"
            )
            .await
        ),
        vec![vec![Value::Int(12)]]
    );
    exec_sql(
        &shared,
        &mut s1,
        &format!("INSERT INTO docs (id, repo_id, status, body) VALUES (21, 5, 1, '{big}')"),
    )
    .await;
    // s1 autocommit sees 13; s2 snapshot STILL sees 12!
    assert_eq!(
        rows_of(
            exec_sql(
                &shared,
                &mut s1,
                "SELECT COUNT(*) FROM docs WHERE repo_id = 5"
            )
            .await
        ),
        vec![vec![Value::Int(13)]]
    );
    assert_eq!(
        rows_of(
            exec_sql(
                &shared,
                &mut s2,
                "SELECT COUNT(*) FROM docs WHERE repo_id = 5"
            )
            .await
        ),
        vec![vec![Value::Int(12)]]
    );
    exec_sql(&shared, &mut s2, "COMMIT").await;

    // T01+T03+T04 wide-row filtered scan + non-grouped zero-clone projection & ORDER BY LIMIT
    let got = rows_of(
        exec_sql(
            &shared,
            &mut s1,
            "SELECT id, repo_id FROM docs WHERE status = 1 ORDER BY id DESC LIMIT 3",
        )
        .await,
    );
    assert_eq!(
        got,
        vec![
            vec![Value::Int(21), Value::Int(5)],
            vec![Value::Int(20), Value::Int(9)],
            vec![Value::Int(16), Value::Int(9)],
        ]
    );
}
