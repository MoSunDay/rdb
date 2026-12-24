//! Direct embedded `turso = 0.9.0-pre.2` comparison harness (`turso-wal` and
//! `turso-mvcc` workloads) using the same row schema, client count, duration,
//! and splitmix64 key distribution as `mysql.rs`. Pure free functions only.

#[cfg(feature = "turso-cmp")]
use std::time::Instant;

use crate::cli::Config;
use crate::client::ClientStats;

#[cfg(feature = "turso-cmp")]
mod imp {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use turso::{Builder, Connection, Database};

    use crate::cli::{Config, Workload};
    use crate::client::{push_sample, ClientStats};

    const WARMUP_OPS: u64 = 50;
    const INSERT_BATCH: usize = 500;

    fn op_rand(client_id: usize, op: u64) -> u64 {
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

    fn is_retryable_err(msg: &str) -> bool {
        let low = msg.to_ascii_lowercase();
        low.contains("busy")
            || low.contains("locked")
            || low.contains("conflict")
            || low.contains("snapshot")
    }

    fn cleanup_db_files(path: &str) {
        if path == ":memory:" {
            return;
        }
        let base = Path::new(path);
        let _ = std::fs::remove_file(base);
        for suffix in ["-wal", "-shm", "-tshm", "-journal", ".wal", ".log"] {
            let p = format!("{path}{suffix}");
            let _ = std::fs::remove_file(p);
        }
    }

    pub async fn setup_db(cfg: &Config) -> Result<Arc<Database>, String> {
        cleanup_db_files(&cfg.turso_path);
        if let Some(parent) = Path::new(&cfg.turso_path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| format!("mkdir turso dir: {e}"))?;
            }
        }
        let db = Builder::new_local(&cfg.turso_path)
            .build()
            .await
            .map_err(|e| format!("turso build: {e}"))?;
        let conn = db.connect().map_err(|e| format!("turso connect: {e}"))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("busy_timeout: {e}"))?;
        let jm = match cfg.workload {
            Workload::TursoMvcc => "'mvcc'",
            _ => "'wal'",
        };
        let _ = conn.pragma_update("journal_mode", jm).await;
        let _ = conn.pragma_update("synchronous", "FULL").await;

        conn.execute(
            "CREATE TABLE bench_turso (pk INTEGER PRIMARY KEY, c1 TEXT, c2 INTEGER)",
            (),
        )
        .await
        .map_err(|e| format!("create table: {e}"))?;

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
            conn.execute(&sql, ())
                .await
                .map_err(|e| format!("seed batch {start}..={end}: {e}"))?;
        }
        Ok(Arc::new(db))
    }

    async fn run_one_point(conn: &Connection, pk: i64) -> Result<u64, String> {
        let mut rows = conn
            .query("SELECT pk, c1, c2 FROM bench_turso WHERE pk = ?1", [pk])
            .await
            .map_err(|e| e.to_string())?;
        let mut bytes = 0u64;
        while let Some(r) = rows.next().await.map_err(|e| e.to_string())? {
            let _ = r.get_value(0);
            bytes += 48;
        }
        Ok(bytes)
    }

    async fn run_one_write(conn: &Connection, pk: i64, mvcc: bool) -> Result<u64, String> {
        let begin = if mvcc {
            "BEGIN CONCURRENT"
        } else {
            "BEGIN IMMEDIATE"
        };
        let mut attempt = 0u32;
        loop {
            match exec_tx_write(conn, begin, pk).await {
                Ok(n) => return Ok(n),
                Err(e) if is_retryable_err(&e) && attempt < 16 => {
                    let _ = conn.execute("ROLLBACK", ()).await;
                    attempt += 1;
                    tokio::time::sleep(Duration::from_micros(200 * (attempt as u64))).await;
                }
                Err(e) => {
                    let _ = conn.execute("ROLLBACK", ()).await;
                    return Err(e);
                }
            }
        }
    }

    async fn exec_tx_write(conn: &Connection, begin: &str, pk: i64) -> Result<u64, String> {
        conn.execute(begin, ()).await.map_err(|e| e.to_string())?;
        conn.execute("UPDATE bench_turso SET c2 = c2 + 1 WHERE pk = ?1", [pk])
            .await
            .map_err(|e| e.to_string())?;
        conn.execute("COMMIT", ())
            .await
            .map_err(|e| e.to_string())?;
        Ok(0)
    }

    async fn run_one_tx(conn: &Connection, pk: i64, mvcc: bool) -> Result<u64, String> {
        let begin = if mvcc {
            "BEGIN CONCURRENT"
        } else {
            "BEGIN IMMEDIATE"
        };
        let mut attempt = 0u32;
        loop {
            match exec_tx_read_write(conn, begin, pk).await {
                Ok(n) => return Ok(n),
                Err(e) if is_retryable_err(&e) && attempt < 16 => {
                    let _ = conn.execute("ROLLBACK", ()).await;
                    attempt += 1;
                    tokio::time::sleep(Duration::from_micros(200 * (attempt as u64))).await;
                }
                Err(e) => {
                    let _ = conn.execute("ROLLBACK", ()).await;
                    return Err(e);
                }
            }
        }
    }

    async fn exec_tx_read_write(conn: &Connection, begin: &str, pk: i64) -> Result<u64, String> {
        conn.execute(begin, ()).await.map_err(|e| e.to_string())?;
        {
            let mut rows = conn
                .query("SELECT c2 FROM bench_turso WHERE pk = ?1", [pk])
                .await
                .map_err(|e| e.to_string())?;
            while rows.next().await.map_err(|e| e.to_string())?.is_some() {}
        }
        conn.execute("UPDATE bench_turso SET c2 = c2 + 1 WHERE pk = ?1", [pk])
            .await
            .map_err(|e| e.to_string())?;
        conn.execute("COMMIT", ())
            .await
            .map_err(|e| e.to_string())?;
        Ok(8)
    }

    async fn run_op(
        cfg: &Config,
        conn: &Connection,
        client_id: usize,
        op: u64,
    ) -> Result<u64, String> {
        let mvcc = matches!(cfg.workload, Workload::TursoMvcc);
        match cfg.turso_op.as_str() {
            "point" => run_one_point(conn, rand_pk(cfg, client_id, op)).await,
            "range" => {
                let max_lo = cfg.key_range.saturating_sub(cfg.span).max(1) as u64;
                let lo = (op_rand(client_id, op) % max_lo + 1) as i64;
                let hi = lo + cfg.span as i64;
                let mut rows = conn
                    .query(
                        "SELECT pk, c2 FROM bench_turso WHERE pk BETWEEN ?1 AND ?2 ORDER BY pk LIMIT 100",
                        [lo, hi],
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let mut bytes = 0u64;
                while rows.next().await.map_err(|e| e.to_string())?.is_some() {
                    bytes += 16;
                }
                Ok(bytes)
            }
            "json-each" => {
                let mut rows = conn
                    .query("SELECT value FROM json_each('[1,2,3,4,5,6,7,8]')", ())
                    .await
                    .map_err(|e| e.to_string())?;
                let mut bytes = 0u64;
                while rows.next().await.map_err(|e| e.to_string())?.is_some() {
                    bytes += 8;
                }
                Ok(bytes)
            }
            "write" => run_one_write(conn, disjoint_pk(cfg, client_id, op), mvcc).await,
            "tx" => run_one_tx(conn, disjoint_pk(cfg, client_id, op), mvcc).await,
            _ => {
                if (op as usize % 100) < cfg.write_ratio {
                    run_one_write(conn, disjoint_pk(cfg, client_id, op), mvcc).await
                } else {
                    run_one_point(conn, rand_pk(cfg, client_id, op)).await
                }
            }
        }
    }

    pub async fn run_turso_client(
        db: Arc<Database>,
        cfg: &Config,
        client_id: usize,
        deadline: Instant,
    ) -> Result<ClientStats, String> {
        let conn = db.connect().map_err(|e| format!("turso connect: {e}"))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("busy_timeout: {e}"))?;
        let mut stats = ClientStats {
            samples: Vec::new(),
            ops: 0,
            errors: 0,
            bytes: 0,
            first_error: None,
        };
        for op in 0..WARMUP_OPS {
            let _ = run_op(cfg, &conn, client_id, op).await;
        }
        let mut seq = 0u64;
        let mut op = WARMUP_OPS;
        while Instant::now() < deadline {
            let sent = Instant::now();
            match run_op(cfg, &conn, client_id, op).await {
                Ok(b) => {
                    stats.ops += 1;
                    stats.bytes += b;
                    push_sample(
                        &mut stats.samples,
                        &mut seq,
                        sent.elapsed().as_secs_f64() * 1000.0,
                    );
                }
                Err(e) => {
                    stats.errors += 1;
                    if stats.first_error.is_none() {
                        stats.first_error = Some(e);
                    }
                }
            }
            op += 1;
        }
        Ok(stats)
    }
}

#[cfg(feature = "turso-cmp")]
pub async fn run_all(cfg: &Config) -> Result<(f64, Vec<ClientStats>), String> {
    let db = imp::setup_db(cfg).await?;
    let deadline = Instant::now() + std::time::Duration::from_secs(cfg.duration);
    let started = Instant::now();
    let mut handles = Vec::with_capacity(cfg.clients);
    for client_id in 0..cfg.clients {
        let task_db = db.clone();
        let task_cfg = cfg.clone();
        handles.push(tokio::spawn(async move {
            imp::run_turso_client(task_db, &task_cfg, client_id, deadline).await
        }));
    }
    let mut all = Vec::with_capacity(cfg.clients);
    for h in handles {
        let res = h.await.map_err(|e| format!("turso task join: {e}"))??;
        all.push(res);
    }
    Ok((started.elapsed().as_secs_f64(), all))
}

#[cfg(not(feature = "turso-cmp"))]
pub async fn run_all(_cfg: &Config) -> Result<(f64, Vec<ClientStats>), String> {
    Err("turso-* workloads require building rdb-bench with --features turso-cmp".to_string())
}
