//! Fine-grained SQL concurrency, scan-path, group-commit and replication
//! Prometheus metrics registered into [`crate::monitor::Collector`].
//! Plain data carrier + pure free functions only.

use prometheus::{Counter, CounterVec, Gauge, GaugeVec, Histogram, HistogramOpts, Opts, Registry};

/// Storage & SQL observability series (owned by `monitor::Collector`).
pub struct SqlStorageMetrics {
    pub sql_commit_duration: Histogram,
    pub sql_lock_wait: Histogram,
    pub sql_scan_path: CounterVec,
    pub sql_plan_cache: CounterVec,
    pub group_commit_batch_size: Histogram,
    pub store_write_bytes: Counter,
    pub repl_lag_seqs: Gauge,
    pub repl_epoch: Gauge,
    pub repl_role: GaugeVec,
}

/// Build and register all SQL/storage observability series on `registry`.
pub fn register(registry: &Registry) -> SqlStorageMetrics {
    let commit_buckets = vec![
        0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.5, 1.0,
    ];
    let sql_commit_duration = Histogram::with_opts(
        HistogramOpts::new(
            "rdb_sql_commit_duration_seconds",
            "SQL commit duration in seconds (validation + batch write)",
        )
        .buckets(commit_buckets),
    )
    .expect("sql_commit_duration histogram");

    let lock_buckets = vec![
        0.00001, 0.00005, 0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.2, 0.5,
    ];
    let sql_lock_wait = Histogram::with_opts(
        HistogramOpts::new(
            "rdb_sql_lock_wait_seconds",
            "SQL commit latch acquisition wait duration in seconds",
        )
        .buckets(lock_buckets),
    )
    .expect("sql_lock_wait histogram");

    let sql_scan_path = CounterVec::new(
        Opts::new("rdb_sql_scan_path_total", "SQL table access path counters"),
        &["path"],
    )
    .expect("sql_scan_path counter");

    let sql_plan_cache = CounterVec::new(
        Opts::new("rdb_sql_plan_cache_total", "SQL AST/plan cache lookups"),
        &["result"],
    )
    .expect("sql_plan_cache counter");

    let group_commit_batch_size = Histogram::with_opts(
        HistogramOpts::new(
            "rdb_store_group_commit_batch_size",
            "RocksDB group commit merged WriteBatch count",
        )
        .buckets(vec![1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0]),
    )
    .expect("group_commit_batch_size histogram");

    let store_write_bytes = Counter::new(
        "rdb_store_write_bytes_total",
        "Total bytes committed through RocksDB WriteBatch",
    )
    .expect("store_write_bytes counter");

    let repl_lag_seqs = Gauge::new(
        "rdb_repl_lag_seqs",
        "Replication lag in RocksDB WAL sequence numbers",
    )
    .expect("repl_lag_seqs gauge");

    let repl_epoch = Gauge::new("rdb_repl_epoch", "Current replication fencing epoch")
        .expect("repl_epoch gauge");

    let repl_role = GaugeVec::new(
        Opts::new(
            "rdb_repl_role",
            "Replication role indicator (primary|replica|standalone)",
        ),
        &["role"],
    )
    .expect("repl_role gauge");

    registry
        .register(Box::new(sql_commit_duration.clone()))
        .expect("reg sql_commit_duration");
    registry
        .register(Box::new(sql_lock_wait.clone()))
        .expect("reg sql_lock_wait");
    registry
        .register(Box::new(sql_scan_path.clone()))
        .expect("reg sql_scan_path");
    registry
        .register(Box::new(sql_plan_cache.clone()))
        .expect("reg sql_plan_cache");
    registry
        .register(Box::new(group_commit_batch_size.clone()))
        .expect("reg group_commit_batch_size");
    registry
        .register(Box::new(store_write_bytes.clone()))
        .expect("reg store_write_bytes");
    registry
        .register(Box::new(repl_lag_seqs.clone()))
        .expect("reg repl_lag_seqs");
    registry
        .register(Box::new(repl_epoch.clone()))
        .expect("reg repl_epoch");
    registry
        .register(Box::new(repl_role.clone()))
        .expect("reg repl_role");

    for path in [
        "pk_lookup",
        "index_lookup",
        "index_range",
        "covering_index",
        "seq_scan",
        "local_ordered",
        "interval_scan",
        "full_walk",
    ] {
        sql_scan_path.with_label_values(&[path]).inc_by(0.0);
    }
    for res in ["hit", "miss"] {
        sql_plan_cache.with_label_values(&[res]).inc_by(0.0);
    }
    for role in ["primary", "replica", "standalone"] {
        repl_role.with_label_values(&[role]).set(0.0);
    }

    SqlStorageMetrics {
        sql_commit_duration,
        sql_lock_wait,
        sql_scan_path,
        sql_plan_cache,
        group_commit_batch_size,
        store_write_bytes,
        repl_lag_seqs,
        repl_epoch,
        repl_role,
    }
}

pub fn observe_commit(m: &SqlStorageMetrics, secs: f64) {
    m.sql_commit_duration.observe(secs);
}

pub fn observe_lock_wait(m: &SqlStorageMetrics, secs: f64) {
    m.sql_lock_wait.observe(secs);
}

pub fn inc_scan_path(m: &SqlStorageMetrics, path: &str) {
    m.sql_scan_path.with_label_values(&[path]).inc();
}

pub fn inc_plan_cache(m: &SqlStorageMetrics, hit: bool) {
    m.sql_plan_cache
        .with_label_values(&[if hit { "hit" } else { "miss" }])
        .inc();
}

pub fn observe_group_commit(m: &SqlStorageMetrics, batch_count: usize, bytes: usize) {
    m.group_commit_batch_size.observe(batch_count as f64);
    m.store_write_bytes.inc_by(bytes as f64);
}

pub fn set_repl_status(m: &SqlStorageMetrics, role: &str, epoch: u64, lag_seqs: u64) {
    for r in ["primary", "replica", "standalone"] {
        m.repl_role
            .with_label_values(&[r])
            .set(if r == role { 1.0 } else { 0.0 });
    }
    m.repl_epoch.set(epoch as f64);
    m.repl_lag_seqs.set(lag_seqs as f64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor;

    #[test]
    fn encodes_all_sql_storage_metrics() {
        let c = monitor::new_collector();
        observe_commit(&c.sql_storage, 0.002);
        observe_lock_wait(&c.sql_storage, 0.0001);
        inc_scan_path(&c.sql_storage, "pk_lookup");
        inc_plan_cache(&c.sql_storage, true);
        observe_group_commit(&c.sql_storage, 8, 4096);
        set_repl_status(&c.sql_storage, "primary", 3, 0);
        let text = monitor::encode(&c).expect("encode");
        for needle in [
            "rdb_sql_commit_duration_seconds",
            "rdb_sql_lock_wait_seconds",
            "rdb_sql_scan_path_total",
            "rdb_sql_plan_cache_total",
            "rdb_store_group_commit_batch_size",
            "rdb_store_write_bytes_total",
            "rdb_repl_lag_seqs",
            "rdb_repl_epoch",
            "rdb_repl_role",
        ] {
            assert!(
                text.contains(needle),
                "missing {needle} in:
{text}"
            );
        }
    }
}
