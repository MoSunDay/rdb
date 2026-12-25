//! HTAP Row vs ORkv Columnar AVX2 & optional Turso MVCC suite (`12-1`).

#[cfg(feature = "turso-cmp")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "turso-cmp")]
use std::sync::Arc;
use std::time::Instant;

use orkv_columnar::{
    htap_aggregate, htap_ingest_segment_file, open_htap_table, write_segment_v2, AggOp, AggQuery,
    ColDef, ColType, ColumnBatch, ColumnVector, SegmentWriteOptions, TableSchema as ColSchema,
};
use orkv_io::{new_io_engine, IoMode};
use rdb::embedded::{EmbeddedDb, EmbeddedOpts, EmbeddedValue, SyncMode};
use serde_json::{json, Value as Json};

use super::{pct_stats, tmp_dir};

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

pub async fn run_htap_row_vs_columnar(n_rows: usize) -> Json {
    let dir_row = tmp_dir(&format!("htap_row_{n_rows}"));
    let rss_r0 = rss_kib();
    let db = EmbeddedDb::open(
        &dir_row,
        EmbeddedOpts {
            synchronous: SyncMode::Off,
            ..Default::default()
        },
    )
    .unwrap();
    let c = db.connect();
    c.execute(
        "CREATE TABLE fact_row (id INT PRIMARY KEY, region_id INT, cat_id INT, amount INT)",
        &[],
    )
    .await
    .unwrap();
    let cols: Vec<String> = ["id", "region_id", "cat_id", "amount"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let chunk = 5000usize;
    let mut id = 1i64;
    while (id as usize) <= n_rows {
        let end = (id as usize + chunk - 1).min(n_rows) as i64;
        let mut rows = Vec::with_capacity((end - id + 1) as usize);
        for k in id..=end {
            rows.push(vec![
                EmbeddedValue::Integer(k),
                EmbeddedValue::Integer(k % 16),
                EmbeddedValue::Integer(k % 8),
                EmbeddedValue::Integer((k % 1000) + 1),
            ]);
        }
        c.bulk_insert_rows("fact_row", &cols, rows).await.unwrap();
        id = end + 1;
    }
    let (mut rlats, rt0) = (Vec::with_capacity(5), Instant::now());
    for _ in 0..5 {
        let s0 = Instant::now();
        let r = c
            .query(
                "SELECT region_id, COUNT(*), SUM(amount) FROM fact_row GROUP BY region_id",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(r.rows.len(), 16);
        rlats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let rss_r1 = rss_kib();
    drop(db);
    let _ = std::fs::remove_dir_all(&dir_row);

    let dir_col = tmp_dir(&format!("htap_col_{n_rows}"));
    let rss_c0 = rss_kib();
    let schema = ColSchema {
        table_id: 1,
        pk_col_idx: 0,
        columns: vec![
            ColDef {
                name: "id".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: false,
            },
            ColDef {
                name: "region_id".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: false,
            },
            ColDef {
                name: "cat_id".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: false,
            },
            ColDef {
                name: "amount".into(),
                col_type: ColType::Int64,
                nullable: false,
                bloom_filter: false,
            },
        ],
    };
    let io = new_io_engine(IoMode::default());
    let htap = open_htap_table(
        io.clone(),
        &dir_col.join("htap"),
        schema.clone(),
        SegmentWriteOptions::default(),
        65_536,
    )
    .unwrap();
    let valid = vec![true; n_rows];
    let batch = ColumnBatch {
        num_rows: n_rows,
        columns: vec![
            ColumnVector::Int64 {
                data: (1..=n_rows as i64).collect(),
                valid: valid.clone(),
            },
            ColumnVector::Int64 {
                data: (1..=n_rows as i64).map(|k| k % 16).collect(),
                valid: valid.clone(),
            },
            ColumnVector::Int64 {
                data: (1..=n_rows as i64).map(|k| k % 8).collect(),
                valid: valid.clone(),
            },
            ColumnVector::Int64 {
                data: (1..=n_rows as i64).map(|k| (k % 1000) + 1).collect(),
                valid,
            },
        ],
    };
    let seg = dir_col.join("seg_1.orcol");
    write_segment_v2(
        &io,
        &seg,
        1,
        &schema,
        &batch,
        &SegmentWriteOptions::default(),
    )
    .unwrap();
    htap_ingest_segment_file(&htap, &seg, None).unwrap();
    let q = AggQuery {
        filters: vec![],
        group_by: vec![1],
        aggs: vec![AggOp::CountAll, AggOp::Sum(3)],
    };
    let (mut clats, ct0, mut avx2) = (Vec::with_capacity(10), Instant::now(), false);
    for _ in 0..10 {
        let s0 = Instant::now();
        let (rows, st) = htap_aggregate(&htap, &q).unwrap();
        assert_eq!(rows.len(), 16);
        avx2 = st.avx2_used;
        clats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let rss_c1 = rss_kib();
    drop(htap);
    let _ = std::fs::remove_dir_all(&dir_col);

    let row_st = pct_stats(rlats, rt0.elapsed().as_secs_f64(), 5, 0);
    let col_st = pct_stats(clats, ct0.elapsed().as_secs_f64(), 10, 0);
    let speedup = row_st["p50_ms"].as_f64().unwrap_or(1.0)
        / col_st["p50_ms"].as_f64().unwrap_or(1.0).max(0.001);
    json!({
        "rows": n_rows,
        "row_engine": { "stats": row_st, "rss_delta_mib": ((rss_r1.saturating_sub(rss_r0)) as f64 / 1024.0 * 10.0).round() / 10.0 },
        "columnar_avx2": { "stats": col_st, "avx2_used": avx2, "rss_delta_mib": ((rss_c1.saturating_sub(rss_c0)) as f64 / 1024.0 * 10.0).round() / 10.0 },
        "columnar_speedup_x": (speedup * 100.0).round() / 100.0
    })
}

#[cfg(feature = "turso-cmp")]
pub async fn run_turso_mvcc_suite() -> Json {
    let dir = tmp_dir("turso_mvcc");
    let path = dir.join("bench.db");
    let db = Arc::new(
        turso::Builder::new_local(path.to_str().unwrap())
            .build()
            .await
            .unwrap(),
    );
    let c = db.connect().unwrap();
    let _ = c.busy_timeout(std::time::Duration::from_secs(5));
    let _ = c.pragma_update("journal_mode", "'mvcc'").await;
    let _ = c.pragma_update("synchronous", "FULL").await;
    for ddl in [
        "CREATE TABLE warehouses (w_id INT PRIMARY KEY, w_name TEXT, w_ytd INT)",
        "CREATE TABLE districts (d_id INT PRIMARY KEY, d_w_id INT, d_name TEXT, d_next_o_id INT)",
        "CREATE TABLE stock (s_id INT PRIMARY KEY, s_w_id INT, s_qty INT)",
        "CREATE TABLE orders (o_id INT PRIMARY KEY, o_w_id INT, o_d_id INT, o_amount INT, o_status TEXT)",
        "CREATE INDEX idx_orders_wd ON orders (o_w_id, o_d_id)",
        "CREATE TABLE events (id INT PRIMARY KEY, tenant_id INT, score INT, doc TEXT)",
        "CREATE INDEX idx_ev_ts ON events (tenant_id, score)",
    ] {
        c.execute(ddl, ()).await.unwrap();
    }
    c.execute("BEGIN", ()).await.unwrap();
    for w in 1..=16i64 {
        c.execute(
            &format!("INSERT INTO warehouses VALUES ({w}, 'wh_{w}', 100000)"),
            (),
        )
        .await
        .unwrap();
    }
    for d in 1..=64i64 {
        c.execute(
            &format!(
                "INSERT INTO districts VALUES ({d}, {}, 'd_{d}', 1000)",
                (d - 1) % 16 + 1
            ),
            (),
        )
        .await
        .unwrap();
    }
    for s in 1..=256i64 {
        c.execute(
            &format!("INSERT INTO stock VALUES ({s}, {}, 5000)", (s - 1) % 16 + 1),
            (),
        )
        .await
        .unwrap();
    }
    for i in 1..=5000i64 {
        let st = if i % 3 == 0 { "PAID" } else { "NEW" };
        c.execute(
            &format!(
                "INSERT INTO orders VALUES ({i}, {}, {}, {}, '{st}')",
                (i % 16) + 1,
                (i % 64) + 1,
                (i % 500) + 10
            ),
            (),
        )
        .await
        .unwrap();
        let tier = if i % 4 == 0 { "pro" } else { "std" };
        let doc = format!(
            "{{\"tier\":\"{tier}\",\"score\":{},\"tags\":[\"a\",\"t{}\"]}}",
            i % 100,
            i % 5
        );
        c.execute(
            &format!(
                "INSERT INTO events VALUES ({i}, {}, {}, '{doc}')",
                i % 10,
                i % 100
            ),
            (),
        )
        .await
        .unwrap();
    }
    c.execute("COMMIT", ()).await.unwrap();

    let complex_sql =
        "WITH paid AS (SELECT o_w_id, o_d_id, o_amount FROM orders WHERE o_status = 'PAID') \
        SELECT w.w_name, d.d_name, COUNT(*) AS cnt, SUM(p.o_amount) AS total_amt \
        FROM paid p JOIN warehouses w ON p.o_w_id = w.w_id JOIN districts d ON p.o_d_id = d.d_id \
        WHERE p.o_amount > (SELECT AVG(o_amount) FROM orders) \
        GROUP BY w.w_name, d.d_name HAVING COUNT(*) >= 3 ORDER BY total_amt DESC LIMIT 10";
    let (mut clats, ct0) = (Vec::new(), Instant::now());
    for _ in 0..20 {
        let s0 = Instant::now();
        let mut rs = c.query(complex_sql, ()).await.unwrap();
        while rs.next().await.unwrap().is_some() {}
        clats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let (mut jlats, jt0) = (Vec::new(), Instant::now());
    for _ in 0..20 {
        let s0 = Instant::now();
        let mut rs = c.query("SELECT json_extract(doc, '$.tier') AS t, COUNT(*), SUM(score) FROM events WHERE tenant_id = 3 AND score >= 50 GROUP BY t", ()).await.unwrap();
        while rs.next().await.unwrap().is_some() {}
        jlats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }

    let (mut ilats, it0) = (Vec::new(), Instant::now());
    for _ in 0..50 {
        let s0 = Instant::now();
        let mut rs = c
            .query(
                "SELECT id, score FROM events WHERE tenant_id = 3 AND score >= 80",
                (),
            )
            .await
            .unwrap();
        while rs.next().await.unwrap().is_some() {}
        ilats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let oid_seq = Arc::new(AtomicU64::new(20_000));
    let mut tpcc = serde_json::Map::new();
    for conc in [1usize, 8, 32, 64] {
        let per_w = if conc == 1 { 60 } else { 20 };
        let t0 = Instant::now();
        let mut hs = Vec::new();
        for wid in 0..conc {
            let db_c = Arc::clone(&db);
            let seq_c = Arc::clone(&oid_seq);
            hs.push(tokio::spawn(async move {
                let conn = db_c.connect().unwrap();
                let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
                let (mut lats, mut ok, mut er) = (Vec::new(), 0u64, 0u64);
                for i in 0..per_w {
                    let s0 = Instant::now();
                    let (w, d, s) = ((wid + i) % 16 + 1, (wid % 64) + 1, (wid * 3 + i) % 256 + 1);
                    let o = seq_c.fetch_add(1, Ordering::Relaxed);
                    let r: Result<(), String> = async {
                        conn.execute("BEGIN CONCURRENT", ()).await.map_err(|e| e.to_string())?;
                        conn.execute(&format!("UPDATE stock SET s_qty = s_qty - 1 WHERE s_id = {s}"), ()).await.map_err(|e| e.to_string())?;
                        conn.execute(&format!("UPDATE districts SET d_next_o_id = d_next_o_id + 1 WHERE d_id = {d}"), ()).await.map_err(|e| e.to_string())?;
                        conn.execute(&format!("UPDATE warehouses SET w_ytd = w_ytd + 50 WHERE w_id = {w}"), ()).await.map_err(|e| e.to_string())?;
                        conn.execute(&format!("INSERT INTO orders VALUES ({o}, {w}, {d}, 50, 'NEW')"), ()).await.map_err(|e| e.to_string())?;
                        conn.execute("COMMIT", ()).await.map_err(|e| e.to_string())?;
                        Ok(())
                    }.await;
                    match r {
                        Ok(()) => { ok += 1; lats.push(s0.elapsed().as_secs_f64() * 1000.0); }
                        Err(_) => { let _ = conn.execute("ROLLBACK", ()).await; er += 1; }
                    }
                }
                (lats, ok, er)
            }));
        }
        let (mut all, mut ok, mut er) = (Vec::new(), 0, 0);
        for h in hs {
            let (l, o, e) = h.await.unwrap();
            all.extend(l);
            ok += o;
            er += e;
        }
        tpcc.insert(
            format!("c{conc}"),
            pct_stats(all, t0.elapsed().as_secs_f64(), ok, er),
        );
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    json!({
        "sync_policy": "turso_mvcc_default",
        "tpcc_4table_acid": tpcc,
        "complex_3way_join_cte_subquery": pct_stats(clats, ct0.elapsed().as_secs_f64(), 20, 0),
        "json1_extract_group_by": pct_stats(jlats, jt0.elapsed().as_secs_f64(), 20, 0),
        "composite_index_range": pct_stats(ilats, it0.elapsed().as_secs_f64(), 50, 0),
    })
}

#[cfg(not(feature = "turso-cmp"))]
pub async fn run_turso_mvcc_suite() -> Json {
    json!({ "skipped": "build with --features turso-cmp" })
}
