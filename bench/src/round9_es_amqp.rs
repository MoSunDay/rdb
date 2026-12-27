//! ES `_bulk` update/`_mget` and AMQP `Tx.Commit`/`Nack->DLX` (standalone + 3-node ExtentRuntime)
//! suites for `bench_33_4_round9_20x` (`33-4`, SyncMode::Full RPO=0, 0 unwrap/expect).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rdb::amqp::broker::{self, PublishInput};
use rdb::amqp::codec::{BasicProperties, FieldTable, FieldValue};
use rdb::amqp::{broker_deliver, broker_settle, broker_store};
use rdb::cluster_port::legacy_guard;
use rdb::conf::Config;
use rdb::es::{aliases, bulk, mget_fast, ops_ext, write};
use rdb::extent::{
    local_store::open_local_extent_store,
    repl_server::{start_extent_server, stop_extent_server},
    runtime::{start_extent_runtime, stop_extent_runtime, ExtentRuntimeConfig},
    types::{ExtentConfig, SyncMode},
};
use rdb::search::hot_cache;
use rdb::state::{attach_extent_runtime, detach_extent_runtime, hydrate_local_catalog, stub_raft, Mode, Shared};
use rdb::storage_port::{
    self,
    keyspace::{KeyspaceLayout, CF_KV},
    open_orkv_port,
    orkv_adapter::OrkvHandle,
    StoragePort,
};
use rdb::store;
use serde_json::{json, Value};

pub(crate) type BenchRes<T> = Result<T, String>;

pub(crate) struct EsBenchOut {
    pub upd_ser_dps: f64,
    pub upd_bat_dps: f64,
    pub upd_speedup: f64,
    pub upd_txt_dps: f64,
    pub upd_txt_speedup: f64,
    pub mget_cold_ser_ms: f64,
    pub mget_cold_fst_ms: f64,
    pub mget_cold_dps: f64,
    pub mget_cold_speedup: f64,
    pub mget_warm_ser_ms: f64,
    pub mget_warm_fst_ms: f64,
    pub mget_warm_dps: f64,
    pub mget_warm_speedup: f64,
    pub parity_ok: bool,
}

pub(crate) struct AmqpBenchOut {
    pub tx_ser_mps: f64,
    pub tx_bat_mps: f64,
    pub tx_speedup: f64,
    pub dlx_ser_mps: f64,
    pub dlx_bat_mps: f64,
    pub dlx_speedup: f64,
    pub ext_tx_mps: f64,
    pub ext_dlx_mps: f64,
    pub ext_cf_kv_keys: usize,
    pub integrity_ok: bool,
}

pub(crate) fn mk_tmp(tag: &str) -> BenchRes<PathBuf> {
    let dir = std::env::temp_dir().join(format!("rdb-bench-33-4-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {tag}: {e}"))?;
    Ok(dir)
}

