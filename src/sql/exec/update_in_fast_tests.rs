//! Parity, constraint, fallback, and 50k-row Release perf tests for `30-3`:
//! - `DELETE FROM tbl WHERE pk IN (...)`
//! - `UPDATE tbl SET ... WHERE pk IN (...)`
//! - Combined Release perf gate writing `evidence/30-3-pg-sql-in-perf.json`.

use std::sync::Arc;
use std::time::Instant;

use serde_json::json;

use crate::sql::exec::{self, ExecOutcome, SqlSession};
use crate::sql::parse;
use crate::sql::storage::schema::Value;
use crate::state::testutil;
use crate::store;

async fn exec_ok(shared: &Arc<crate::state::Shared>, sess: &mut SqlSession, sql: &str) -> ExecOutcome {
    let stmt = parse::parse_statement(sql).unwrap();
    exec::execute(shared, sess, stmt).await.unwrap()
}

async fn exec_err(shared: &Arc<crate::state::Shared>, sess: &mut SqlSession, sql: &str) -> String {
    let stmt = parse::parse_statement(sql).unwrap();
    exec::execute(shared, sess, stmt).await.unwrap_err().msg
}

async fn query_i64(shared: &Arc<crate::state::Shared>, sess: &mut SqlSession, sql: &str) -> i64 {
    match exec_ok(shared, sess, sql).await {
        ExecOutcome::Rows { rows, .. } => match rows[0][0] {
            Value::Int(n) => n,
            ref other => panic!("expected Int, got {other:?}"),
        },
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[tokio::test]
async fn sql_pk_in_update_and_delete_indexes_constraints_and_fallbacks() {
    let mut conf = testutil::test_config();
    conf.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = Arc::new(testutil::shared_with(conf));
    let mut sess = SqlSession::default();
    exec_ok(
        &shared,
        &mut sess,
        "CREATE TABLE items (id INT PRIMARY KEY, cat INT NOT NULL, code VARCHAR(32) UNIQUE, val INT CHECK (val >= 0))",
    )
    .await;
    exec_ok(&shared, &mut sess, "CREATE INDEX idx_items_cat ON items (cat)").await;

    let mut rows = Vec::new();
    for i in 1..=600 {
        rows.push(format!("({i}, {}, 'C{i:04}', {})", i % 10, i * 2));
    }
    exec_ok(&shared, &mut sess, &format!("INSERT INTO items VALUES {}", rows.join(","))).await;

    // 1. 500-key UPDATE WHERE id IN (..., dup, NULL, non-existent) updates rows + secondary index
    let mut in_list: Vec<String> = (1..=500).map(|i| i.to_string()).collect();
    in_list.push("1".into()); // duplicate
    in_list.push("NULL".into()); // SQL NULL ignored
    in_list.push("99999".into()); // non-existent
    let upd_sql = format!("UPDATE items SET cat = 77, val = val + 10 WHERE id IN ({})", in_list.join(","));
    assert_eq!(exec_ok(&shared, &mut sess, &upd_sql).await, ExecOutcome::Affected(500));
    assert_eq!(query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM items WHERE cat = 77").await, 500);
    assert_eq!(query_i64(&shared, &mut sess, "SELECT val FROM items WHERE id = 250").await, 510);
    assert_eq!(query_i64(&shared, &mut sess, "SELECT val FROM items WHERE id = 501").await, 1002);

    // 2. UNIQUE conflict in batch UPDATE IN rejects atomically (0 partial updates!)
    let err_uniq = exec_err(&shared, &mut sess, "UPDATE items SET code = 'C0501' WHERE id IN (1, 2)").await;
    assert!(err_uniq.to_lowercase().contains("duplicate") || err_uniq.to_lowercase().contains("unique"), "{err_uniq}");
    assert_eq!(query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM items WHERE code = 'C0001'").await, 1);

    // 3. CHECK violation & NOT NULL violation reject atomically
    let err_chk = exec_err(&shared, &mut sess, "UPDATE items SET val = -5 WHERE id IN (1, 2)").await;
    assert!(err_chk.to_lowercase().contains("check"), "{err_chk}");
    let err_nn = exec_err(&shared, &mut sess, "UPDATE items SET cat = NULL WHERE id IN (1, 2)").await;
    assert!(err_nn.to_lowercase().contains("null"), "{err_nn}");
    assert_eq!(query_i64(&shared, &mut sess, "SELECT val FROM items WHERE id = 1").await, 12);

    // 4. Explicit BEGIN ... UPDATE IN ... DELETE IN ... ROLLBACK leaves state unchanged
    exec_ok(&shared, &mut sess, "BEGIN").await;
    assert_eq!(exec_ok(&shared, &mut sess, "UPDATE items SET val = 999 WHERE id IN (1, 2, 3)").await, ExecOutcome::Affected(3));
    assert_eq!(exec_ok(&shared, &mut sess, "DELETE FROM items WHERE id IN (4, 5)").await, ExecOutcome::Affected(2));
    assert_eq!(query_i64(&shared, &mut sess, "SELECT val FROM items WHERE id = 1").await, 999);
    assert_eq!(query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM items").await, 598);
    exec_ok(&shared, &mut sess, "ROLLBACK").await;
    assert_eq!(query_i64(&shared, &mut sess, "SELECT val FROM items WHERE id = 1").await, 12);
    assert_eq!(query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM items").await, 600);

    // 5. Fallback boundaries: RETURNING, ORDER BY + LIMIT, subquery in SET, PK move, Trigger, FK
    let ret = exec_ok(&shared, &mut sess, "UPDATE items SET val = val + 1 WHERE id IN (1, 2) RETURNING id").await;
    assert!(matches!(ret, ExecOutcome::Rows { ref rows, .. } if rows.len() == 2));
    assert_eq!(
        exec_ok(&shared, &mut sess, "UPDATE items SET val = val + 1 WHERE id IN (1, 2, 3) ORDER BY id LIMIT 2").await,
        ExecOutcome::Affected(2)
    );
    assert_eq!(
        exec_ok(&shared, &mut sess, "UPDATE items SET val = (SELECT MAX(id) FROM items) WHERE id IN (600)").await,
        ExecOutcome::Affected(1)
    );
    assert_eq!(query_i64(&shared, &mut sess, "SELECT val FROM items WHERE id = 600").await, 600);
    assert_eq!(
        exec_ok(&shared, &mut sess, "UPDATE items SET id = 7000 WHERE id IN (599)").await,
        ExecOutcome::Affected(1)
    );
    assert_eq!(query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM items WHERE id = 7000").await, 1);

    // 6. 500-key DELETE WHERE id IN (...) clears main rows + secondary & unique indexes atomically
    let del_sql = format!("DELETE FROM items WHERE id IN ({})", in_list.join(","));
    assert_eq!(exec_ok(&shared, &mut sess, &del_sql).await, ExecOutcome::Affected(500));
    assert_eq!(query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM items").await, 100);
    assert_eq!(query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM items WHERE cat = 77").await, 0);
    // Unique code 'C0001' was cleaned up so re-inserting it succeeds cleanly
    assert_eq!(
        exec_ok(&shared, &mut sess, "INSERT INTO items VALUES (1, 1, 'C0001', 5)").await,
        ExecOutcome::Affected(1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bench_30_3_pg_pipeline_and_sql_pk_in_perf_gate() {
    let write_json = std::env::var("RDB_WRITE_30_3_PERF").ok().as_deref() == Some("1");
    let total_rows: usize = if write_json { 50_000 } else { 2_000 };
    let in_count: usize = if write_json { 500 } else { 50 };
    let pg_rounds: usize = if write_json { 80 } else { 4 };

    // 1. PGWire 100-op Extended pipeline over real TCP
    let (pg_seq_ops, pg_pipe_ops, pg_speedup) =
        crate::sql::pg::fast_pipeline_tests::measure_pg_pipeline_100op(pg_rounds).await;

    // 2. 50k-row table: 500-key UPDATE IN & DELETE IN (SyncMode::Full real fdatasync, RPO=0)
    let mut conf = testutil::test_config();
    conf.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = Arc::new(testutil::shared_with(conf));
    assert_eq!(store::open_sync_mode(&shared.store), store::SyncMode::Full);
    let mut sess = SqlSession::default();
    exec_ok(
        &shared,
        &mut sess,
        "CREATE TABLE bench_in (id INT PRIMARY KEY, cat INT, payload VARCHAR(64), val INT)",
    )
    .await;
    exec_ok(&shared, &mut sess, "CREATE INDEX idx_bench_cat ON bench_in (cat)").await;

    // Populate table in 1000-row batches (explicit txn for fast setup)
    exec_ok(&shared, &mut sess, "BEGIN").await;
    let chunk = 1000usize;
    let mut i = 1usize;
    while i <= total_rows {
        let end = (i + chunk - 1).min(total_rows);
        let mut vals = Vec::with_capacity(end - i + 1);
        for id in i..=end {
            vals.push(format!("({id}, {}, 'p_{id:06}', {id})", id % 100));
        }
        exec_ok(&shared, &mut sess, &format!("INSERT INTO bench_in VALUES {}", vals.join(","))).await;
        i = end + 1;
    }
    exec_ok(&shared, &mut sess, "COMMIT").await;

    let make_in = |start: usize, cnt: usize| -> String {
        (start..start + cnt).map(|k| k.to_string()).collect::<Vec<_>>().join(",")
    };
    let upd_list_scan = make_in(1, in_count);
    let upd_list_fast = make_in(1001, in_count);

    // Baseline UPDATE: full-table scan via (id + 0) IN (...)
    let u_scan_sql = format!("UPDATE bench_in SET val = val + 1 WHERE (id + 0) IN ({upd_list_scan})");
    let t_us = Instant::now();
    assert_eq!(exec_ok(&shared, &mut sess, &u_scan_sql).await, ExecOutcome::Affected(in_count as u64));
    let upd_scan_ms = t_us.elapsed().as_secs_f64() * 1000.0;

    // Fast UPDATE: PK-IN direct mget + single WriteBatch
    let u_fast_sql = format!("UPDATE bench_in SET val = val + 1 WHERE id IN ({upd_list_fast})");
    let t_uf = Instant::now();
    assert_eq!(exec_ok(&shared, &mut sess, &u_fast_sql).await, ExecOutcome::Affected(in_count as u64));
    let upd_fast_ms = t_uf.elapsed().as_secs_f64() * 1000.0;
    let upd_speedup = upd_scan_ms / upd_fast_ms.max(1e-6);

    // Baseline DELETE: full-table scan via (id + 0) IN (...)
    let del_list_scan = make_in(1, in_count);
    let del_list_fast = make_in(1001, in_count);
    let d_scan_sql = format!("DELETE FROM bench_in WHERE (id + 0) IN ({del_list_scan})");
    let t_ds = Instant::now();
    assert_eq!(exec_ok(&shared, &mut sess, &d_scan_sql).await, ExecOutcome::Affected(in_count as u64));
    let del_scan_ms = t_ds.elapsed().as_secs_f64() * 1000.0;

    // Fast DELETE: PK-IN direct mget + single WriteBatch
    let d_fast_sql = format!("DELETE FROM bench_in WHERE id IN ({del_list_fast})");
    let t_df = Instant::now();
    assert_eq!(exec_ok(&shared, &mut sess, &d_fast_sql).await, ExecOutcome::Affected(in_count as u64));
    let del_fast_ms = t_df.elapsed().as_secs_f64() * 1000.0;
    let del_speedup = del_scan_ms / del_fast_ms.max(1e-6);

    assert_eq!(
        query_i64(&shared, &mut sess, "SELECT COUNT(*) FROM bench_in").await,
        (total_rows - 2 * in_count) as i64
    );

    println!(
        "[30-3] pg_pipe100: seq={pg_seq_ops:.1} -> pipe={pg_pipe_ops:.1} ops/s ({pg_speedup:.1}x) |          sql_upd_in({total_rows}r/{in_count}k): scan={upd_scan_ms:.2}ms -> fast={upd_fast_ms:.2}ms ({upd_speedup:.1}x) |          sql_del_in({total_rows}r/{in_count}k): scan={del_scan_ms:.2}ms -> fast={del_fast_ms:.2}ms ({del_speedup:.1}x)"
    );

    if write_json {
        let report = json!({
            "todo": "30-3",
            "sync_mode": "SyncMode::Full (real fdatasync, RPO=0)",
            "pgwire_extended_100op_pipeline": {
                "serial_ops_per_sec": (pg_seq_ops * 10.0).round() / 10.0,
                "pipeline_ops_per_sec": (pg_pipe_ops * 10.0).round() / 10.0,
                "speedup_x": (pg_speedup * 10.0).round() / 10.0,
                "pass_gate_20x_and_300k": pg_pipe_ops >= 300_000.0 && pg_speedup >= 20.0
            },
            "sql_delete_pk_in_500_on_50k": {
                "table_rows": total_rows,
                "in_keys": in_count,
                "seqscan_ms": (del_scan_ms * 100.0).round() / 100.0,
                "pk_in_fast_ms": (del_fast_ms * 100.0).round() / 100.0,
                "speedup_x": (del_speedup * 10.0).round() / 10.0,
                "pass_gate_20x": del_speedup >= 20.0
            },
            "sql_update_pk_in_500_on_50k": {
                "table_rows": total_rows,
                "in_keys": in_count,
                "seqscan_ms": (upd_scan_ms * 100.0).round() / 100.0,
                "pk_in_fast_ms": (upd_fast_ms * 100.0).round() / 100.0,
                "speedup_x": (upd_speedup * 10.0).round() / 10.0,
                "pass_gate_20x": upd_speedup >= 20.0
            }
        });
        std::fs::create_dir_all("evidence").unwrap();
        std::fs::write(
            "evidence/30-3-pg-sql-in-perf.json",
            serde_json::to_string_pretty(&report).unwrap(),
        )
        .unwrap();
        assert!(pg_pipe_ops >= 300_000.0 && pg_speedup >= 20.0, "pg pipeline gate failed");
        assert!(del_speedup >= 20.0, "delete pk in gate failed");
        assert!(upd_speedup >= 20.0, "update pk in gate failed");
    }
}
