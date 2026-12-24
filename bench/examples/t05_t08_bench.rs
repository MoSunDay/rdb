//! Release micro-benchmark quantifying 10-2 (T05–T08):
//! - T05/T07: 500-PK batch lookup (`WHERE id IN (...)`) & single-col `UNIQUE` point lookup
//!   on a 100,000-row table vs full-table SeqScan.
//! - T08: 150,000 symbols JOIN 9,000 files with `LOWER(s.name) LIKE LOWER('%handle%')`
//!   (mirroring 244MB code-grapher `symbols::search`).

use std::time::Instant;

use rdb::embedded::{EmbeddedDb, EmbeddedOpts};

fn median_ms(samples: &mut [f64]) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

#[tokio::main]
async fn main() {
    let dir = std::env::temp_dir().join(format!("rdb-bench-10-2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = EmbeddedDb::open(&dir, EmbeddedOpts::default()).expect("open db");
    let conn = db.connect();

    // 1. Seed 9,000 files & 150,000 symbols (mirrors 244MB code-grapher scale)
    conn.execute_batch(
        "CREATE TABLE files (id BIGINT PRIMARY KEY, repo_id BIGINT, rel_path VARCHAR(128));\
         CREATE TABLE symbols (id BIGINT PRIMARY KEY, repo_id BIGINT, file_id BIGINT, code_key VARCHAR(64) UNIQUE, name VARCHAR(128), qual_path VARCHAR(256));\
         CREATE INDEX idx_sym_repo ON symbols (repo_id);",
    )
    .await
    .expect("ddl");

    const N_FILES: usize = 9_000;
    const N_SYMS: usize = 150_000;

    for start in (0..N_FILES).step_by(1500) {
        let end = (start + 1500).min(N_FILES);
        let mut sql = String::with_capacity((end - start) * 44 + 64);
        sql.push_str("INSERT INTO files (id, repo_id, rel_path) VALUES ");
        for i in start..end {
            if i > start {
                sql.push(',');
            }
            sql.push_str(&format!("({},5,'src/mod_{}/file_{}.rs')", i + 1, i % 64, i));
        }
        conn.execute(&sql, &[]).await.expect("seed files");
    }

    for start in (0..N_SYMS).step_by(2000) {
        let end = (start + 2000).min(N_SYMS);
        let mut sql = String::with_capacity((end - start) * 96 + 64);
        sql.push_str(
            "INSERT INTO symbols (id, repo_id, file_id, code_key, name, qual_path) VALUES ",
        );
        for i in start..end {
            if i > start {
                sql.push(',');
            }
            let fid = (i % N_FILES) + 1;
            let name = if i % 190 == 0 {
                format!("HandleRequest_{i}")
            } else {
                format!("compute_node_{i}")
            };
            sql.push_str(&format!(
                "({},5,{},'ck_{}','{}','pkg::mod_{}::{}')",
                i + 1,
                fid,
                i + 1,
                name,
                i % 64,
                name
            ));
        }
        conn.execute(&sql, &[]).await.expect("seed syms");
    }

    // Bench T05+T07: 500-PK batch lookup (`WHERE id IN (...)`) vs SeqScan baseline
    let in_list: String = (1..=500)
        .map(|k| (k * 290).to_string())
        .collect::<Vec<_>>()
        .join(",");
    let in_sql = format!("SELECT id, name FROM symbols WHERE id IN ({in_list})");

    let mut mget_500_ms = Vec::new();
    for _ in 0..9 {
        let t0 = Instant::now();
        let r = conn.query(&in_sql, &[]).await.expect("500-pk IN");
        assert_eq!(r.rows.len(), 500);
        mget_500_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // Baseline comparison: full-table SeqScan of 150k rows (old scan_pk > 64 fallback)
    let mut seq_150k_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let r = conn
            .query(
                "SELECT id, name FROM symbols WHERE id % 290 = 0 AND id <= 145000",
                &[],
            )
            .await
            .expect("seq baseline");
        assert_eq!(r.rows.len(), 500);
        seq_150k_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // Bench T07: single-column UNIQUE index point lookup
    let mut uq_point_us = Vec::new();
    for k in 0..200 {
        let q = format!(
            "SELECT id, name FROM symbols WHERE code_key = 'ck_{}'",
            1000 + k * 500
        );
        let t0 = Instant::now();
        let r = conn.query(&q, &[]).await.expect("uq point");
        assert_eq!(r.rows.len(), 1);
        uq_point_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }

    // Bench T08: 150k symbols JOIN 9k files with LOWER(s.name) LIKE LOWER('%handle%')
    let search_sql = "SELECT s.id, s.name, f.rel_path \
                      FROM symbols s INNER JOIN files f ON f.id = s.file_id \
                      WHERE s.repo_id = 5 AND LOWER(s.name) LIKE LOWER('%handle%') \
                      ORDER BY s.id LIMIT 50";
    let mut search_ms = Vec::new();
    for _ in 0..7 {
        let t0 = Instant::now();
        let r = conn.query(search_sql, &[]).await.expect("search join");
        assert_eq!(r.rows.len(), 50);
        search_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    let mget_ms = median_ms(&mut mget_500_ms);
    let seq_ms = median_ms(&mut seq_150k_ms);
    let uq_us = median_ms(&mut uq_point_us);
    let sym_search_ms = median_ms(&mut search_ms);

    println!(
        "{{\n\
         \x20 \"benchmark\": \"10-2-T05-T08-index-join-like\",\n\
         \x20 \"rows_symbols\": {N_SYMS},\n\
         \x20 \"rows_files\": {N_FILES},\n\
         \x20 \"t05_t07_500pk_batch_lookup\": {{\n\
         \x20   \"baseline_seqscan_150k_ms\": {seq_ms:.2},\n\
         \x20   \"mget_500pk_ms\": {mget_ms:.2},\n\
         \x20   \"speedup_x\": {:.2}\n\
         \x20 }},\n\
         \x20 \"t07_unique_index_point_us\": {uq_us:.1},\n\
         \x20 \"t08_symbols_search_lower_like_join_files\": {{\n\
         \x20   \"before_244mb_baseline_ms\": 488.0,\n\
         \x20   \"after_t06_t08_ms\": {sym_search_ms:.2},\n\
         \x20   \"speedup_vs_488ms_x\": {:.2}\n\
         \x20 }}\n\
         }}",
        seq_ms / mget_ms.max(0.001),
        488.0 / sym_search_ms.max(0.001),
    );

    drop(conn);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
