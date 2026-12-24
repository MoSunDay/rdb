//! Reproducible Release benchmark for Initiative 10-4 (T13-T16):
//! - Baseline: short-lived TCP `Connection: close` + `serde_json::Value` tree
//! - T13+T15+T16: pooled HTTP/1.1 Keep-Alive + DashMap batons + zero-Value typed codec
//! - T14: single-RTT `execute_pipeline` multi-statement batching
//! - T16: 1,000-row resultset typed `PipelineResp` vs `serde_json::Value` decode

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rdb::sql::hrana::proto::PipelineResp;
use rdb::store::SyncMode;
use rdb_sql_client::endpoint::{RdbEndpoint, ReadPreference};
use rdb_sql_client::hrana_http_codec::decode_hrana_http_json;
use rdb_sql_client::hrana_pool::pool_stats;
use rdb_sql_client::{params, RdbDatabase, RdbValue};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn pct_ms(samples_us: &mut [u64], pct: f64) -> f64 {
    if samples_us.is_empty() {
        return 0.0;
    }
    samples_us.sort_unstable();
    let idx = ((samples_us.len() - 1) as f64 * pct).round() as usize;
    samples_us[idx.min(samples_us.len() - 1)] as f64 / 1000.0
}

/// Pre-10-4 baseline: fresh TCP connect + `Connection: close` + `serde_json::Value` roundtrip.
async fn baseline_short_conn_query(addr: &str, token: &str, id: i64) {
    let body = serde_json::to_vec(&json!({
        "baton": null,
        "requests": [
            { "type": "execute", "stmt": { "sql": "SELECT id, name, val FROM bench WHERE id = ?", "args": [{ "type": "integer", "value": id.to_string() }] } },
            { "type": "close" }
        ]
    }))
    .unwrap();
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let _ = sock.set_nodelay(true);
    let head = format!(
        "POST /v2/pipeline HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await.unwrap();
    sock.write_all(&body).await.unwrap();
    sock.flush().await.unwrap();
    let mut raw = Vec::with_capacity(512);
    sock.read_to_end(&mut raw).await.unwrap();
    let parsed: Json = decode_hrana_http_json(&raw).unwrap();
    std::hint::black_box(parsed);
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    let dir = std::env::temp_dir().join(format!("rdb-bench-t13-t16-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut conf = rdb::conf::Config {
        bind: "127.0.0.1:0".into(),
        store_path: dir.to_string_lossy().into_owned(),
        raft_token: "bench-tok".into(),
        hrana_token: "bench-tok".into(),
        ..Default::default()
    };
    conf.keyspace_layout = rdb::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let store = Arc::new(rdb::store::open_with_sync(&conf.store_path, SyncMode::Normal).unwrap());
    let shared = Arc::new(rdb::state::Shared {
        mode: rdb::state::Mode::Normal,
        store,
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(rdb::state::stub_raft(&conf))),
        monitor: Arc::new(rdb::monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
        conf,
    });

    // Spin up 3 Hrana TCP listeners sharing the same store (simulating 3-node cluster endpoints)
    let mut urls = Vec::new();
    let mut servers = Vec::new();
    for _ in 0..3 {
        let listener = rdb::sql::hrana::http::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        urls.push(format!("http://{addr}"));
        servers.push(tokio::spawn(rdb::sql::hrana::http::serve(
            listener,
            Arc::clone(&shared),
        )));
    }
    let primary_addr = urls[0].strip_prefix("http://").unwrap().to_string();

    let db = RdbDatabase::open(RdbEndpoint::Cluster {
        urls: urls.clone(),
        token: "bench-tok".into(),
        read_preference: ReadPreference::PreferReplica,
    })
    .unwrap();
    let setup = db.connect().unwrap();
    setup
        .execute(
            "CREATE TABLE bench (id BIGINT PRIMARY KEY, name TEXT NOT NULL, val BIGINT NOT NULL)",
            params![],
        )
        .await
        .unwrap();
    let vals: Vec<String> = (1..=1000)
        .map(|i| format!("({i}, 'sym_{i:04}', {})", i * 7))
        .collect();
    setup
        .execute(
            &format!(
                "INSERT INTO bench (id, name, val) VALUES {}",
                vals.join(", ")
            ),
            params![],
        )
        .await
        .unwrap();

    // 1. Baseline: 8 workers x 200 queries over short-lived TCP Connection: close + Value JSON
    let workers = 8usize;
    let iters = 200usize;
    let t_base = Instant::now();
    let mut base_handles = Vec::new();
    for w in 0..workers {
        let addr = primary_addr.clone();
        base_handles.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(iters);
            for i in 0..iters {
                let s = Instant::now();
                baseline_short_conn_query(&addr, "bench-tok", ((w * iters + i) % 1000 + 1) as i64)
                    .await;
                lats.push(s.elapsed().as_micros() as u64);
            }
            lats
        }));
    }
    let mut base_lats = Vec::new();
    for h in base_handles {
        base_lats.extend(h.await.unwrap());
    }
    let base_secs = t_base.elapsed().as_secs_f64();
    let base_qps = (workers * iters) as f64 / base_secs;
    let base_p95_ms = pct_ms(&mut base_lats, 0.95);

    // 2. Optimized T13+T15+T16: 8 workers x 400 queries over Keep-Alive pool + typed codec
    let opt_iters = 400usize;
    let (reused0, dialed0) = pool_stats();
    let t_opt = Instant::now();
    let mut opt_handles = Vec::new();
    for w in 0..workers {
        let db_c = db.clone();
        opt_handles.push(tokio::spawn(async move {
            let conn = db_c.connect().unwrap();
            let mut lats = Vec::with_capacity(opt_iters);
            for i in 0..opt_iters {
                let id = ((w * opt_iters + i) % 1000 + 1) as i64;
                let s = Instant::now();
                let r = conn
                    .query_row("SELECT id, name, val FROM bench WHERE id = ?", params![id])
                    .await
                    .unwrap();
                std::hint::black_box(r);
                lats.push(s.elapsed().as_micros() as u64);
            }
            lats
        }));
    }
    let mut opt_lats = Vec::new();
    for h in opt_handles {
        opt_lats.extend(h.await.unwrap());
    }
    let opt_secs = t_opt.elapsed().as_secs_f64();
    let opt_qps = (workers * opt_iters) as f64 / opt_secs;
    let opt_p95_ms = pct_ms(&mut opt_lats, 0.95);
    let (reused1, dialed1) = pool_stats();

    // 3. Optimized T14: 8 workers x 100 pipelines of 8 statements each (6,400 stmts total)
    let pipe_iters = 100usize;
    let pipe_batch = 8usize;
    let t_pipe = Instant::now();
    let mut pipe_handles = Vec::new();
    for w in 0..workers {
        let db_c = db.clone();
        pipe_handles.push(tokio::spawn(async move {
            let conn = db_c.connect().unwrap();
            let mut lats = Vec::with_capacity(pipe_iters);
            for i in 0..pipe_iters {
                let base_id = ((w * pipe_iters + i) * pipe_batch) % 990 + 1;
                let stmts: Vec<(&str, Vec<RdbValue>)> = (0..pipe_batch)
                    .map(|k| {
                        (
                            "SELECT id, name, val FROM bench WHERE id = ?",
                            vec![RdbValue::Integer((base_id + k) as i64)],
                        )
                    })
                    .collect();
                let s = Instant::now();
                let out = conn.execute_pipeline(&stmts).await.unwrap();
                std::hint::black_box(out);
                lats.push(s.elapsed().as_micros() as u64);
            }
            lats
        }));
    }
    let mut pipe_lats = Vec::new();
    for h in pipe_handles {
        pipe_lats.extend(h.await.unwrap());
    }
    let pipe_secs = t_pipe.elapsed().as_secs_f64();
    let pipe_stmt_qps = (workers * pipe_iters * pipe_batch) as f64 / pipe_secs;
    let pipe_per_stmt_p95_ms = pct_ms(&mut pipe_lats, 0.95) / pipe_batch as f64;

    // 4. T16 Large 1,000-row resultset decode: serde_json::Value vs strongly-typed PipelineResp
    let mut sample_rows = Vec::with_capacity(1000);
    for i in 1..=1000i64 {
        sample_rows.push(json!([
            { "type": "integer", "value": i.to_string() },
            { "type": "text", "value": format!("symbol_name_{i:06}") },
            { "type": "float", "value": (i as f64) * 0.25 },
            { "type": "text", "value": "src/sql/hrana/proto.rs" },
            { "type": "null" }
        ]));
    }
    let payload_bytes = serde_json::to_vec(&json!({
        "baton": null,
        "base_url": null,
        "results": [{
            "type": "ok",
            "response": {
                "type": "execute",
                "result": {
                    "cols": [
                        { "name": "id", "decltype": "INTEGER" },
                        { "name": "name", "decltype": "TEXT" },
                        { "name": "score", "decltype": "REAL" },
                        { "name": "path", "decltype": "TEXT" },
                        { "name": "extra", "decltype": "TEXT" }
                    ],
                    "rows": sample_rows,
                    "affected_row_count": 0,
                    "last_insert_rowid": null,
                    "replication_index": null,
                    "rows_read": 1000,
                    "rows_written": 0,
                    "query_duration_ms": 1.0
                }
            }
        }]
    }))
    .unwrap();
    let t_val_dec = Instant::now();
    for _ in 0..50 {
        let v: Json = serde_json::from_slice(&payload_bytes).unwrap();
        std::hint::black_box(v);
    }
    let val_decode_50_ms = t_val_dec.elapsed().as_secs_f64() * 1000.0;
    let t_typed_dec = Instant::now();
    for _ in 0..50 {
        let v: PipelineResp = serde_json::from_slice(&payload_bytes).unwrap();
        std::hint::black_box(v);
    }
    let typed_decode_50_ms = t_typed_dec.elapsed().as_secs_f64() * 1000.0;

    let keepalive_qps_speedup = opt_qps / base_qps;
    let pipeline_qps_speedup = pipe_stmt_qps / base_qps;
    let keepalive_p95_drop_pct = (1.0 - opt_p95_ms / base_p95_ms) * 100.0;
    let pipeline_p95_drop_pct = (1.0 - pipe_per_stmt_p95_ms / base_p95_ms) * 100.0;
    let typed_decode_speedup = val_decode_50_ms / typed_decode_50_ms;

    println!(
        "{{\n  \"baseline_short_conn_qps\": {base_qps:.2},\n  \"baseline_short_conn_p95_ms\": {base_p95_ms:.3},\n  \"keepalive_typed_qps\": {opt_qps:.2},\n  \"keepalive_typed_p95_ms\": {opt_p95_ms:.3},\n  \"keepalive_qps_speedup_x\": {keepalive_qps_speedup:.2},\n  \"keepalive_p95_drop_pct\": {keepalive_p95_drop_pct:.2},\n  \"keepalive_pool_reused\": {},\n  \"keepalive_pool_dialed\": {},\n  \"pipeline_8stmt_effective_qps\": {pipe_stmt_qps:.2},\n  \"pipeline_8stmt_per_stmt_p95_ms\": {pipe_per_stmt_p95_ms:.3},\n  \"pipeline_qps_speedup_x\": {pipeline_qps_speedup:.2},\n  \"pipeline_p95_drop_pct\": {pipeline_p95_drop_pct:.2},\n  \"t16_1000row_value_decode_50x_ms\": {val_decode_50_ms:.2},\n  \"t16_1000row_typed_decode_50x_ms\": {typed_decode_50_ms:.2},\n  \"t16_typed_decode_speedup_x\": {typed_decode_speedup:.2}\n}}",
        reused1 - reused0,
        dialed1 - dialed0
    );

    for s in servers {
        s.abort();
    }
    drop(setup);
    drop(db);
    drop(shared);
    let _ = std::fs::remove_dir_all(&dir);
}
