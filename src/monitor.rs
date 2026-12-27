//! Prometheus metrics + a minimal /metrics HTTP endpoint.
//!
//! Go reference: internal/monitor (rdb_command_latency histogram with
//! LinearBuckets(5, 25, 8) and labels type/mode/ack; raft_stats gauge with
//! label status; served via promhttp on monitor_addr). The rdb_* series are
//! byte-compatible; the go_*/process_* collectors of the Go default registry
//! are intentionally not reproduced.

use std::sync::Arc;
use std::time::Duration;

use prometheus::{
    CounterVec, Encoder, Gauge, GaugeVec, Histogram, HistogramOpts, HistogramVec, Opts, Registry,
    TextEncoder,
};

pub const STATES: [&str; 5] = ["Shutdown", "Follower", "Leader", "Candidate", "Unknown"];

pub struct Collector {
    pub latency: HistogramVec,
    pub raft_status: GaugeVec,
    /// Lite Mode: message ops (labels: op = add|read|ack).
    pub lite_messages: CounterVec,
    /// Lite Mode: stream counts (labels: kind = live|reaped).
    pub lite_streams: GaugeVec,
    /// Lite Mode: group offsets awaiting the 200ms flush.
    pub lite_offset_dirty: Gauge,
    pub lite_backlog: Gauge,
    /// Lite Mode: summed entry depth of every configured DLQ stream.
    pub lite_dlq_depth: Gauge,
    /// SQL data plane: statement latency (labels: kind = ddl|select|insert|
    /// update|delete|explain|other).
    pub sql_query_latency: HistogramVec,
    /// SQL transactions currently in-flight (explicit or 2PC).
    pub sql_tx_active: Gauge,
    /// SQL transactions committed / aborted, by outcome (commit|abort).
    pub sql_tx_total: CounterVec,
    /// Redis MULTI/EXEC transactions: queued commands, outcomes.
    pub tx_events: CounterVec,
    /// Redis MULTI/EXEC: wall-clock commit (replay) latency, ms.
    pub tx_commit_latency: Histogram,
    /// Kafka wire front: per-api request latency (labels: api).
    pub kafka_api_latency: HistogramVec,
    pub sql_storage: crate::monitor_sql::SqlStorageMetrics,
    #[cfg(feature = "backend-orkv")]
    cluster_slot: std::sync::RwLock<Option<std::sync::Arc<crate::cluster_port::OrkvNativeCluster>>>,
    pub store_slot: std::sync::RwLock<Option<Arc<crate::store::Store>>>,
    pub extent_slot: std::sync::RwLock<Option<Arc<crate::extent::runtime::ExtentRuntime>>>,
    registry: Registry,
}

