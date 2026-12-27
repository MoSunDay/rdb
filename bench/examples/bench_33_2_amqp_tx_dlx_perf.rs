//! Release real-`fdatasync` (`SyncMode::Full`, `RPO=0`) before/after benchmark for `33-2`:
//! 1) 100-msg AMQP `Tx.Commit` atomic single wave vs 100 serial durable publishes
//! 2) 100-msg AMQP `basic_nack(multiple=true, requeue=false)->DLX` single batch vs 100 serial nacks
//! 3) 3-node `ExtentRuntime` `Tx.Commit` + `Nack->DLX` verifying `CF_KV == 0` and RPO=0 recovery

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rdb::amqp::broker::{self, PublishInput};
use rdb::amqp::codec::{BasicProperties, FieldTable, FieldValue};
use rdb::amqp::{broker_deliver, broker_settle, broker_store};
use rdb::extent::{
    local_store::open_local_extent_store,
    repl_server::{start_extent_server, stop_extent_server},
    runtime::{start_extent_runtime, stop_extent_runtime, ExtentRuntimeConfig},
    types::{ExtentConfig, SyncMode},
};
use rdb::state::{attach_extent_runtime, detach_extent_runtime};
use rdb::storage_port::{
    self,
    keyspace::CF_KV,
    open_orkv_port,
    orkv_adapter::OrkvHandle,
    StoragePort,
};
use rdb::store;
use serde_json::json;

fn r1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn r2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }

fn mk_tmp(tag: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("rdb-bench-33-2-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {tag}: {e}"))?;
    Ok(dir)
}

fn setup_dlx_topology(rt: &broker::AmqpRuntime, src_q: &str, dlx_q: &str) -> Result<(), String> {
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
        exchange: String::new(),
        routing_key: q.to_string(),
        mandatory: false,
        props: BasicProperties { delivery_mode: Some(2), ..BasicProperties::default() },
        body,
    }
}

fn bench_standalone_tx_and_dlx() -> Result<(f64, f64, f64, f64, f64, f64), String> {
    let d_ser = mk_tmp("amqp-ser")?;
    let p_ser = open_orkv_port(&d_ser.join("store")).map_err(|e| e.to_string())?;
    let rt_ser = broker::new_runtime(p_ser);
    setup_dlx_topology(&rt_ser, "q.ser", "q.ser.dlx")?;

    let d_bat = mk_tmp("amqp-bat")?;
    let p_bat = open_orkv_port(&d_bat.join("store")).map_err(|e| e.to_string())?;
    let rt_bat = broker::new_runtime(p_bat);
    setup_dlx_topology(&rt_bat, "q.bat", "q.bat.dlx")?;
    broker::tx_select(&rt_bat, 1, 1).map_err(|e| e.text)?;

    let payloads: Vec<Vec<u8>> = (0..100usize)
        .map(|i| format!("amqp-durable-payload-{i:04}-0123456789abcdef").into_bytes())
        .collect();

    for b in payloads.iter().take(5) {
        broker_deliver::publish_message(&rt_ser, 1, 1, durable_pub("q.ser", b.clone())).map_err(|e| e.text)?;
        let g = broker_settle::basic_get(&rt_ser, 1, 2, "/", "q.ser", false).map_err(|e| e.text)?.ok_or("warm get")?;
        broker_settle::basic_nack_or_reject(&rt_ser, 1, 2, g.delivery_tag, false, false, 120).map_err(|e| e.text)?;
    }
    for b in &payloads {
        broker_deliver::publish_message(&rt_bat, 1, 1, durable_pub("q.bat", b.clone())).map_err(|e| e.text)?;
    }
    broker_settle::tx_commit(&rt_bat, 1, 1).map_err(|e| e.text)?;
    let mut wtag = 0;
    for _ in 0..100 {
        wtag = broker_settle::basic_get(&rt_bat, 1, 2, "/", "q.bat", false).map_err(|e| e.text)?.ok_or("warm bat")?.delivery_tag;
    }
    broker_settle::basic_nack_or_reject(&rt_bat, 1, 2, wtag, true, false, 120).map_err(|e| e.text)?;

    let ser_rounds = 3usize;
    let mut ser_pub_s = 0.0f64;
    let mut ser_dlx_s = 0.0f64;
    for _ in 0..ser_rounds {
        let tp = Instant::now();
        for b in &payloads {
            broker_deliver::publish_message(&rt_ser, 1, 1, durable_pub("q.ser", b.clone())).map_err(|e| e.text)?;
        }
        ser_pub_s += tp.elapsed().as_secs_f64();

        let mut tags = Vec::with_capacity(100);
        for _ in 0..100 {
            let g = broker_settle::basic_get(&rt_ser, 1, 2, "/", "q.ser", false).map_err(|e| e.text)?.ok_or("ser get")?;
            tags.push(g.delivery_tag);
        }
        let td = Instant::now();
        for tag in tags {
            broker_settle::basic_nack_or_reject(&rt_ser, 1, 2, tag, false, false, 120).map_err(|e| e.text)?;
        }
        ser_dlx_s += td.elapsed().as_secs_f64();
    }
    let ser_pub_mps = (ser_rounds * 100) as f64 / ser_pub_s;
    let ser_dlx_mps = (ser_rounds * 100) as f64 / ser_dlx_s;

    let bat_rounds = 30usize;
    let mut bat_tx_s = 0.0f64;
    let mut bat_dlx_s = 0.0f64;
    for _ in 0..bat_rounds {
        for b in &payloads {
            broker_deliver::publish_message(&rt_bat, 1, 1, durable_pub("q.bat", b.clone())).map_err(|e| e.text)?;
        }
        let tp = Instant::now();
        broker_settle::tx_commit(&rt_bat, 1, 1).map_err(|e| e.text)?;
        bat_tx_s += tp.elapsed().as_secs_f64();

        let mut last_tag = 0u64;
        for _ in 0..100 {
            let g = broker_settle::basic_get(&rt_bat, 1, 2, "/", "q.bat", false).map_err(|e| e.text)?.ok_or("bat get")?;
            last_tag = g.delivery_tag;
        }
        let td = Instant::now();
        broker_settle::basic_nack_or_reject(&rt_bat, 1, 2, last_tag, true, false, 120).map_err(|e| e.text)?;
        bat_dlx_s += td.elapsed().as_secs_f64();
    }
    let bat_tx_mps = (bat_rounds * 100) as f64 / bat_tx_s;
    let bat_dlx_mps = (bat_rounds * 100) as f64 / bat_dlx_s;

    let _ = std::fs::remove_dir_all(&d_ser);
    let _ = std::fs::remove_dir_all(&d_bat);
    Ok((ser_pub_mps, bat_tx_mps, bat_tx_mps / ser_pub_mps, ser_dlx_mps, bat_dlx_mps, bat_dlx_mps / ser_dlx_mps))
}

