//! Release real-`fdatasync` (`SyncMode::Full`, `RPO=0`) before/after benchmark for `33-1`:
//! 1) 100-doc ES `_bulk` `update` atomic single-`fdatasync` wave vs serial `ops_ext::update_doc`
//! 2) 500-doc ES `_mget` index-grouped `multi_get` + zero-copy raw JSON splice vs serial `get_doc`

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rdb::cluster_port::legacy_guard;
use rdb::conf::Config;
use rdb::es::{aliases, bulk, mget_fast, ops_ext, write};
use rdb::search::hot_cache;
use rdb::state::{stub_raft, Mode, Shared};
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::store;
use serde_json::{json, Value};

fn r1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn r2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }

fn open_shared(tag: &str) -> Result<(PathBuf, Arc<Shared>), String> {
    let dir = std::env::temp_dir().join(format!("rdb-bench-33-1-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {tag}: {e}"))?;
    let conf = Config {
        bind: "127.0.0.1:0".into(),
        store_path: dir.to_string_lossy().into_owned(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let st = store::open(&dir.join("store").to_string_lossy())?;
    if store::open_sync_mode(&st) != store::SyncMode::Full {
        return Err("store must run in SyncMode::Full".into());
    }
    let sh = Arc::new(Shared {
        mode: Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(stub_raft(&conf))),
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
    Ok((dir, sh))
}

fn serial_mget_baseline(shared: &Shared, reqs: &[(&str, String)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(reqs.len());
    for (idx, id) in reqs {
        let target = aliases::resolve_one(shared, idx);
        match write::get_doc(shared, &target, id) {
            Ok(Some((_, rec))) => {
                let src: Value = serde_json::from_slice(&rec.doc).unwrap_or(Value::Null);
                out.push(json!({"_index": target, "_id": id, "_version": 1, "found": true, "_source": src}));
            }
            Ok(None) => out.push(json!({"_index": target, "_id": id, "found": false})),
            Err(e) => out.push(json!({"_index": target, "_id": id, "error": {"type": e.es_type, "reason": e.reason}})),
        }
    }
    serde_json::to_vec(&json!({"docs": out})).unwrap_or_default()
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let mapping = br#"{"mappings":{"properties":{
        "title":{"type":"text"},
        "tag":{"type":"keyword"},
        "score":{"type":"long"}
    }}}"#;

    // --- 1. 100-doc _bulk update (SyncMode::Full real fdatasync) ---
    let (d_ser, sh_ser) = open_shared("upd-ser")?;
    let (d_bat, sh_bat) = open_shared("upd-bat")?;
    write::create_index(&sh_ser, "docs", mapping).await.map_err(|e| e.reason)?;
    write::create_index(&sh_bat, "docs", mapping).await.map_err(|e| e.reason)?;

    let mut seed = String::with_capacity(64 * 1024);
    for i in 0..200usize {
        seed.push_str(&format!(
            "{{\"index\":{{\"_id\":\"d{i:04}\"}}}}\n{{\"title\":\"orkv search engine doc {i}\",\"tag\":\"t{}\",\"score\":{i},\"meta\":{{\"v\":1,\"keep\":\"ok\"}}}}\n",
            i % 8
        ));
    }
    let _ = bulk::run_bulk(&sh_ser, "docs", seed.as_bytes()).await;
    let _ = bulk::run_bulk(&sh_bat, "docs", seed.as_bytes()).await;

    let make_partial_round = |r: usize| -> (Vec<(String, Vec<u8>)>, Vec<u8>) {
        let mut pairs = Vec::with_capacity(100);
        let mut nd = String::with_capacity(24 * 1024);
        for i in 0..100usize {
            let id = format!("d{i:04}");
            let body = format!("{{\"doc\":{{\"score\":{},\"meta\":{{\"v\":{r}}}}}}}", i + 1000 + r);
            nd.push_str(&format!("{{\"update\":{{\"_id\":\"{id}\"}}}}\n{body}\n"));
            pairs.push((id, body.into_bytes()));
        }
        (pairs, nd.into_bytes())
    };
    let make_text_round = |r: usize| -> Vec<u8> {
        let mut nd = String::with_capacity(32 * 1024);
        for i in 0..100usize {
            let id = format!("d{i:04}");
            let body = format!("{{\"doc\":{{\"title\":\"orkv search updated {i} rev{r}\",\"score\":{},\"meta\":{{\"v\":{r}}}}}}}", i + 2000 + r);
            nd.push_str(&format!("{{\"update\":{{\"_id\":\"{id}\"}}}}\n{body}\n"));
        }
        nd.into_bytes()
    };

    // Warmup
    let (warm_pairs, warm_nd) = make_partial_round(0);
    for (id, body) in warm_pairs.iter().take(5) {
        let _ = ops_ext::update_doc(&sh_ser, "docs", id, body).await;
    }
    let _ = bulk::run_bulk(&sh_bat, "docs", &warm_nd).await;

    let ser_rounds = 3usize;
    let ser_sets: Vec<_> = (1..=ser_rounds).map(|r| make_partial_round(r).0).collect();
    let t_ser = Instant::now();
    for pairs in &ser_sets {
        for (id, body) in pairs {
            ops_ext::update_doc(&sh_ser, "docs", id, body).await.map_err(|e| e.reason)?;
        }
    }
    let ser_secs = t_ser.elapsed().as_secs_f64();
    let ser_dps = (ser_rounds * 100) as f64 / ser_secs;

    let bat_rounds = 50usize;
    let bat_sets: Vec<_> = (1..=bat_rounds).map(|r| make_partial_round(r).1).collect();
    let t_bat = Instant::now();
    for nd in &bat_sets {
        let rep = bulk::run_bulk(&sh_bat, "docs", nd).await;
        if rep.status != 200 {
            return Err(format!("bulk update failed: status {}", rep.status));
        }
    }
    let bat_secs = t_bat.elapsed().as_secs_f64();
    let bat_dps = (bat_rounds * 100) as f64 / bat_secs;
    let upd_speedup = bat_dps / ser_dps;

    // Also measure text+numeric partial update wave (every doc mutates BM25 postings too!)
    let txt_rounds = 30usize;
    let txt_sets: Vec<_> = (1..=txt_rounds).map(make_text_round).collect();
    let t_txt = Instant::now();
    for nd in &txt_sets {
        let rep = bulk::run_bulk(&sh_bat, "docs", nd).await;
        if rep.status != 200 {
            return Err(format!("bulk text update failed: status {}", rep.status));
        }
    }
    let txt_secs = t_txt.elapsed().as_secs_f64();
    let txt_dps = (txt_rounds * 100) as f64 / txt_secs;
    let txt_speedup = txt_dps / ser_dps;

    // Parity check
    let (final_pairs, final_nd) = make_partial_round(999);
    ops_ext::update_doc(&sh_ser, "docs", &final_pairs[42].0, &final_pairs[42].1).await.map_err(|e| e.reason)?;
    // Apply same text round 30 to sh_ser[42] before final partial update so both match exactly
    let txt_last = format!("{{\"doc\":{{\"title\":\"orkv search updated 42 rev{txt_rounds}\",\"score\":{},\"meta\":{{\"v\":{txt_rounds}}}}}}}", 42 + 2000 + txt_rounds);
    ops_ext::update_doc(&sh_ser, "docs", "d0042", txt_last.as_bytes()).await.map_err(|e| e.reason)?;
    ops_ext::update_doc(&sh_ser, "docs", &final_pairs[42].0, &final_pairs[42].1).await.map_err(|e| e.reason)?;
    let _ = bulk::run_bulk(&sh_bat, "docs", &final_nd).await;
    let (_, rec_s) = write::get_doc(&sh_ser, "docs", "d0042").map_err(|e| e.reason)?.ok_or("missing d0042 ser")?;
    let (_, rec_b) = write::get_doc(&sh_bat, "docs", "d0042").map_err(|e| e.reason)?.ok_or("missing d0042 bat")?;
    let vs: Value = serde_json::from_slice(&rec_s.doc).map_err(|e| e.to_string())?;
    let vb: Value = serde_json::from_slice(&rec_b.doc).map_err(|e| e.to_string())?;
    if vs != vb {
        return Err(format!("update parity mismatch: {vs} != {vb}"));
    }

    // --- 2. 500-doc _mget (cold-cache AND warm-cache) ---
    let (d_mg, sh_mg) = open_shared("mget")?;
    write::create_index(&sh_mg, "mg_a", mapping).await.map_err(|e| e.reason)?;
    write::create_index(&sh_mg, "mg_b", mapping).await.map_err(|e| e.reason)?;
    let _ = aliases::put_alias(&sh_mg, "mg_a", "alias_a");
    let mut seed_a = String::with_capacity(128 * 1024);
    let mut seed_b = String::with_capacity(128 * 1024);
    for i in 0..500usize {
        let doc = format!("{{\"title\":\"mget document payload number {i} for benchmark\",\"tag\":\"g{}\",\"score\":{i},\"extra\":\"payload-{i:04}\"}}\n", i % 10);
        seed_a.push_str(&format!("{{\"index\":{{\"_id\":\"a{i:04}\"}}}}\n{doc}"));
        seed_b.push_str(&format!("{{\"index\":{{\"_id\":\"b{i:04}\"}}}}\n{doc}"));
    }
    let _ = bulk::run_bulk(&sh_mg, "mg_a", seed_a.as_bytes()).await;
    let _ = bulk::run_bulk(&sh_mg, "mg_b", seed_b.as_bytes()).await;

    let mut req_pairs: Vec<(&str, String)> = Vec::with_capacity(500);
    let mut docs_json = Vec::with_capacity(500);
    for i in 0..250usize {
        req_pairs.push(("alias_a", format!("a{i:04}")));
        docs_json.push(json!({"_index": "alias_a", "_id": format!("a{i:04}")}));
        req_pairs.push(("mg_b", format!("b{i:04}")));
        docs_json.push(json!({"_index": "mg_b", "_id": format!("b{i:04}")}));
    }
    let mget_body = serde_json::to_vec(&json!({"docs": docs_json})).map_err(|e| e.to_string())?;

    let pa = legacy_guard::key_prefix_for(&sh_mg, b"mg_a");
    let pb = legacy_guard::key_prefix_for(&sh_mg, b"mg_b");
    hot_cache::invalidate(&sh_mg.store, &pa, b"mg_a");
    hot_cache::invalidate(&sh_mg.store, &pb, b"mg_b");
    let ser_v: Value = serde_json::from_slice(&serial_mget_baseline(&sh_mg, &req_pairs)).map_err(|e| e.to_string())?;
    hot_cache::invalidate(&sh_mg.store, &pa, b"mg_a");
    hot_cache::invalidate(&sh_mg.store, &pb, b"mg_b");
    let fst_v: Value = serde_json::from_slice(&mget_fast::mget_endpoint(&sh_mg, None, &mget_body).body).map_err(|e| e.to_string())?;
    if ser_v != fst_v {
        return Err("mget semantic parity mismatch".into());
    }

    let cold_iters = 20usize;
    let mut ser_cold_ns = 0u128;
    for _ in 0..cold_iters {
        hot_cache::invalidate(&sh_mg.store, &pa, b"mg_a");
        hot_cache::invalidate(&sh_mg.store, &pb, b"mg_b");
        let t = Instant::now();
        let b = serial_mget_baseline(&sh_mg, &req_pairs);
        std::hint::black_box(b);
        ser_cold_ns += t.elapsed().as_nanos();
    }
    let mut fst_cold_ns = 0u128;
    for _ in 0..cold_iters {
        hot_cache::invalidate(&sh_mg.store, &pa, b"mg_a");
        hot_cache::invalidate(&sh_mg.store, &pb, b"mg_b");
        let t = Instant::now();
        let rep = mget_fast::mget_endpoint(&sh_mg, None, &mget_body);
        std::hint::black_box(rep.body);
        fst_cold_ns += t.elapsed().as_nanos();
    }
    let cold_ser_ms = (ser_cold_ns as f64 / cold_iters as f64) / 1e6;
    let cold_fst_ms = (fst_cold_ns as f64 / cold_iters as f64) / 1e6;
    let cold_speedup = cold_ser_ms / cold_fst_ms;

    let _ = serial_mget_baseline(&sh_mg, &req_pairs);
    let warm_iters = 100usize;
    let t_ws = Instant::now();
    for _ in 0..warm_iters {
        let b = serial_mget_baseline(&sh_mg, &req_pairs);
        std::hint::black_box(b);
    }
    let warm_ser_ms = t_ws.elapsed().as_secs_f64() * 1e3 / warm_iters as f64;
    let t_wf = Instant::now();
    for _ in 0..warm_iters {
        let rep = mget_fast::mget_endpoint(&sh_mg, None, &mget_body);
        std::hint::black_box(rep.body);
    }
    let warm_fst_ms = t_wf.elapsed().as_secs_f64() * 1e3 / warm_iters as f64;
    let warm_speedup = warm_ser_ms / warm_fst_ms;

    let report = json!({
        "todo": "33-1",
        "sync_mode": "SyncMode::Full (real fdatasync, RPO=0)",
        "es_bulk_update_100": {
            "batch_size": 100,
            "serial_docs_per_sec": r1(ser_dps),
            "batch_docs_per_sec": r1(bat_dps),
            "serial_ms_per_100": r2(ser_secs * 1e3 / ser_rounds as f64),
            "batch_ms_per_100": r2(bat_secs * 1e3 / bat_rounds as f64),
            "speedup_x": r2(upd_speedup),
            "text_plus_numeric_batch_docs_per_sec": r1(txt_dps),
            "text_plus_numeric_speedup_x": r2(txt_speedup),
            "parity_verified": true,
            "pass_gate_25k_and_30x": bat_dps >= 25_000.0 && upd_speedup >= 30.0
        },
        "es_mget_500_cold": {
            "docs": 500,
            "serial_ms": r2(cold_ser_ms),
            "grouped_zero_copy_ms": r2(cold_fst_ms),
            "grouped_docs_per_sec": r1(500.0 / (cold_fst_ms / 1e3)),
            "speedup_x": r2(cold_speedup),
            "parity_verified": true,
            "pass_gate_10x": cold_speedup >= 10.0
        },
        "es_mget_500_warm": {
            "docs": 500,
            "serial_ms": r2(warm_ser_ms),
            "grouped_zero_copy_ms": r2(warm_fst_ms),
            "grouped_docs_per_sec": r1(500.0 / (warm_fst_ms / 1e3)),
            "speedup_x": r2(warm_speedup),
            "parity_verified": true,
            "pass_gate_10x": warm_speedup >= 10.0
        },
        "ok": bat_dps >= 25_000.0 && upd_speedup >= 30.0 && cold_speedup >= 10.0 && warm_speedup >= 10.0
    });
    let out_str = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    std::fs::write("evidence/33-1-es-bulk-update-mget-perf.json", format!("{out_str}\n"))
        .map_err(|e| e.to_string())?;
    println!("{out_str}");

    let _ = std::fs::remove_dir_all(&d_ser);
    let _ = std::fs::remove_dir_all(&d_bat);
    let _ = std::fs::remove_dir_all(&d_mg);
    if !report["ok"].as_bool().unwrap_or(false) {
        return Err("33-1 perf gate not met".into());
    }
    Ok(())
}