pub fn try_new_collector() -> Result<Collector, prometheus::Error> {
    // Go: prometheus.LinearBuckets(5, 25, 8) -> 5,30,55,80,105,130,155,180.
    let buckets: Vec<f64> = (0..8).map(|i| 5.0 + 25.0 * i as f64).collect();
    let latency = HistogramVec::new(
        HistogramOpts::new("rdb_command_latency", "rdb command latency(millisecond)")
            .buckets(buckets),
        &["type", "mode", "ack"],
    )?;
    let raft_status =
        GaugeVec::new(Opts::new("raft_stats", "raft stats"), &["status"])?;
    let lite_messages = CounterVec::new(
        Opts::new("rdb_lite_messages", "lite mode message operations"),
        &["op"],
    )?;
    let lite_streams = GaugeVec::new(
        Opts::new("rdb_lite_streams", "lite mode stream counts"),
        &["kind"],
    )?;
    let lite_offset_dirty =
        Gauge::new("rdb_lite_offset_dirty", "lite group offsets pending flush")?;
    let lite_backlog = Gauge::new(
        "rdb_lite_backlog",
        "lite unacked pending stream entries (PEL) across consumer groups",
    )?;
    let lite_dlq_depth = Gauge::new(
        "rdb_lite_dlq_depth",
        "lite dead-letter stream entry depth (summed)",
    )?;
    let tx_events = CounterVec::new(
        Opts::new("rdb_tx_events", "redis multi/exec transaction events"),
        &["event"],
    )?;
    // ms-scale buckets: replays include at least one fsync commit.
    let tx_commit_latency = Histogram::with_opts(
        HistogramOpts::new(
            "rdb_tx_commit_latency",
            "multi/exec replay latency (millisecond)",
        )
        .buckets(vec![1.0, 5.0, 25.0, 100.0, 500.0, 2000.0]),
    )?;
    // SQL: same bucket shape as the RESP histogram keeps dashboards uniform.
    let sql_buckets: Vec<f64> = (0..8).map(|i| 5.0 + 25.0 * i as f64).collect();
    let sql_query_latency = HistogramVec::new(
        HistogramOpts::new(
            "rdb_sql_query_latency",
            "sql statement latency(millisecond)",
        )
        .buckets(sql_buckets.clone()),
        &["kind"],
    )?;
    let sql_tx_active =
        Gauge::new("rdb_sql_tx_active", "sql transactions in flight")?;
    let sql_tx_total = CounterVec::new(
        Opts::new("rdb_sql_tx_total", "sql transaction outcomes"),
        &["outcome"],
    )?;
    // Kafka front: same bucket shape as the SQL histogram keeps
    // dashboards uniform.
    let kafka_api_latency = HistogramVec::new(
        HistogramOpts::new(
            "rdb_kafka_api_latency",
            "kafka front api latency(millisecond)",
        )
        .buckets(sql_buckets.clone()),
        &["api"],
    )?;
    let registry = Registry::new();
    registry
        .register(Box::new(latency.clone()))?;
    registry
        .register(Box::new(raft_status.clone()))?;
    registry
        .register(Box::new(lite_messages.clone()))?;
    registry
        .register(Box::new(lite_streams.clone()))?;
    registry
        .register(Box::new(lite_offset_dirty.clone()))?;
    registry
        .register(Box::new(lite_backlog.clone()))?;
    registry
        .register(Box::new(lite_dlq_depth.clone()))?;
    registry
        .register(Box::new(tx_events.clone()))?;
    registry
        .register(Box::new(tx_commit_latency.clone()))?;
    registry
        .register(Box::new(kafka_api_latency.clone()))?;
    for event in ["queued", "commits", "aborts", "conflicts"] {
        tx_events.with_label_values(&[event]).inc_by(0.0);
    }
    registry
        .register(Box::new(sql_query_latency.clone()))?;
    registry
        .register(Box::new(sql_tx_active.clone()))?;
    registry
        .register(Box::new(sql_tx_total.clone()))?;
    sql_tx_total.with_label_values(&["commit"]).inc_by(0.0);
    sql_tx_total.with_label_values(&["abort"]).inc_by(0.0);
    // Zero-initialize the labeled lite gauges so every series is present in
    // /metrics output before the background loop first refreshes them.
    lite_streams.with_label_values(&["live"]).set(0.0);
    lite_streams.with_label_values(&["reaped"]).set(0.0);
    let sql_storage = crate::monitor_sql::register(&registry);
    Ok(Collector {
        latency,
        raft_status,
        lite_messages,
        lite_streams,
        lite_offset_dirty,
        lite_backlog,
        lite_dlq_depth,
        tx_events,
        tx_commit_latency,
        sql_query_latency,
        sql_tx_active,
        sql_tx_total,
        kafka_api_latency,
        sql_storage,
        store_slot: std::sync::RwLock::new(None),
        extent_slot: std::sync::RwLock::new(None),
        #[cfg(feature = "backend-orkv")]
        cluster_slot: std::sync::RwLock::new(None),
        registry,
    })
}

pub fn new_collector() -> Collector {
    match try_new_collector() {
        Ok(c) => c,
        Err(e) => unreachable!("static prometheus descriptor invalid: {e}"),
    }
}

/// SQL data plane: observe one statement's latency by IR kind label.
pub fn observe_sql_latency(c: &Collector, kind: &str, ms: f64) {
    c.sql_query_latency.with_label_values(&[kind]).observe(ms);
}

/// Redis MULTI/EXEC: bump one event counter (queued/commits/aborts/conflicts).
pub fn tx_event(c: &Collector, event: &str) {
    c.tx_events.with_label_values(&[event]).inc();
}

