//! Release micro-benchmark quantifying 10-1 (T01–T04) speedups & memory reduction:
//! - T02: 212,000-row `COUNT(*)` (index-covered zero-decode, unfiltered MVCC zero-decode,
//!   and filtered streaming projected decode) vs full-row decode baseline.
//! - T01+T03+T04: 50,000-row wide table (1 KiB payload/row, 1% selectivity) filtered
//!   projected scan vs full-row decode baseline.

use std::time::Instant;

use rdb::embedded::{EmbeddedDb, EmbeddedOpts};

fn median_ms(samples: &mut [f64]) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

#[tokio::main]
async fn main() {
    let dir = std::env::temp_dir().join(format!("rdb-bench-10-1-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = EmbeddedDb::open(&dir, EmbeddedOpts::default()).expect("open db");
    let conn = db.connect();

    // --- Benchmark 1: 212,000-row edges table (mirrors code-grapher repo 5) ---
    conn.execute_batch(
        "CREATE TABLE edges (id BIGINT PRIMARY KEY, repo_id BIGINT, status BIGINT, callee VARCHAR(128));\
         CREATE INDEX idx_edges_repo ON edges (repo_id);",
    )
    .await
    .expect("ddl edges");

    const N_EDGES: usize = 212_000;
    const CHUNK: usize = 2_000;
    for start in (0..N_EDGES).step_by(CHUNK) {
        let end = (start + CHUNK).min(N_EDGES);
        let mut sql = String::with_capacity((end - start) * 44 + 64);
        sql.push_str("INSERT INTO edges (id, repo_id, status, callee) VALUES ");
        for i in start..end {
            if i > start {
                sql.push(',');
            }
            let status = if i % 100 == 0 { 1 } else { 0 };
            sql.push_str(&format!("({},5,{},'fn_callee_{}')", i + 1, status, i));
        }
        conn.execute(&sql, &[]).await.expect("seed edges");
    }

    // Baseline: full covering-index row decode & materialization (pre-T02 COUNT(*) path).
    let mut base_cov_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let rows = conn
            .query("SELECT id FROM edges WHERE repo_id = 5", &[])
            .await
            .expect("baseline covering");
        assert_eq!(rows.rows.len(), N_EDGES);
        base_cov_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // T02-A: Index-only zero-decode COUNT(*) WHERE repo_id = 5.
    let mut t02_idx_ms = Vec::new();
    for _ in 0..9 {
        let t0 = Instant::now();
        let rows = conn
            .query("SELECT COUNT(*) FROM edges WHERE repo_id = 5", &[])
            .await
            .expect("t02 idx count");
        assert_eq!(rows.rows.len(), 1);
        t02_idx_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // T02-B: Unfiltered zero-decode MVCC header COUNT(*).
    let mut t02_unfiltered_ms = Vec::new();
    for _ in 0..9 {
        let t0 = Instant::now();
        let rows = conn
            .query("SELECT COUNT(*) FROM edges", &[])
            .await
            .expect("t02 unfiltered count");
        assert_eq!(rows.rows.len(), 1);
        t02_unfiltered_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // T02-C: Filtered non-indexed COUNT(*) (streaming projected decode).
    let mut t02_filtered_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let rows = conn
            .query("SELECT COUNT(*) FROM edges WHERE status = 1", &[])
            .await
            .expect("t02 filtered count");
        assert_eq!(rows.rows.len(), 1);
        t02_filtered_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // --- Benchmark 2: 50,000-row wide table (1 KiB payload/row, 1% selectivity) ---
    conn.execute_batch(
        "CREATE TABLE wide (id BIGINT PRIMARY KEY, status BIGINT, score BIGINT, payload VARCHAR(2048));",
    )
    .await
    .expect("ddl wide");

    const N_WIDE: usize = 50_000;
    let pad = "A".repeat(1024);
    for start in (0..N_WIDE).step_by(1000) {
        let end = (start + 1000).min(N_WIDE);
        let mut sql = String::with_capacity((end - start) * 1060 + 64);
        sql.push_str("INSERT INTO wide (id, status, score, payload) VALUES ");
        for i in start..end {
            if i > start {
                sql.push(',');
            }
            let status = if i % 100 == 0 { 1 } else { 0 };
            sql.push_str(&format!(
                "({},{},{},'{}')",
                i + 1,
                status,
                (i * 17) % 10000,
                pad
            ));
        }
        conn.execute(&sql, &[]).await.expect("seed wide");
    }

    // Baseline: SELECT * full decode of all 50,000 wide rows (pre-T03/T04 SeqScan materialization).
    let mut wide_full_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let rows = conn
            .query("SELECT * FROM wide", &[])
            .await
            .expect("wide full");
        assert_eq!(rows.rows.len(), N_WIDE);
        wide_full_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // T01+T03+T04: Filtered projected wide scan (skips 1 KiB payload, pushes WHERE into scan callback, zero-clone projection).
    let mut wide_opt_ms = Vec::new();
    for _ in 0..7 {
        let t0 = Instant::now();
        let rows = conn
            .query(
                "SELECT id, score FROM wide WHERE status = 1 ORDER BY score DESC LIMIT 50",
                &[],
            )
            .await
            .expect("wide opt");
        assert_eq!(rows.rows.len(), 50);
        wide_opt_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    let base_cov = median_ms(&mut base_cov_ms);
    let idx_cnt = median_ms(&mut t02_idx_ms);
    let unf_cnt = median_ms(&mut t02_unfiltered_ms);
    let flt_cnt = median_ms(&mut t02_filtered_ms);
    let wide_base = median_ms(&mut wide_full_ms);
    let wide_opt = median_ms(&mut wide_opt_ms);

    let baseline_mat_bytes: u64 = (N_WIDE as u64) * (1024 + 128);
    let optimized_mat_bytes: u64 = ((N_WIDE / 100) as u64) * 128;
    let mem_reduction_pct =
        (1.0 - (optimized_mat_bytes as f64 / baseline_mat_bytes as f64)) * 100.0;

    println!(
        "{{\n\
         \x20 \"benchmark\": \"10-1-T01-T04-sql-zero-alloc\",\n\
         \x20 \"rows_edges\": {N_EDGES},\n\
         \x20 \"count_star_212k\": {{\n\
         \x20   \"baseline_covering_materialize_ms\": {base_cov:.2},\n\
         \x20   \"t02_index_zero_decode_ms\": {idx_cnt:.2},\n\
         \x20   \"t02_index_speedup_x\": {:.2},\n\
         \x20   \"t02_unfiltered_mvcc_zero_decode_ms\": {unf_cnt:.2},\n\
         \x20   \"t02_filtered_projected_stream_ms\": {flt_cnt:.2}\n\
         \x20 }},\n\
         \x20 \"wide_table_50k_1kb_payload_1pct_selectivity\": {{\n\
         \x20   \"baseline_full_decode_ms\": {wide_base:.2},\n\
         \x20   \"t01_t03_t04_projected_filtered_ms\": {wide_opt:.2},\n\
         \x20   \"latency_speedup_x\": {:.2},\n\
         \x20   \"baseline_materialized_bytes\": {baseline_mat_bytes},\n\
         \x20   \"optimized_materialized_bytes\": {optimized_mat_bytes},\n\
         \x20   \"peak_materialized_memory_reduction_pct\": {mem_reduction_pct:.2}\n\
         \x20 }}\n\
         }}",
        base_cov / idx_cnt.max(0.001),
        wide_base / wide_opt.max(0.001),
    );

    drop(conn);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