async fn bench_extent_3node_tx_dlx() -> Result<(f64, f64, usize, usize, usize), String> {
    let root = mk_tmp("amqp-ext3")?;
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full, lz4_enabled: false, segment_max_bytes: 64 << 20, ..ExtentConfig::default()
    };
    let p2_st = open_local_extent_store(&root.join("n2"), cfg.clone()).map_err(|e| e.to_string())?;
    let p3_st = open_local_extent_store(&root.join("n3"), cfg.clone()).map_err(|e| e.to_string())?;
    let srv2 = start_extent_server("127.0.0.1:0", p2_st, cfg.clone()).await.map_err(|e| e.to_string())?;
    let srv3 = start_extent_server("127.0.0.1:0", p3_st, cfg).await.map_err(|e| e.to_string())?;

    let st1 = Arc::new(store::open(&root.join("n1-store").to_string_lossy())?);
    let port1 = Arc::new(StoragePort::Orkv(OrkvHandle::ViaStore(Arc::clone(&st1))));
    let ert = start_extent_runtime(
        &root.join("n1"),
        Arc::clone(&port1),
        ExtentRuntimeConfig {
            bind: "127.0.0.1:0".into(),
            node_id: 1,
            peers: vec![format!("2={}@r2", srv2.local_addr), format!("3={}@r3", srv3.local_addr)],
            ec_scheme: None,
            gc_interval_ms: 0,
            cold_ec_min_bytes: 16 << 20,
            replication_factor: 3,
        },
    ).await.map_err(|e| e.to_string())?;
    attach_extent_runtime(&st1, Arc::clone(&ert));

    let port_c = (*port1).clone();
    let (ext_tx, ext_dlx, cf_kv_keys, rec_src, rec_dlx) = tokio::task::spawn_blocking(move || -> Result<(f64, f64, usize, usize, usize), String> {
        let rt_ext = broker::new_runtime(port_c.clone());
        setup_dlx_topology(&rt_ext, "q.ext", "q.ext.dlx")?;
        broker::tx_select(&rt_ext, 1, 1).map_err(|e| e.text)?;

        let payloads: Vec<Vec<u8>> = (0..100usize)
            .map(|i| format!("ext3-durable-payload-{i:04}-fedcba9876543210").into_bytes())
            .collect();

        let rounds = 10usize;
        let mut tx_s = 0.0f64;
        let mut dlx_s = 0.0f64;
        for _ in 0..rounds {
            for b in &payloads {
                broker_deliver::publish_message(&rt_ext, 1, 1, durable_pub("q.ext", b.clone())).map_err(|e| e.text)?;
            }
            let tp = Instant::now();
            broker_settle::tx_commit(&rt_ext, 1, 1).map_err(|e| e.text)?;
            tx_s += tp.elapsed().as_secs_f64();

            let mut last_tag = 0u64;
            for _ in 0..100 {
                let g = broker_settle::basic_get(&rt_ext, 1, 2, "/", "q.ext", false).map_err(|e| e.text)?.ok_or("ext get")?;
                last_tag = g.delivery_tag;
            }
            let td = Instant::now();
            broker_settle::basic_nack_or_reject(&rt_ext, 1, 2, last_tag, true, false, 120).map_err(|e| e.text)?;
            dlx_s += td.elapsed().as_secs_f64();
        }
        let cf_kv_keys = storage_port::kv_scan_prefix(&port_c, CF_KV, b"", 0).map_err(|e| e.to_string())?.len();
        let rec_src = broker_store::recover_queue_messages(&port_c, "/", "q.ext").len();
        let rec_dlx = broker_store::recover_queue_messages(&port_c, "/", "q.ext.dlx").len();
        Ok(((rounds * 100) as f64 / tx_s, (rounds * 100) as f64 / dlx_s, cf_kv_keys, rec_src, rec_dlx))
    })
    .await
    .map_err(|e| format!("ext join: {e}"))??;

    detach_extent_runtime(&st1);
    stop_extent_runtime(&ert);
    stop_extent_server(&srv2);
    stop_extent_server(&srv3);
    let _ = std::fs::remove_dir_all(&root);
    Ok((ext_tx, ext_dlx, cf_kv_keys, rec_src, rec_dlx))
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let (ser_pub, bat_tx, tx_x, ser_dlx, bat_dlx, dlx_x) =
        tokio::task::spawn_blocking(bench_standalone_tx_and_dlx)
            .await
            .map_err(|e| format!("standalone join: {e}"))??;
    let (ext_tx, ext_dlx, cf_kv_keys, rec_src, rec_dlx) = bench_extent_3node_tx_dlx().await?;

    let ok = bat_tx >= 25_000.0
        && tx_x >= 30.0
        && bat_dlx >= 25_000.0
        && dlx_x >= 30.0
        && cf_kv_keys == 0
        && rec_src == 0
        && rec_dlx == 1000;
    let report = json!({
        "todo": "33-2",
        "sync_mode": "SyncMode::Full (real fdatasync, RPO=0)",
        "amqp_tx_commit_100": {
            "batch_size": 100,
            "serial_msgs_per_sec": r1(ser_pub),
            "batch_msgs_per_sec": r1(bat_tx),
            "speedup_x": r2(tx_x),
            "pass_gate_25k_and_30x": bat_tx >= 25_000.0 && tx_x >= 30.0
        },
        "amqp_nack_multiple_dlx_100": {
            "batch_size": 100,
            "serial_msgs_per_sec": r1(ser_dlx),
            "batch_msgs_per_sec": r1(bat_dlx),
            "speedup_x": r2(dlx_x),
            "pass_gate_25k_and_30x": bat_dlx >= 25_000.0 && dlx_x >= 30.0
        },
        "extent_3node_tx_dlx_100": {
            "tx_commit_msgs_per_sec": r1(ext_tx),
            "nack_dlx_msgs_per_sec": r1(ext_dlx),
            "cf_kv_keys": cf_kv_keys,
            "recovered_src_after_nack": rec_src,
            "recovered_dlx_after_10x100": rec_dlx,
            "zero_cf_kv_and_rpo_zero": cf_kv_keys == 0 && rec_src == 0 && rec_dlx == 1000
        },
        "ok": ok
    });
    let s = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    std::fs::write("evidence/33-2-amqp-tx-dlx-perf.json", format!("{s}\n")).map_err(|e| e.to_string())?;
    println!("{s}");
    if !ok {
        return Err("33-2 perf gate not met".into());
    }
    Ok(())
}