/// Redis MULTI/EXEC: observe one commit's replay latency.
pub fn tx_commit_latency(c: &Collector, ms: f64) {
    c.tx_commit_latency.observe(ms);
}

/// Kafka wire front: observe one api's latency by name label.
pub fn observe_kafka_latency(c: &Collector, api: &str, ms: f64) {
    c.kafka_api_latency.with_label_values(&[api]).observe(ms);
}

/// SQL data plane: +1 / -1 in-flight transaction.
pub fn sql_tx_enter(c: &Collector) {
    c.sql_tx_active.inc();
}

pub fn sql_tx_exit(c: &Collector, committed: bool) {
    c.sql_tx_active.dec();
    c.sql_tx_total
        .with_label_values(&[if committed { "commit" } else { "abort" }])
        .inc();
}

/// Lite Mode: count message-level operations (op = add|read|ack).
pub fn observe_lite_message(c: &Collector, op: &str, n: u64) {
    c.lite_messages.with_label_values(&[op]).inc_by(n as f64);
}

/// Lite Mode: set live/reaped stream gauges.
pub fn set_lite_streams(c: &Collector, live: f64, reaped: f64) {
    c.lite_streams.with_label_values(&["live"]).set(live);
    c.lite_streams.with_label_values(&["reaped"]).set(reaped);
}

/// Lite Mode: gauge of group offsets awaiting the periodic flush.
pub fn set_lite_offset_dirty(c: &Collector, n: f64) {
    c.lite_offset_dirty.set(n);
}

/// Unacked-pending (PEL) backlog, refreshed by the lite background loop.
pub fn set_lite_backlog(c: &Collector, n: f64) {
    c.lite_backlog.set(n);
}

/// Summed DLQ stream depth, refreshed by the lite background loop.
pub fn set_lite_dlq_depth(c: &Collector, n: f64) {
    c.lite_dlq_depth.set(n);
}

/// Go label order is (mode, firstCmd, isMoved) mapping onto (type, mode, ack):
/// type = "normal"|"backup", mode = lowercase command, ack = was-MOVED.
pub fn observe_latency(c: &Collector, type_label: &str, cmd: &str, is_moved: bool, ms: f64) {
    c.latency
        .with_label_values(&[type_label, cmd, if is_moved { "true" } else { "false" }])
        .observe(ms);
}

/// Resolve the Prometheus histogram handle once for a coalesced batch (`17-2`).
pub fn observe_latency_batch(
    c: &Collector,
    type_label: &str,
    cmd: &str,
    is_moved: bool,
    ms: f64,
    count: usize,
) {
    if count == 0 {
        return;
    }
    let h = c
        .latency
        .with_label_values(&[type_label, cmd, if is_moved { "true" } else { "false" }]);
    for _ in 0..count {
        h.observe(ms);
    }
}

/// Go zeroes all five state labels then sets the parsed one to 1.
pub fn refresh_state_gauge(c: &Collector, label: &str) {
    for s in STATES {
        c.raft_status.with_label_values(&[s]).set(0.0);
    }
    c.raft_status.with_label_values(&[label]).set(1.0);
}

/// Attach the live `OrkvNativeCluster` runtime so `/metrics` includes
/// `rdb_repl_lag_seqs`, `rdb_repl_epoch`, `rdb_repl_role`, and fence/lease counters.
#[cfg(feature = "backend-orkv")]
pub fn attach_cluster(
    c: &Collector,
    cluster: std::sync::Arc<crate::cluster_port::OrkvNativeCluster>,
) {
    *c.cluster_slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cluster);
}

/// Attach the live storage engine so `/metrics` merges `orkv_prometheus_metrics`.
/// Attach the live Extent Store runtime so `/metrics` includes `rdb_extent_*`.
pub fn attach_extent_runtime(c: &Collector, rt: Arc<crate::extent::runtime::ExtentRuntime>) {
    *c.extent_slot.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rt);
}

pub fn attach_store(c: &Collector, store: Arc<crate::store::Store>) {
    *c.store_slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
}

