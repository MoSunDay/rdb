//! Reproducible Release benchmark for Initiative 10-3 (T09-T12):
//! - T09: Short-connection shared AstCache parse speedup (>= 85% parse drop)
//! - T10: 8-repo concurrent write throughput under FULL vs PRAGMA NORMAL vs SyncMode::Normal (> 500 tx/s)
//! - T11: Zero double-copy WriteBatch direct LsmWriteBatch build
//! - T12: 500-row multi-row INSERT with 2 FKs + CHECK batched pre-check

use std::time::{Duration, Instant};

use rdb::embedded::{EmbeddedDb, EmbeddedOpts, EmbeddedValue, SyncMode};
use rdb::sql::parse::{ast_cache, parse_statement};
use rdb::store::WriteBatch;

fn bench_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rdb-bench-t09-t12-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn run_8way_writes(
    sync_mode: SyncMode,
    pragma_sql: Option<&str>,
    tx_per_worker: usize,
) -> (f64, f64) {
    let tag = match (sync_mode, pragma_sql.is_some()) {
        (SyncMode::Full, false) => "full",
        (SyncMode::Full, true) => "pragma_normal",
        (SyncMode::Normal, _) => "sync_normal",
        (SyncMode::Off, _) => "sync_off",
    };
    let dir = bench_dir(tag);
    let db = EmbeddedDb::open(
        &dir,
        EmbeddedOpts {
            synchronous: sync_mode,
            ..Default::default()
        },
    )
    .expect("open db");
    let setup = db.connect();
    setup
        .execute(
            "CREATE TABLE repo_events (id BIGINT PRIMARY KEY, repo_id BIGINT NOT NULL, payload TEXT NOT NULL)",
            &[],
        )
        .await
        .unwrap();
    drop(setup);

    let t0 = Instant::now();
    let mut handles = Vec::new();
    for worker in 0..8usize {
        let db_c = db.clone();
        let pragma = pragma_sql.map(str::to_string);
        handles.push(tokio::spawn(async move {
            let conn = db_c.connect();
            if let Some(p) = pragma {
                conn.execute(&p, &[]).await.unwrap();
            }
            for i in 0..tx_per_worker {
                let id = (worker * 100_000 + i + 1) as i64;
                conn.execute(
                    "INSERT INTO repo_events (id, repo_id, payload) VALUES (?, ?, ?)",
                    &[
                        EmbeddedValue::Integer(id),
                        EmbeddedValue::Integer((worker + 1) as i64),
                        EmbeddedValue::Text("commit_payload_bytes_0123456789".into()),
                    ],
                )
                .await
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let elapsed = t0.elapsed();
    let total_tx = (8 * tx_per_worker) as f64;
    let tps = total_tx / elapsed.as_secs_f64();
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    (tps, elapsed.as_secs_f64() * 1000.0)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    // --- T09: Short-connection AST parse speedup ---
    let sql_tpl = "SELECT s.id, s.name, f.path FROM symbols s JOIN files f ON s.file_id = f.id WHERE s.repo_id = ? AND s.kind = ? ORDER BY s.id LIMIT 50";
    let iters = 5_000usize;
    let t_raw = Instant::now();
    for _ in 0..iters {
        let stmt = parse_statement(sql_tpl).unwrap();
        std::hint::black_box(stmt);
    }
    let raw_parse_ms = t_raw.elapsed().as_secs_f64() * 1000.0;

    let cache = ast_cache::new_cache(2048);
    let _ = ast_cache::get_or_parse(&cache, sql_tpl).unwrap();
    let t_cached = Instant::now();
    for _ in 0..iters {
        let cached = ast_cache::get_or_parse(&cache, sql_tpl).unwrap();
        std::hint::black_box(cached);
    }
    let cached_parse_ms = t_cached.elapsed().as_secs_f64() * 1000.0;
    let parse_drop_pct = (1.0 - cached_parse_ms / raw_parse_ms) * 100.0;

    // Also measure end-to-end 1,000 fresh short-lived connections hitting the shared cache
    let dir_t09 = bench_dir("t09");
    let db_t09 = EmbeddedDb::open(&dir_t09, EmbeddedOpts::default()).unwrap();
    let c0 = db_t09.connect();
    c0.execute(
        "CREATE TABLE kv_t09 (id BIGINT PRIMARY KEY, val TEXT NOT NULL)",
        &[],
    )
    .await
    .unwrap();
    c0.execute("INSERT INTO kv_t09 (id, val) VALUES (1, 'hello')", &[])
        .await
        .unwrap();
    let t_short = Instant::now();
    for _ in 0..1_000 {
        let sc = db_t09.connect();
        let row = sc
            .query_row(
                "SELECT val FROM kv_t09 WHERE id = ?",
                &[EmbeddedValue::Integer(1)],
            )
            .await
            .unwrap();
        std::hint::black_box(row);
    }
    let short_conn_1000_ms = t_short.elapsed().as_secs_f64() * 1000.0;
    drop(c0);
    drop(db_t09);
    let _ = std::fs::remove_dir_all(&dir_t09);

    // --- T10: 8-way concurrent write throughput ---
    let (tps_full, ms_full) = run_8way_writes(SyncMode::Full, None, 25).await;
    let (tps_pragma_normal, ms_pragma_normal) =
        run_8way_writes(SyncMode::Full, Some("PRAGMA synchronous = NORMAL"), 50).await;
    let (tps_sync_normal, ms_sync_normal) = run_8way_writes(SyncMode::Normal, None, 250).await;

    // --- T11: Zero-copy WriteBatch build (10k batches x 32 ops) ---
    let t_wb = Instant::now();
    let mut total_ops = 0usize;
    for b in 0..10_000usize {
        let mut wb = WriteBatch::default();
        for i in 0..32usize {
            let k = format!("k/{b:06}/{i:03}");
            wb.put(k.as_bytes(), b"0123456789abcdef0123456789abcdef");
        }
        total_ops += wb.len();
        std::hint::black_box(wb);
    }
    let wb_build_ms = t_wb.elapsed().as_secs_f64() * 1000.0;

    // --- T12: 500-row multi-row INSERT with 2 FKs + CHECK ---
    let dir_t12 = bench_dir("t12");
    let db_t12 = EmbeddedDb::open(
        &dir_t12,
        EmbeddedOpts {
            synchronous: SyncMode::Normal,
            ..Default::default()
        },
    )
    .unwrap();
    let c12 = db_t12.connect();
    c12.execute(
        "CREATE TABLE repos (id BIGINT PRIMARY KEY, name TEXT NOT NULL)",
        &[],
    )
    .await
    .unwrap();
    c12.execute(
        "CREATE TABLE syms (id BIGINT PRIMARY KEY, repo_id BIGINT NOT NULL REFERENCES repos(id))",
        &[],
    )
    .await
    .unwrap();
    c12.execute(
        "CREATE TABLE edges (id BIGINT PRIMARY KEY, repo_id BIGINT NOT NULL REFERENCES repos(id), src_id BIGINT NOT NULL REFERENCES syms(id), weight BIGINT NOT NULL CHECK (weight >= 0))",
        &[],
    )
    .await
    .unwrap();
    c12.execute(
        "INSERT INTO repos (id, name) VALUES (1, 'r1'), (2, 'r2')",
        &[],
    )
    .await
    .unwrap();
    let sym_vals: Vec<String> = (1..=500)
        .map(|i| format!("({i}, {})", (i % 2) + 1))
        .collect();
    c12.execute(
        &format!(
            "INSERT INTO syms (id, repo_id) VALUES {}",
            sym_vals.join(", ")
        ),
        &[],
    )
    .await
    .unwrap();

    // Measure 500-row single-row baseline vs 500-row multi-row batched FK+CHECK
    let t_single = Instant::now();
    c12.execute("BEGIN", &[]).await.unwrap();
    for i in 1..=500i64 {
        c12.execute(
            "INSERT INTO edges (id, repo_id, src_id, weight) VALUES (?, ?, ?, ?)",
            &[
                EmbeddedValue::Integer(i),
                EmbeddedValue::Integer((i % 2) + 1),
                EmbeddedValue::Integer(i),
                EmbeddedValue::Integer(10),
            ],
        )
        .await
        .unwrap();
    }
    c12.execute("COMMIT", &[]).await.unwrap();
    let single_row_500_ms = t_single.elapsed().as_secs_f64() * 1000.0;

    let edge_vals: Vec<String> = (501..=1000)
        .map(|i| format!("({i}, {}, {}, 10)", (i % 2) + 1, i - 500))
        .collect();
    let bulk_sql = format!(
        "INSERT INTO edges (id, repo_id, src_id, weight) VALUES {}",
        edge_vals.join(", ")
    );
    let t_multi = Instant::now();
    c12.execute(&bulk_sql, &[]).await.unwrap();
    let multi_row_500_ms = t_multi.elapsed().as_secs_f64() * 1000.0;
    let fk_batch_speedup = single_row_500_ms / multi_row_500_ms;

    drop(c12);
    drop(db_t12);
    let _ = std::fs::remove_dir_all(&dir_t12);

    // Emit clean JSON report to stdout
    let _ = Duration::from_secs(0);
    println!(
        "{{\n  \"t09_raw_parse_5000_ms\": {raw_parse_ms:.3},\n  \"t09_cached_parse_5000_ms\": {cached_parse_ms:.3},\n  \"t09_parse_reduction_pct\": {parse_drop_pct:.2},\n  \"t09_short_conn_1000_queries_ms\": {short_conn_1000_ms:.2},\n  \"t10_8way_full_tx_per_sec\": {tps_full:.2},\n  \"t10_8way_full_ms\": {ms_full:.2},\n  \"t10_8way_pragma_normal_coalesced_tx_per_sec\": {tps_pragma_normal:.2},\n  \"t10_8way_pragma_normal_coalesced_ms\": {ms_pragma_normal:.2},\n  \"t10_8way_sync_mode_normal_tx_per_sec\": {tps_sync_normal:.2},\n  \"t10_8way_sync_mode_normal_ms\": {ms_sync_normal:.2},\n  \"t10_baseline_rdb_tx_per_sec\": 69.6,\n  \"t10_baseline_sqlite_wal_normal_tx_per_sec\": 383.6,\n  \"t11_writebatch_320k_ops_build_ms\": {wb_build_ms:.2},\n  \"t11_total_ops\": {total_ops},\n  \"t12_500row_single_insert_txn_ms\": {single_row_500_ms:.2},\n  \"t12_500row_multirow_batched_fk_check_ms\": {multi_row_500_ms:.2},\n  \"t12_fk_check_batch_speedup_x\": {fk_batch_speedup:.2}\n}}"
    );
}
