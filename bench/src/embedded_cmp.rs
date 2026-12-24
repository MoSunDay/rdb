//! Direct `rdb::embedded` (ORkv LocalBypass) SQL comparison harness (`06-3`).
//! Uses the exact same schema, concurrency, and splitmix64 distribution as `turso_cmp.rs`.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb::embedded::{EmbeddedConn, EmbeddedDb, EmbeddedOpts, EmbeddedValue};

use crate::cli::{Config, Workload};
use crate::client::{push_sample, ClientStats};
use crate::ha_cmp;

const WARMUP_OPS: u64 = 50;
const INSERT_BATCH: usize = 500;

pub(crate) fn op_rand(client_id: usize, op: u64) -> u64 {
    let mut z = (client_id as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(op.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        .wrapping_add(0x94d0_49bb_1331_11eb);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn rand_pk(cfg: &Config, client_id: usize, op: u64) -> i64 {
    (op_rand(client_id, op) % cfg.key_range.max(1) as u64 + 1) as i64
}

fn disjoint_pk(cfg: &Config, client_id: usize, op: u64) -> i64 {
    let total = cfg.key_range.max(1) as u64;
    let stride = cfg.clients.max(1) as u64;
    let slot_count = (total / stride).max(1);
    let idx = (op_rand(client_id, op) % slot_count) * stride + (client_id as u64 % stride);
    (idx % total + 1) as i64
}

fn is_retryable(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("busy") || low.contains("conflict") || low.contains("lock")
}

async fn setup_embedded_db(cfg: &Config) -> Result<Arc<EmbeddedDb>, String> {
    let dir = Path::new(&cfg.turso_path);
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir embedded dir: {e}"))?;
    let db = EmbeddedDb::open(dir, EmbeddedOpts::default()).map_err(|e| e.to_string())?;
    let conn = db.connect();
    conn.execute(
        "CREATE TABLE bench_turso (pk BIGINT PRIMARY KEY, c1 TEXT, c2 BIGINT)",
        &[],
    )
    .await
    .map_err(|e| e.to_string())?;
    let total = cfg.rows.max(1);
    for start in (1..=total).step_by(INSERT_BATCH) {
        let end = (start + INSERT_BATCH - 1).min(total);
        let mut tuples = Vec::with_capacity(end - start + 1);
        for pk in start..=end {
            tuples.push(format!("({pk}, 'v{pk:031}', {})", pk % 997));
        }
        let sql = format!(
            "INSERT INTO bench_turso (pk, c1, c2) VALUES {}",
            tuples.join(", ")
        );
        conn.execute(&sql, &[]).await.map_err(|e| e.to_string())?;
    }
    Ok(Arc::new(db))
}

async fn run_embedded_write(conn: &EmbeddedConn, pk: i64, read_first: bool) -> Result<u64, String> {
    for attempt in 0..16u32 {
        let res = async {
            conn.execute("BEGIN CONCURRENT", &[])
                .await
                .map_err(|e| e.to_string())?;
            if read_first {
                let _ = conn
                    .query(
                        "SELECT c2 FROM bench_turso WHERE pk = ?1",
                        &[EmbeddedValue::Integer(pk)],
                    )
                    .await
                    .map_err(|e| e.to_string())?;
            }
            conn.execute(
                "UPDATE bench_turso SET c2 = c2 + 1 WHERE pk = ?1",
                &[EmbeddedValue::Integer(pk)],
            )
            .await
            .map_err(|e| e.to_string())?;
            conn.execute("COMMIT", &[])
                .await
                .map_err(|e| e.to_string())?;
            Ok::<u64, String>(if read_first { 8 } else { 0 })
        }
        .await;
        match res {
            Ok(b) => return Ok(b),
            Err(e) if is_retryable(&e) && attempt < 15 => {
                let _ = conn.execute("ROLLBACK", &[]).await;
                tokio::time::sleep(Duration::from_micros(50 * u64::from(attempt + 1))).await;
            }
            Err(e) => {
                let _ = conn.execute("ROLLBACK", &[]).await;
                return Err(e);
            }
        }
    }
    Err("retry budget exhausted".into())
}

async fn exec_embedded_op(
    cfg: &Config,
    conn: &EmbeddedConn,
    client_id: usize,
    op: u64,
) -> Result<u64, String> {
    match cfg.turso_op.as_str() {
        "point" => {
            let pk = rand_pk(cfg, client_id, op);
            let rows = conn
                .query(
                    "SELECT pk, c1, c2 FROM bench_turso WHERE pk = ?1",
                    &[EmbeddedValue::Integer(pk)],
                )
                .await
                .map_err(|e| e.to_string())?;
            Ok((rows.rows.len() * 48) as u64)
        }
        "range" => {
            let max_lo = cfg.key_range.saturating_sub(cfg.span).max(1) as u64;
            let lo = (op_rand(client_id, op) % max_lo + 1) as i64;
            let hi = lo + cfg.span as i64;
            let rows = conn
                .query(
                    "SELECT pk, c2 FROM bench_turso WHERE pk BETWEEN ?1 AND ?2 ORDER BY pk LIMIT 100",
                    &[EmbeddedValue::Integer(lo), EmbeddedValue::Integer(hi)],
                )
                .await
                .map_err(|e| e.to_string())?;
            Ok((rows.rows.len() * 16) as u64)
        }
        "json-each" => {
            let rows = conn
                .query("SELECT value FROM json_each('[1,2,3,4,5,6,7,8]')", &[])
                .await
                .map_err(|e| e.to_string())?;
            Ok((rows.rows.len() * 8) as u64)
        }
        "write" => run_embedded_write(conn, disjoint_pk(cfg, client_id, op), false).await,
        "tx" => run_embedded_write(conn, disjoint_pk(cfg, client_id, op), true).await,
        _ => {
            if (op as usize % 100) < cfg.write_ratio {
                run_embedded_write(conn, disjoint_pk(cfg, client_id, op), false).await
            } else {
                let pk = rand_pk(cfg, client_id, op);
                let rows = conn
                    .query(
                        "SELECT pk, c1, c2 FROM bench_turso WHERE pk = ?1",
                        &[EmbeddedValue::Integer(pk)],
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok((rows.rows.len() * 48) as u64)
            }
        }
    }
}

/// Run `rdb-embedded` or `rdb-ha` comparison workloads.
pub async fn run_all(cfg: &Config) -> Result<(f64, Vec<ClientStats>), String> {
    if matches!(cfg.workload, Workload::RdbHa) || matches!(cfg.turso_op.as_str(), "hybrid" | "log")
    {
        return ha_cmp::run_ha_or_mm(cfg).await;
    }
    let db = setup_embedded_db(cfg).await?;
    let deadline = Instant::now() + Duration::from_secs(cfg.duration);
    let started = Instant::now();
    let mut handles = Vec::with_capacity(cfg.clients);
    for cid in 0..cfg.clients {
        let d = Arc::clone(&db);
        let c = cfg.clone();
        handles.push(tokio::spawn(async move {
            let conn = d.connect();
            let mut st = ClientStats {
                samples: Vec::new(),
                ops: 0,
                errors: 0,
                bytes: 0,
                first_error: None,
            };
            for op in 0..WARMUP_OPS {
                let _ = exec_embedded_op(&c, &conn, cid, op).await;
            }
            let (mut seq, mut op) = (0u64, WARMUP_OPS);
            while Instant::now() < deadline {
                let t0 = Instant::now();
                match exec_embedded_op(&c, &conn, cid, op).await {
                    Ok(b) => {
                        st.ops += 1;
                        st.bytes += b;
                        push_sample(
                            &mut st.samples,
                            &mut seq,
                            t0.elapsed().as_secs_f64() * 1000.0,
                        );
                    }
                    Err(e) => {
                        st.errors += 1;
                        if st.first_error.is_none() {
                            st.first_error = Some(e);
                        }
                    }
                }
                op += 1;
            }
            st
        }));
    }
    let mut all = Vec::with_capacity(cfg.clients);
    for h in handles {
        all.push(h.await.map_err(|e| format!("join: {e}"))?);
    }
    drop(db);
    let _ = std::fs::remove_dir_all(Path::new(&cfg.turso_path));
    Ok((started.elapsed().as_secs_f64(), all))
}
