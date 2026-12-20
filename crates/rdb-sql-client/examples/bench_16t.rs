//! 16-thread in-process micro-benchmark for `rdb::embedded` (via `rdb-sql-client`)
//! using the identical schema, key range, and splitmix64 key distribution as
//! `bench/src/turso_cmp.rs` (`turso-mvcc` comparison).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb_sql_client::{params, RdbDatabase};

fn op_rand(client_id: usize, op: u64) -> u64 {
    let mut z = (client_id as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(op.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        .wrapping_add(0x94d0_49bb_1331_11eb);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn rand_pk(key_range: u64, client_id: usize, op: u64) -> i64 {
    (op_rand(client_id, op) % key_range.max(1) + 1) as i64
}

fn disjoint_pk(key_range: u64, clients: usize, client_id: usize, op: u64) -> i64 {
    let stride = clients.max(1) as u64;
    let slot_count = (key_range / stride).max(1);
    let idx = (op_rand(client_id, op) % slot_count) * stride + (client_id as u64 % stride);
    (idx % key_range + 1) as i64
}

fn percentile(sorted: &[u64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
}

async fn run_phase(
    db: &RdbDatabase,
    label: &str,
    clients: usize,
    key_range: u64,
    duration: Duration,
    write_pct: u8,
) {
    let ok_ops = Arc::new(AtomicU64::new(0));
    let err_ops = Arc::new(AtomicU64::new(0));
    let deadline = Instant::now() + duration;
    let started = Instant::now();
    let mut handles = Vec::with_capacity(clients);

    for cid in 0..clients {
        let db_c = db.clone();
        let ok = Arc::clone(&ok_ops);
        let err = Arc::clone(&err_ops);
        handles.push(tokio::spawn(async move {
            let conn = db_c.connect().expect("connect");
            let mut lats = Vec::with_capacity(8192);
            let mut op = 0u64;
            while Instant::now() < deadline {
                op += 1;
                let t0 = Instant::now();
                let is_write =
                    write_pct == 100 || (write_pct > 0 && (op % 100) < u64::from(write_pct));
                let res = if is_write {
                    let pk = disjoint_pk(key_range, clients, cid, op);
                    conn.execute(
                        "UPDATE bench_emb SET c2 = ? WHERE pk = ?",
                        params![op as i64, pk],
                    )
                    .await
                    .map(|_| ())
                } else {
                    let pk = rand_pk(key_range, cid, op);
                    conn.query_row("SELECT pk, c1, c2 FROM bench_emb WHERE pk = ?", params![pk])
                        .await
                        .map(|_| ())
                };
                match res {
                    Ok(()) => {
                        ok.fetch_add(1, Ordering::Relaxed);
                        if lats.len() < 20_000 {
                            lats.push(t0.elapsed().as_micros() as u64);
                        }
                    }
                    Err(_) => {
                        err.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            lats
        }));
    }

    let mut all_lats = Vec::new();
    for h in handles {
        all_lats.extend(h.await.expect("join"));
    }
    let elapsed = started.elapsed().as_secs_f64();
    let ok = ok_ops.load(Ordering::Relaxed);
    let errs = err_ops.load(Ordering::Relaxed);
    all_lats.sort_unstable();
    println!(
        "rdb::embedded | {label:<16} | clients={clients} | dur={elapsed:.2}s | ok={ok} | err={errs} | qps={:.1} | p50={:.3}ms | p99={:.3}ms",
        ok as f64 / elapsed,
        percentile(&all_lats, 0.50),
        percentile(&all_lats, 0.99),
    );
}

#[tokio::main]
async fn main() {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| format!("/tmp/rdb-emb-bench16-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let key_range: u64 = 1_000;
    let clients: usize = 16;
    let duration = Duration::from_secs(5);

    let db = RdbDatabase::open_local(&dir).expect("open_local");
    let conn = db.connect().expect("connect");
    conn.execute_batch("CREATE TABLE bench_emb (pk INTEGER PRIMARY KEY, c1 TEXT, c2 INTEGER);")
        .await
        .expect("ddl");

    let mut vals = Vec::with_capacity(key_range as usize);
    for pk in 1..=key_range {
        vals.push(format!("({pk}, 'payload-{pk:06}', 0)"));
    }
    for chunk in vals.chunks(250) {
        let sql = format!(
            "INSERT INTO bench_emb (pk, c1, c2) VALUES {}",
            chunk.join(",")
        );
        conn.execute(&sql, ()).await.expect("seed batch");
    }

    run_phase(&db, "point_read_100", clients, key_range, duration, 0).await;
    run_phase(&db, "disjoint_write", clients, key_range, duration, 100).await;
    run_phase(&db, "mixed_80r_20w", clients, key_range, duration, 20).await;

    drop(conn);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
