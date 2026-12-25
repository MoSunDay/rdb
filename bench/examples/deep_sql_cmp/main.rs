//! Deep SQL head-to-head benchmark (`12-1`):
//! - TPC-C 4-table ACID (warehouses/districts/orders/stock) at 1/8/32/64 concurrency
//! - Complex 3-way JOIN + GROUP BY + HAVING + ORDER BY LIMIT + CTE + subquery
//! - JSON1 (`json_extract`) + composite covering index scan
//! - HTAP Row vs ORkv Columnar AVX2 & optional Turso MVCC (`--features turso-cmp`)

mod htap_turso;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use rdb::embedded::{EmbeddedDb, EmbeddedOpts, EmbeddedValue, SyncMode};
use serde_json::{json, Value as Json};

pub fn tmp_dir(tag: &str) -> PathBuf {
    let p = PathBuf::from(format!(
        "/tmp/rdb-deep-sql-rust-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

pub fn pct_stats(mut lats_ms: Vec<f64>, elapsed_s: f64, ops: u64, errors: u64) -> Json {
    lats_ms.sort_by(|a, b| a.total_cmp(b));
    let at = |p: f64| -> f64 {
        if lats_ms.is_empty() {
            return 0.0;
        }
        let idx = ((lats_ms.len() as f64) * p / 100.0).floor() as usize;
        (lats_ms[idx.min(lats_ms.len() - 1)] * 1000.0).round() / 1000.0
    };
    json!({
        "ops": ops,
        "errors": errors,
        "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0,
        "tps": if elapsed_s > 0.0 { ((ops as f64 / elapsed_s) * 10.0).round() / 10.0 } else { 0.0 },
        "p50_ms": at(50.0),
        "p95_ms": at(95.0),
        "p99_ms": at(99.0),
        "p999_ms": at(99.9),
        "max_ms": at(100.0),
    })
}

async fn seed_rdb_tpcc(db: &EmbeddedDb) {
    let c = db.connect();
    for ddl in [
        "CREATE TABLE warehouses (w_id INT PRIMARY KEY, w_name TEXT, w_ytd INT)",
        "CREATE TABLE districts (d_id INT PRIMARY KEY, d_w_id INT, d_name TEXT, d_next_o_id INT)",
        "CREATE TABLE stock (s_id INT PRIMARY KEY, s_w_id INT, s_qty INT)",
        "CREATE TABLE orders (o_id INT PRIMARY KEY, o_w_id INT, o_d_id INT, o_amount INT, o_status TEXT)",
        "CREATE INDEX idx_orders_wd ON orders (o_w_id, o_d_id)",
    ] {
        c.execute(ddl, &[]).await.unwrap();
    }
    for w in 1..=16i64 {
        c.execute(
            "INSERT INTO warehouses VALUES (?, ?, ?)",
            &[
                EmbeddedValue::Integer(w),
                EmbeddedValue::Text(format!("wh_{w}")),
                EmbeddedValue::Integer(100_000),
            ],
        )
        .await
        .unwrap();
    }
    for d in 1..=64i64 {
        c.execute(
            "INSERT INTO districts VALUES (?, ?, ?, ?)",
            &[
                EmbeddedValue::Integer(d),
                EmbeddedValue::Integer((d - 1) % 16 + 1),
                EmbeddedValue::Text(format!("d_{d}")),
                EmbeddedValue::Integer(1000),
            ],
        )
        .await
        .unwrap();
    }
    for s in 1..=256i64 {
        c.execute(
            "INSERT INTO stock VALUES (?, ?, ?)",
            &[
                EmbeddedValue::Integer(s),
                EmbeddedValue::Integer((s - 1) % 16 + 1),
                EmbeddedValue::Integer(5000),
            ],
        )
        .await
        .unwrap();
    }
}

async fn run_rdb_tpcc(sync_mode: SyncMode, tag: &str) -> Json {
    let dir = tmp_dir(&format!("tpcc_{tag}"));
    let db = Arc::new(
        EmbeddedDb::open(
            &dir,
            EmbeddedOpts {
                synchronous: sync_mode,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    seed_rdb_tpcc(&db).await;
    let oid_seq = Arc::new(AtomicU64::new(10_000));
    let mut results = serde_json::Map::new();
    for conc in [1usize, 8, 32, 64] {
        let per_worker = match (sync_mode, conc) {
            (SyncMode::Full, 1) => 60,
            (SyncMode::Full, _) => 20,
            (_, 1) => 200,
            _ => 40,
        };
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(conc);
        for wid in 0..conc {
            let db_c = Arc::clone(&db);
            let seq_c = Arc::clone(&oid_seq);
            handles.push(tokio::spawn(async move {
                let conn = db_c.connect();
                let mut lats = Vec::with_capacity(per_worker);
                let (mut ok, mut errs) = (0u64, 0u64);
                for i in 0..per_worker {
                    let s0 = Instant::now();
                    let w_id = ((wid + i) % 16 + 1) as i64;
                    let d_id = ((wid % 64) + 1) as i64;
                    let s_id = ((wid * 3 + i) % 256 + 1) as i64;
                    let o_id = seq_c.fetch_add(1, Ordering::Relaxed) as i64;
                    let res: Result<(), String> = async {
                        conn.execute("BEGIN", &[])
                            .await
                            .map_err(|e| e.to_string())?;
                        conn.execute(
                            "UPDATE stock SET s_qty = s_qty - 1 WHERE s_id = ?",
                            &[EmbeddedValue::Integer(s_id)],
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        conn.execute(
                            "UPDATE districts SET d_next_o_id = d_next_o_id + 1 WHERE d_id = ?",
                            &[EmbeddedValue::Integer(d_id)],
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        conn.execute(
                            "UPDATE warehouses SET w_ytd = w_ytd + 50 WHERE w_id = ?",
                            &[EmbeddedValue::Integer(w_id)],
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        conn.execute(
                            "INSERT INTO orders VALUES (?, ?, ?, ?, ?)",
                            &[
                                EmbeddedValue::Integer(o_id),
                                EmbeddedValue::Integer(w_id),
                                EmbeddedValue::Integer(d_id),
                                EmbeddedValue::Integer(50),
                                EmbeddedValue::Text("NEW".into()),
                            ],
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        conn.execute("COMMIT", &[])
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok(())
                    }
                    .await;
                    match res {
                        Ok(()) => {
                            ok += 1;
                            lats.push(s0.elapsed().as_secs_f64() * 1000.0);
                        }
                        Err(_) => {
                            let _ = conn.execute("ROLLBACK", &[]).await;
                            errs += 1;
                        }
                    }
                }
                (lats, ok, errs)
            }));
        }
        let (mut all_lats, mut ok_total, mut err_total) = (Vec::new(), 0u64, 0u64);
        for h in handles {
            let (ls, ok, er) = h.await.unwrap();
            all_lats.extend(ls);
            ok_total += ok;
            err_total += er;
        }
        results.insert(
            format!("c{conc}"),
            pct_stats(all_lats, t0.elapsed().as_secs_f64(), ok_total, err_total),
        );
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    Json::Object(results)
}

async fn run_rdb_complex_json_and_proto() -> (Json, Json, Json) {
    let dir = tmp_dir("complex_json");
    let db = EmbeddedDb::open(
        &dir,
        EmbeddedOpts {
            synchronous: SyncMode::Normal,
            ..Default::default()
        },
    )
    .unwrap();
    let c = db.connect();
    seed_rdb_tpcc(&db).await;
    c.execute("BEGIN", &[]).await.unwrap();
    for i in 1..=5000i64 {
        c.execute(
            "INSERT INTO orders VALUES (?, ?, ?, ?, ?)",
            &[
                EmbeddedValue::Integer(i),
                EmbeddedValue::Integer((i % 16) + 1),
                EmbeddedValue::Integer((i % 64) + 1),
                EmbeddedValue::Integer((i % 500) + 10),
                EmbeddedValue::Text(if i % 3 == 0 {
                    "PAID".into()
                } else {
                    "NEW".into()
                }),
            ],
        )
        .await
        .unwrap();
    }
    c.execute("COMMIT", &[]).await.unwrap();

    let complex_sql =
        "WITH paid AS (SELECT o_w_id, o_d_id, o_amount FROM orders WHERE o_status = 'PAID') \
        SELECT w.w_name, d.d_name, COUNT(*) AS cnt, SUM(p.o_amount) AS total_amt \
        FROM paid p JOIN warehouses w ON p.o_w_id = w.w_id JOIN districts d ON p.o_d_id = d.d_id \
        WHERE p.o_amount > (SELECT AVG(o_amount) FROM orders) \
        GROUP BY w.w_name, d.d_name HAVING COUNT(*) >= 3 ORDER BY total_amt DESC LIMIT 10";
    let mut clats = Vec::with_capacity(20);
    let ct0 = Instant::now();
    for _ in 0..20 {
        let s0 = Instant::now();
        assert!(!c.query(complex_sql, &[]).await.unwrap().rows.is_empty());
        clats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let complex_json = pct_stats(clats, ct0.elapsed().as_secs_f64(), 20, 0);

    c.execute(
        "CREATE TABLE events (id INT PRIMARY KEY, tenant_id INT, score INT, doc TEXT)",
        &[],
    )
    .await
    .unwrap();
    c.execute("CREATE INDEX idx_ev_ts ON events (tenant_id, score)", &[])
        .await
        .unwrap();
    c.execute("BEGIN", &[]).await.unwrap();
    for i in 1..=5000i64 {
        let tier = if i % 4 == 0 { "pro" } else { "std" };
        let doc = format!(
            "{{\"tier\":\"{tier}\",\"score\":{},\"tags\":[\"a\",\"t{}\"]}}",
            i % 100,
            i % 5
        );
        c.execute(
            "INSERT INTO events VALUES (?, ?, ?, ?)",
            &[
                EmbeddedValue::Integer(i),
                EmbeddedValue::Integer(i % 10),
                EmbeddedValue::Integer(i % 100),
                EmbeddedValue::Text(doc),
            ],
        )
        .await
        .unwrap();
    }
    c.execute("COMMIT", &[]).await.unwrap();

    let (mut jlats, jt0) = (Vec::with_capacity(20), Instant::now());
    for _ in 0..20 {
        let s0 = Instant::now();
        assert!(!c.query("SELECT json_extract(doc, '$.tier') AS t, COUNT(*), SUM(score) FROM events WHERE tenant_id = 3 AND score >= 50 GROUP BY t", &[]).await.unwrap().rows.is_empty());
        jlats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let (mut ilats, it0) = (Vec::with_capacity(50), Instant::now());
    for _ in 0..50 {
        let s0 = Instant::now();
        assert!(!c
            .query(
                "SELECT id, score FROM events WHERE tenant_id = 3 AND score >= 80",
                &[]
            )
            .await
            .unwrap()
            .rows
            .is_empty());
        ilats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let json_res = json!({
        "json_extract_group_by": pct_stats(jlats, jt0.elapsed().as_secs_f64(), 20, 0),
        "composite_index_range": pct_stats(ilats, it0.elapsed().as_secs_f64(), 50, 0),
    });

    let (mut plats, pt0) = (Vec::with_capacity(500), Instant::now());
    for i in 1..=500i64 {
        let s0 = Instant::now();
        let _ = c
            .query(
                "SELECT o_amount FROM orders WHERE o_id = ?",
                &[EmbeddedValue::Integer((i % 5000) + 1)],
            )
            .await
            .unwrap();
        plats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let proto_emb = pct_stats(plats, pt0.elapsed().as_secs_f64(), 500, 0);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    (complex_json, json_res, proto_emb)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    let tpcc_full = run_rdb_tpcc(SyncMode::Full, "full").await;
    let tpcc_normal = run_rdb_tpcc(SyncMode::Normal, "normal").await;
    let (complex_q, json_q, proto_emb) = run_rdb_complex_json_and_proto().await;
    let htap_200k = htap_turso::run_htap_row_vs_columnar(200_000).await;
    let htap_500k = htap_turso::run_htap_row_vs_columnar(500_000).await;
    let turso_mvcc = htap_turso::run_turso_mvcc_suite().await;
    let out = json!({
        "rdb_orkv_embedded": {
            "tpcc_4table_acid_full_fsync": tpcc_full,
            "tpcc_4table_acid_normal_periodic": tpcc_normal,
            "complex_3way_join_cte_subquery": complex_q,
            "json1_and_composite_index": json_q,
            "protocol_embedded_point_read": proto_emb,
        },
        "htap_row_vs_columnar": { "rows_200k": htap_200k, "rows_500k": htap_500k },
        "turso_mvcc": turso_mvcc,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