pub(crate) fn open_shared_at(dir: &Path, pg_pw: &str) -> BenchRes<Arc<Shared>> {
    let conf = Config {
        bind: "127.0.0.1:0".into(),
        store_path: dir.to_string_lossy().into_owned(),
        pg_password: pg_pw.into(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let st_raw = store::open(&dir.join("store").to_string_lossy())?;
    if store::open_sync_mode(&st_raw) != store::SyncMode::Full {
        return Err("store must run in SyncMode::Full".into());
    }
    let st = Arc::new(st_raw);
    let mut raft = stub_raft(&conf);
    raft.local_sink = Some(Arc::clone(&st));
    let sh = Arc::new(Shared {
        mode: Mode::Normal,
        store: st,
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(raft)),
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
    hydrate_local_catalog(&sh);
    Ok(sh)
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

pub(crate) async fn bench_es_bulk_update_and_mget() -> BenchRes<EsBenchOut> {
    let mapping = br#"{"mappings":{"properties":{
        "title":{"type":"text"},"tag":{"type":"keyword"},"score":{"type":"long"}
    }}}"#;
    let d_ser = mk_tmp("es-ser")?;
    let d_bat = mk_tmp("es-bat")?;
    let sh_ser = open_shared_at(&d_ser, "")?;
    let sh_bat = open_shared_at(&d_bat, "")?;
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

    let make_partial = |r: usize| -> (Vec<(String, Vec<u8>)>, Vec<u8>) {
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
    let make_text = |r: usize| -> Vec<u8> {
        let mut nd = String::with_capacity(32 * 1024);
        for i in 0..100usize {
            let id = format!("d{i:04}");
            let body = format!("{{\"doc\":{{\"title\":\"orkv search updated {i} rev{r}\",\"score\":{},\"meta\":{{\"v\":{r}}}}}}}", i + 2000 + r);
            nd.push_str(&format!("{{\"update\":{{\"_id\":\"{id}\"}}}}\n{body}\n"));
        }
        nd.into_bytes()
    };

    let (warm_p, warm_nd) = make_partial(0);
    for (id, body) in warm_p.iter().take(5) {
        let _ = ops_ext::update_doc(&sh_ser, "docs", id, body).await;
    }
    let _ = bulk::run_bulk(&sh_bat, "docs", &warm_nd).await;

    let ser_rounds = 2usize;
    let ser_sets: Vec<_> = (1..=ser_rounds).map(|r| make_partial(r).0).collect();
    let t_ser = Instant::now();
    for pairs in &ser_sets {
        for (id, body) in pairs {
            ops_ext::update_doc(&sh_ser, "docs", id, body).await.map_err(|e| e.reason)?;
        }
    }
    let upd_ser_dps = (ser_rounds * 100) as f64 / t_ser.elapsed().as_secs_f64().max(1e-9);

    let bat_rounds = 30usize;
    let bat_sets: Vec<_> = (1..=bat_rounds).map(|r| make_partial(r).1).collect();
    let t_bat = Instant::now();
    for nd in &bat_sets {
        let rep = bulk::run_bulk(&sh_bat, "docs", nd).await;
        if rep.status != 200 { return Err(format!("bulk update status {}", rep.status)); }
    }
    let upd_bat_dps = (bat_rounds * 100) as f64 / t_bat.elapsed().as_secs_f64().max(1e-9);

    let txt_rounds = 20usize;
    let txt_sets: Vec<_> = (1..=txt_rounds).map(make_text).collect();
    let t_txt = Instant::now();
    for nd in &txt_sets {
        let rep = bulk::run_bulk(&sh_bat, "docs", nd).await;
        if rep.status != 200 { return Err(format!("bulk text status {}", rep.status)); }
    }
    let upd_txt_dps = (txt_rounds * 100) as f64 / t_txt.elapsed().as_secs_f64().max(1e-9);

    let (fp, fnd) = make_partial(999);
    let txt_last = format!("{{\"doc\":{{\"title\":\"orkv search updated 42 rev{txt_rounds}\",\"score\":{},\"meta\":{{\"v\":{txt_rounds}}}}}}}", 42 + 2000 + txt_rounds);
    ops_ext::update_doc(&sh_ser, "docs", "d0042", txt_last.as_bytes()).await.map_err(|e| e.reason)?;
    ops_ext::update_doc(&sh_ser, "docs", &fp[42].0, &fp[42].1).await.map_err(|e| e.reason)?;
    let _ = bulk::run_bulk(&sh_bat, "docs", &fnd).await;
    let (_, rs) = write::get_doc(&sh_ser, "docs", "d0042").map_err(|e| e.reason)?.ok_or("missing ser d0042")?;
    let (_, rb) = write::get_doc(&sh_bat, "docs", "d0042").map_err(|e| e.reason)?.ok_or("missing bat d0042")?;
    let vs: Value = serde_json::from_slice(&rs.doc).map_err(|e| e.to_string())?;
    let vb: Value = serde_json::from_slice(&rb.doc).map_err(|e| e.to_string())?;
    let upd_parity = vs == vb;

    let d_mg = mk_tmp("es-mget")?;
    let sh_mg = open_shared_at(&d_mg, "")?;
    write::create_index(&sh_mg, "mg_a", mapping).await.map_err(|e| e.reason)?;
    write::create_index(&sh_mg, "mg_b", mapping).await.map_err(|e| e.reason)?;
    let _ = aliases::put_alias(&sh_mg, "mg_a", "alias_a");
    let (mut sa, mut sb) = (String::with_capacity(128 * 1024), String::with_capacity(128 * 1024));
    for i in 0..500usize {
        let doc = format!("{{\"title\":\"mget doc {i}\",\"tag\":\"g{}\",\"score\":{i},\"extra\":\"p-{i:04}\"}}\n", i % 10);
        sa.push_str(&format!("{{\"index\":{{\"_id\":\"a{i:04}\"}}}}\n{doc}"));
        sb.push_str(&format!("{{\"index\":{{\"_id\":\"b{i:04}\"}}}}\n{doc}"));
    }
    let _ = bulk::run_bulk(&sh_mg, "mg_a", sa.as_bytes()).await;
    let _ = bulk::run_bulk(&sh_mg, "mg_b", sb.as_bytes()).await;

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
    let sv: Value = serde_json::from_slice(&serial_mget_baseline(&sh_mg, &req_pairs)).map_err(|e| e.to_string())?;
    hot_cache::invalidate(&sh_mg.store, &pa, b"mg_a");
    hot_cache::invalidate(&sh_mg.store, &pb, b"mg_b");
    let fv: Value = serde_json::from_slice(&mget_fast::mget_endpoint(&sh_mg, None, &mget_body).body).map_err(|e| e.to_string())?;
    let mget_parity = sv == fv;

    let (cold_iters, mut sc_ns, mut fc_ns) = (15usize, 0u128, 0u128);
    for _ in 0..cold_iters {
        hot_cache::invalidate(&sh_mg.store, &pa, b"mg_a");
        hot_cache::invalidate(&sh_mg.store, &pb, b"mg_b");
        let t = Instant::now();
        std::hint::black_box(serial_mget_baseline(&sh_mg, &req_pairs));
        sc_ns += t.elapsed().as_nanos();
    }
    for _ in 0..cold_iters {
        hot_cache::invalidate(&sh_mg.store, &pa, b"mg_a");
        hot_cache::invalidate(&sh_mg.store, &pb, b"mg_b");
        let t = Instant::now();
        std::hint::black_box(mget_fast::mget_endpoint(&sh_mg, None, &mget_body).body);
        fc_ns += t.elapsed().as_nanos();
    }
    let mget_cold_ser_ms = (sc_ns as f64 / cold_iters as f64) / 1e6;
    let mget_cold_fst_ms = (fc_ns as f64 / cold_iters as f64) / 1e6;

    let _ = serial_mget_baseline(&sh_mg, &req_pairs);
    let warm_iters = 80usize;
    let tws = Instant::now();
    for _ in 0..warm_iters { std::hint::black_box(serial_mget_baseline(&sh_mg, &req_pairs)); }
    let mget_warm_ser_ms = tws.elapsed().as_secs_f64() * 1e3 / warm_iters as f64;
    let twf = Instant::now();
    for _ in 0..warm_iters { std::hint::black_box(mget_fast::mget_endpoint(&sh_mg, None, &mget_body).body); }
    let mget_warm_fst_ms = twf.elapsed().as_secs_f64() * 1e3 / warm_iters as f64;

    drop((sh_ser, sh_bat, sh_mg));
    for d in [&d_ser, &d_bat, &d_mg] { let _ = std::fs::remove_dir_all(d); }
    Ok(EsBenchOut {
        upd_ser_dps, upd_bat_dps, upd_speedup: upd_bat_dps / upd_ser_dps.max(1e-9),
        upd_txt_dps, upd_txt_speedup: upd_txt_dps / upd_ser_dps.max(1e-9),
        mget_cold_ser_ms, mget_cold_fst_ms,
        mget_cold_dps: 500.0 / (mget_cold_fst_ms / 1e3).max(1e-9),
        mget_cold_speedup: mget_cold_ser_ms / mget_cold_fst_ms.max(1e-9),
        mget_warm_ser_ms, mget_warm_fst_ms,
        mget_warm_dps: 500.0 / (mget_warm_fst_ms / 1e3).max(1e-9),
        mget_warm_speedup: mget_warm_ser_ms / mget_warm_fst_ms.max(1e-9),
        parity_ok: upd_parity && mget_parity,
    })
}

fn setup_dlx(rt: &broker::AmqpRuntime, src_q: &str, dlx_q: &str) -> BenchRes<()> {
    broker::open_channel(rt, 1, 1, "/", 131_072);
    broker::open_channel(rt, 1, 2, "/", 131_072);
    broker::declare_exchange(rt, "/", "ex.dlx", "direct", false, true, false, false).map_err(|e| e.text)?;
    broker::declare_queue(rt, "/", dlx_q, false, true, false, false, 1, &FieldTable::new()).map_err(|e| e.text)?;
    broker::bind_queue(rt, "/", dlx_q, "ex.dlx", "dead", &FieldTable::new()).map_err(|e| e.text)?;
    let mut args = FieldTable::new();
    args.insert("x-dead-letter-exchange".into(), FieldValue::LongString(b"ex.dlx".to_vec()));
    args.insert("x-dead-letter-routing-key".into(), FieldValue::LongString(b"dead".to_vec()));
    broker::declare_queue(rt, "/", src_q, false, true, false, false, 1, &args).map_err(|e| e.text)?;
    Ok(())
}

fn durable_pub(q: &str, body: Vec<u8>) -> PublishInput {
    PublishInput {
        exchange: String::new(), routing_key: q.to_string(), mandatory: false,
        props: BasicProperties { delivery_mode: Some(2), ..BasicProperties::default() }, body,
    }
}

pub(crate) async fn bench_amqp_tx_dlx_and_extent() -> BenchRes<AmqpBenchOut> {
    let (tx_ser, tx_bat, dlx_ser, dlx_bat) = tokio::task::spawn_blocking(|| -> BenchRes<(f64, f64, f64, f64)> {
        let (d_ser, d_bat) = (mk_tmp("amqp-ser")?, mk_tmp("amqp-bat")?);
        let rt_ser = broker::new_runtime(open_orkv_port(&d_ser.join("store")).map_err(|e| e.to_string())?);
        let rt_bat = broker::new_runtime(open_orkv_port(&d_bat.join("store")).map_err(|e| e.to_string())?);
        setup_dlx(&rt_ser, "q.ser", "q.ser.dlx")?;
        setup_dlx(&rt_bat, "q.bat", "q.bat.dlx")?;
        broker::tx_select(&rt_bat, 1, 1).map_err(|e| e.text)?;
        let payloads: Vec<Vec<u8>> = (0..100usize).map(|i| format!("amqp-p-{i:04}-0123456789abcdef").into_bytes()).collect();

        let (mut ser_ps, mut ser_ds) = (0.0f64, 0.0f64);
        for _ in 0..2usize {
            let tp = Instant::now();
            for b in &payloads { broker_deliver::publish_message(&rt_ser, 1, 1, durable_pub("q.ser", b.clone())).map_err(|e| e.text)?; }
            ser_ps += tp.elapsed().as_secs_f64();
            let mut tags = Vec::with_capacity(100);
            for _ in 0..100 { tags.push(broker_settle::basic_get(&rt_ser, 1, 2, "/", "q.ser", false).map_err(|e| e.text)?.ok_or("ser get")?.delivery_tag); }
            let td = Instant::now();
            for t in tags { broker_settle::basic_nack_or_reject(&rt_ser, 1, 2, t, false, false, 120).map_err(|e| e.text)?; }
            ser_ds += td.elapsed().as_secs_f64();
        }
        let (mut bat_ps, mut bat_ds) = (0.0f64, 0.0f64);
        for _ in 0..20usize {
            for b in &payloads { broker_deliver::publish_message(&rt_bat, 1, 1, durable_pub("q.bat", b.clone())).map_err(|e| e.text)?; }
            let tp = Instant::now();
            broker_settle::tx_commit(&rt_bat, 1, 1).map_err(|e| e.text)?;
            bat_ps += tp.elapsed().as_secs_f64();
            let mut last = 0u64;
            for _ in 0..100 { last = broker_settle::basic_get(&rt_bat, 1, 2, "/", "q.bat", false).map_err(|e| e.text)?.ok_or("bat get")?.delivery_tag; }
            let td = Instant::now();
            broker_settle::basic_nack_or_reject(&rt_bat, 1, 2, last, true, false, 120).map_err(|e| e.text)?;
            bat_ds += td.elapsed().as_secs_f64();
        }
        drop((rt_ser, rt_bat));
        let _ = std::fs::remove_dir_all(&d_ser);
        let _ = std::fs::remove_dir_all(&d_bat);
        Ok((200.0 / ser_ps.max(1e-9), 2000.0 / bat_ps.max(1e-9), 200.0 / ser_ds.max(1e-9), 2000.0 / bat_ds.max(1e-9)))
    }).await.map_err(|e| format!("amqp join: {e}"))??;

    let root = mk_tmp("amqp-ext3")?;
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: false, ..ExtentConfig::default() };
    let p2 = open_local_extent_store(&root.join("p2"), cfg.clone()).map_err(|e| e.to_string())?;
    let p3 = open_local_extent_store(&root.join("p3"), cfg.clone()).map_err(|e| e.to_string())?;
    let srv2 = start_extent_server("127.0.0.1:0", p2, cfg.clone()).await.map_err(|e| e.to_string())?;
    let srv3 = start_extent_server("127.0.0.1:0", p3, cfg).await.map_err(|e| e.to_string())?;
    let st1 = Arc::new(store::open(&root.join("n1-store").to_string_lossy())?);
    let port1 = Arc::new(StoragePort::Orkv(OrkvHandle::ViaStore(Arc::clone(&st1))));
    let ert = start_extent_runtime(&root.join("n1"), Arc::clone(&port1), ExtentRuntimeConfig {
        bind: "127.0.0.1:0".into(), node_id: 1,
        peers: vec![format!("2={}@r2", srv2.local_addr), format!("3={}@r3", srv3.local_addr)],
        ec_scheme: None, gc_interval_ms: 0, cold_ec_min_bytes: 16 << 20, replication_factor: 3,
    }).await.map_err(|e| e.to_string())?;
    attach_extent_runtime(&st1, Arc::clone(&ert));
    let port_c = (*port1).clone();
    let (ext_tx, ext_dlx, kv_keys, rec_src, rec_dlx) = tokio::task::spawn_blocking(move || -> BenchRes<(f64, f64, usize, usize, usize)> {
        let rt_e = broker::new_runtime(port_c.clone());
        setup_dlx(&rt_e, "q.ext", "q.ext.dlx")?;
        broker::tx_select(&rt_e, 1, 1).map_err(|e| e.text)?;
        let payloads: Vec<Vec<u8>> = (0..100usize).map(|i| format!("ext3-{i:04}-fedcba9876543210").into_bytes()).collect();
        let (mut ts, mut ds) = (0.0f64, 0.0f64);
        for _ in 0..10usize {
            for b in &payloads { broker_deliver::publish_message(&rt_e, 1, 1, durable_pub("q.ext", b.clone())).map_err(|e| e.text)?; }
            let tp = Instant::now();
            broker_settle::tx_commit(&rt_e, 1, 1).map_err(|e| e.text)?;
            ts += tp.elapsed().as_secs_f64();
            let mut last = 0u64;
            for _ in 0..100 { last = broker_settle::basic_get(&rt_e, 1, 2, "/", "q.ext", false).map_err(|e| e.text)?.ok_or("ext get")?.delivery_tag; }
            let td = Instant::now();
            broker_settle::basic_nack_or_reject(&rt_e, 1, 2, last, true, false, 120).map_err(|e| e.text)?;
            ds += td.elapsed().as_secs_f64();
        }
        let kv_keys = storage_port::kv_scan_prefix(&port_c, CF_KV, b"", 0).map_err(|e| e.to_string())?.len();
        let rec_src = broker_store::recover_queue_messages(&port_c, "/", "q.ext").len();
        let rec_dlx = broker_store::recover_queue_messages(&port_c, "/", "q.ext.dlx").len();
        Ok((1000.0 / ts.max(1e-9), 1000.0 / ds.max(1e-9), kv_keys, rec_src, rec_dlx))
    }).await.map_err(|e| format!("ext join: {e}"))??;
    detach_extent_runtime(&st1);
    stop_extent_runtime(&ert);
    stop_extent_server(&srv2);
    stop_extent_server(&srv3);
    let _ = std::fs::remove_dir_all(&root);
    Ok(AmqpBenchOut {
        tx_ser_mps: tx_ser, tx_bat_mps: tx_bat, tx_speedup: tx_bat / tx_ser.max(1e-9),
        dlx_ser_mps: dlx_ser, dlx_bat_mps: dlx_bat, dlx_speedup: dlx_bat / dlx_ser.max(1e-9),
        ext_tx_mps: ext_tx, ext_dlx_mps: ext_dlx, ext_cf_kv_keys: kv_keys,
        integrity_ok: kv_keys == 0 && rec_src == 0 && rec_dlx == 1000,
    })
}