pub fn encode(c: &Collector) -> Result<String, String> {
    let mut buf = Vec::new();
    TextEncoder::new()
        .encode(&c.registry.gather(), &mut buf)
        .map_err(|e| e.to_string())?;
    let mut out = String::from_utf8(buf).map_err(|e| e.to_string())?;
    #[cfg(feature = "backend-orkv")]
    {
        let guard = c
            .store_slot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(st) = guard.as_ref() {
            if let Some(db) = crate::store::as_orkv_db(st) {
                let extra = orkv::orkv_prometheus_metrics(db);
                if !extra.is_empty() {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&extra);
                }
            }
        }
    }

    #[cfg(feature = "backend-orkv")]
    {
        let cluster = c
            .cluster_slot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(cl) = cluster {
            let cm = crate::cluster_port::orkv_cluster_prometheus_metrics(&cl);
            if !cm.is_empty() {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&cm);
            }
        }
    }
    if let Some(rt) = c.extent_slot.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone() {
        let em = crate::extent::runtime::extent_prometheus_metrics(&rt);
        if !em.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&em);
        }
    }
    Ok(out)
}

/// Tiny HTTP/1.1 endpoint: GET /metrics -> 200 + text body, anything else 404.
/// One request per connection (scrapers are fine with that).
pub async fn serve(addr: &str, collector: Arc<Collector>) -> Result<(), String> {
    serve_filtered(addr, collector, Vec::new()).await
}

pub async fn serve_filtered(
    addr: &str,
    collector: Arc<Collector>,
    allow_ips: Vec<String>,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    const MAX_MONITOR_CONNS: usize = 256;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("listen {} failed: {}", addr, e))?;
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_MONITOR_CONNS));
    let allow_ips = Arc::new(allow_ips);
    loop {
        let (mut sock, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        if !crate::utils::ip_allowed(&allow_ips, peer) {
            continue;
        }
        let _ = sock.set_nodelay(true);
        let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
            continue;
        };
        let collector = collector.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let head =
                match tokio::time::timeout(Duration::from_secs(5), read_head(&mut sock)).await {
                    Ok(Some(head)) => head,
                    Ok(None) | Err(_) => return,
                };
            let first_line = head.split(|b| *b == b'\n').next().unwrap_or_default();
            let is_metrics = first_line
                .split(|b| *b == b' ')
                .nth(1)
                .map(|p| p == b"/metrics" || p.starts_with(b"/metrics?"))
                .unwrap_or(false);
            let body = if is_metrics {
                encode(&collector).unwrap_or_default()
            } else {
                String::new()
            };
            let status = if is_metrics {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let resp = format!(
                "HTTP/1.1 {}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            let _ = tokio::time::timeout(Duration::from_secs(10), async {
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            })
            .await;
        });
    }
}

/// Accumulate the request head until `\r\n\r\n` (up to 8 KiB);
/// `None` when the peer hangs up, errors, or exceeds the cap without finishing.
async fn read_head(sock: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(head);
        }
        if head.len() >= 8192 {
            return None;
        }
        match sock.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => head.extend_from_slice(&chunk[..n]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_gauge() {
        let c = new_collector();
        observe_latency(&c, "normal", "get", false, 3.0);
        observe_latency(&c, "backup", "set", true, 40.0);
        refresh_state_gauge(&c, "Leader");
        let text = encode(&c).unwrap();
        assert!(text.contains("rdb_command_latency_bucket"));
        assert!(text.contains(r#"type="normal""#));
        assert!(text.contains(r#"mode="get""#));
        assert!(text.contains(r#"ack="true""#));
        assert!(text.contains(r#"raft_stats{status="Leader"} 1"#));
        assert!(text.contains(r#"raft_stats{status="Follower"} 0"#));
    }

    #[test]
    fn bucket_boundaries() {
        let c = new_collector();
        observe_latency(&c, "normal", "get", false, 0.0);
        let text = encode(&c).unwrap();
        for le in ["5", "30", "55", "80", "105", "130", "155", "180"] {
            assert!(
                text.contains(&format!(r#"le="{le}""#)),
                "missing bucket {le}"
            );
        }
    }
}
