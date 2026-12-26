//! Unit tests for automatic Columnar AVX2 HTAP routing & MVCC/DML consistency (`19-4`).

use std::sync::Arc;

use crate::sql::exec::{self, ExecOutcome, SqlSession};
use crate::sql::parse::parse_statement;
use crate::sql::storage::schema::Value;
use crate::state::testutil::{shared_with, test_config};

async fn run_sql(shared: &Arc<crate::state::Shared>, sess: &mut SqlSession, sql: &str) -> ExecOutcome {
    let stmt = parse_statement(sql).expect(sql);
    exec::execute(shared, sess, stmt).await.expect(sql)
}

#[tokio::test]
async fn htap_exact_parity_write_after_read_and_mvcc_isolation() {
    let mut cfg = test_config();
    cfg.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = Arc::new(shared_with(cfg));
    let mut s1 = SqlSession::default();
    let mut s2 = SqlSession::default();

    run_sql(
        &shared,
        &mut s1,
        "CREATE TABLE htap_t (id INT PRIMARY KEY, k INT, cat VARCHAR(16), v INT)",
    )
    .await;

    // Seed 5,000 rows (>= HTAP_MIN_ROWS = 4,096) in batches of 500.
    let n = 5_000i64;
    for base in (0..n).step_by(500) {
        let mut vals = Vec::with_capacity(500);
        for i in base..(base + 500) {
            let k = i % 10;
            let cat = format!("c{}", i % 5);
            let v = i % 300;
            vals.push(format!("({i}, {k}, '{cat}', {v})"));
        }
        let sql = format!("INSERT INTO htap_t VALUES {}", vals.join(", "));
        run_sql(&shared, &mut s1, &sql).await;
    }

    // Expected exact ground truth for `WHERE v > 100 GROUP BY k`.
    let mut exp_sum = [0i64; 10];
    let mut exp_cnt = [0i64; 10];
    let mut exp_min = [i64::MAX; 10];
    let mut exp_max = [i64::MIN; 10];
    for i in 0..n {
        let v = i % 300;
        if v > 100 {
            let k = (i % 10) as usize;
            exp_sum[k] += v;
            exp_cnt[k] += 1;
            exp_min[k] = exp_min[k].min(v);
            exp_max[k] = exp_max[k].max(v);
        }
    }

    let q = "SELECT k, SUM(v), AVG(v), COUNT(*), MIN(v), MAX(v) FROM htap_t WHERE v > 100 GROUP BY k ORDER BY k";
    // Run twice: first builds & caches columnar snapshot, second hits AVX2 cache directly.
    for _ in 0..2 {
        let ExecOutcome::Rows { rows, .. } = run_sql(&shared, &mut s1, q).await else {
            panic!("expected rows");
        };
        assert_eq!(rows.len(), 10);
        for k in 0..10 {
            assert_eq!(rows[k][0], Value::Int(k as i64));
            assert_eq!(rows[k][1], Value::Int(exp_sum[k]));
            let want_dec = crate::sql::exec::expr_decimal::div_decimal(
                i128::from(exp_sum[k]),
                i128::from(exp_cnt[k]),
                0,
                0,
            )
            .unwrap();
            assert_eq!(rows[k][2], want_dec, "avg mismatch for group {k}");
            assert_eq!(rows[k][3], Value::Int(exp_cnt[k]));
            assert_eq!(rows[k][4], Value::Int(exp_min[k]));
            assert_eq!(rows[k][5], Value::Int(exp_max[k]));
        }
    }

    // 1. Write-after-read strong consistency: INSERT + UPDATE + DELETE must invalidate HTAP immediately.
    run_sql(&shared, &mut s1, "INSERT INTO htap_t VALUES (99999, 3, 'c3', 500)").await;
    exp_sum[3] += 500;
    exp_cnt[3] += 1;
    exp_max[3] = exp_max[3].max(500);
    let ExecOutcome::Rows { rows, .. } = run_sql(&shared, &mut s1, q).await else {
        panic!("expected rows after insert");
    };
    assert_eq!(rows[3][1], Value::Int(exp_sum[3]));
    assert_eq!(rows[3][3], Value::Int(exp_cnt[3]));
    assert_eq!(rows[3][5], Value::Int(exp_max[3]));

    run_sql(&shared, &mut s1, "UPDATE htap_t SET v = 700 WHERE id = 99999").await;
    exp_sum[3] += 200;
    let ExecOutcome::Rows { rows, .. } = run_sql(&shared, &mut s1, q).await else {
        panic!("expected rows after update");
    };
    assert_eq!(rows[3][1], Value::Int(exp_sum[3]));
    assert_eq!(rows[3][5], Value::Int(700));

    run_sql(&shared, &mut s1, "DELETE FROM htap_t WHERE id = 99999").await;
    exp_sum[3] -= 700;
    exp_cnt[3] -= 1;
    let ExecOutcome::Rows { rows, .. } = run_sql(&shared, &mut s1, q).await else {
        panic!("expected rows after delete");
    };
    assert_eq!(rows[3][1], Value::Int(exp_sum[3]));
    assert_eq!(rows[3][3], Value::Int(exp_cnt[3]));

    // 2. MVCC isolation: uncommitted write inside BEGIN falls back to row store without polluting s2.
    run_sql(&shared, &mut s1, "BEGIN").await;
    run_sql(&shared, &mut s1, "INSERT INTO htap_t VALUES (88888, 1, 'c1', 1000)").await;
    let ExecOutcome::Rows { rows: r_s1, .. } = run_sql(&shared, &mut s1, q).await else {
        panic!("expected s1 txn rows");
    };
    assert_eq!(r_s1[1][1], Value::Int(exp_sum[1] + 1000));
    let ExecOutcome::Rows { rows: r_s2, .. } = run_sql(&shared, &mut s2, q).await else {
        panic!("expected s2 clean rows");
    };
    assert_eq!(r_s2[1][1], Value::Int(exp_sum[1]));
    run_sql(&shared, &mut s1, "COMMIT").await;
    let ExecOutcome::Rows { rows: r_s2_after, .. } = run_sql(&shared, &mut s2, q).await else {
        panic!("expected s2 rows after commit");
    };
    assert_eq!(r_s2_after[1][1], Value::Int(exp_sum[1] + 1000));

    // 3. Text 2-column GROUP BY & ungrouped SUM/AVG/COUNT(*) parity.
    let ExecOutcome::Rows { rows: g2, .. } = run_sql(
        &shared,
        &mut s2,
        "SELECT cat, k, COUNT(*), SUM(v) FROM htap_t WHERE v >= 200 GROUP BY cat, k",
    )
    .await
    else {
        panic!("expected 2-col group rows");
    };
    let total_ge_200: i64 = g2.iter().map(|r| match r[2] { Value::Int(c) => c, _ => 0 }).sum();
    let ExecOutcome::Rows { rows: ug, .. } = run_sql(
        &shared,
        &mut s2,
        "SELECT COUNT(*), SUM(v), AVG(v) FROM htap_t WHERE v >= 200",
    )
    .await
    else {
        panic!("expected ungrouped rows");
    };
    assert_eq!(ug[0][0], Value::Int(total_ge_200));

    // 4. 0-matching-rows ungrouped aggregate must return 1 row `[0, NULL, NULL, NULL, NULL]` (`20-3`).
    let ExecOutcome::Rows { rows: empty_ug, .. } = run_sql(
        &shared,
        &mut s2,
        "SELECT COUNT(*), SUM(v), AVG(v), MIN(v), MAX(v) FROM htap_t WHERE v > 999999",
    )
    .await
    else {
        panic!("expected empty ungrouped row");
    };
    assert_eq!(empty_ug.len(), 1);
    assert_eq!(
        empty_ug[0],
        vec![Value::Int(0), Value::Null, Value::Null, Value::Null, Value::Null]
    );

    // 5. ALTER TABLE ADD COLUMN with non-null default must invalidate & serve new default accurately.
    run_sql(&shared, &mut s1, "ALTER TABLE htap_t ADD COLUMN bonus INT DEFAULT 7").await;
    let ExecOutcome::Rows { rows: bonus_r, .. } = run_sql(
        &shared,
        &mut s2,
        "SELECT COUNT(*), SUM(bonus) FROM htap_t WHERE v >= 0",
    )
    .await
    else {
        panic!("expected bonus sum");
    };
    let live_n = match bonus_r[0][0] { Value::Int(c) => c, _ => 0 };
    assert_eq!(bonus_r[0][1], Value::Int(live_n * 7));

    // 6. SUM(Int) overflow must return loud BIGINT out-of-range error (parity with row store).
    run_sql(&shared, &mut s1, "UPDATE htap_t SET v = 9223372036854775800 WHERE id IN (1, 2)").await;
    let ov_stmt = crate::sql::parse::parse_statement("SELECT SUM(v) FROM htap_t WHERE v > 0").unwrap();
    let ov_err = crate::sql::exec::execute(&shared, &mut s2, ov_stmt).await.unwrap_err();
    assert_eq!(ov_err.code, crate::sql::parse::error::ErrorCode::WrongValue);
    assert!(ov_err.msg.contains("BIGINT value is out of range"), "got: {}", ov_err.msg);

    // 7. DROP TABLE + recreate same table name must evict HTAP & wire caches cleanly.
    run_sql(&shared, &mut s1, "DROP TABLE htap_t").await;
    run_sql(&shared, &mut s1, "CREATE TABLE htap_t (id INT PRIMARY KEY, v INT)").await;
    run_sql(&shared, &mut s1, "INSERT INTO htap_t VALUES (1, 11), (2, 22)").await;
    let ExecOutcome::Rows { rows: recreated, .. } = run_sql(
        &shared,
        &mut s2,
        "SELECT COUNT(*), SUM(v) FROM htap_t",
    )
    .await
    else {
        panic!("expected recreated rows");
    };
    assert_eq!(recreated[0], vec![Value::Int(2), Value::Int(33)]);
}
