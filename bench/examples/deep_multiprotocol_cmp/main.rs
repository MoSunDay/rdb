//! Real Kafka Wire + Official `lapin` v4 AMQP 0-9-1 + SIGKILL Crash Recovery benchmark (`12-2`).

mod kafka_bench;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures::StreamExt;
use lapin::options::*;
use lapin::types::FieldTable;
use lapin::{BasicProperties, Confirmation, Connection, ConnectionProperties, ExchangeKind};
use serde_json::{json, Value as Json};
use tokio::net::TcpStream;

pub fn pct_stats(mut lats_ms: Vec<f64>, elapsed_s: f64, ops: u64, errors: u64) -> Json {
    lats_ms.sort_by(|a, b| a.total_cmp(b));
    let at = |p: f64| -> f64 {
        if lats_ms.is_empty() {
            return 0.0;
        }
        let idx = ((lats_ms.len() as f64) * p / 100.0).floor() as usize;
        (lats_ms[idx.min(lats_ms.len() - 1)] * 1000.0).round() / 1000.0
    };
    json!({
        "ops": ops,
        "errors": errors,
        "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0,
        "ops_per_s": if elapsed_s > 0.0 { ((ops as f64 / elapsed_s) * 10.0).round() / 10.0 } else { 0.0 },
        "p50_ms": at(50.0),
        "p95_ms": at(95.0),
        "p99_ms": at(99.0),
        "p999_ms": at(99.9),
        "max_ms": at(100.0),
    })
}

fn spawn_rdb(bin: &str, dir: &Path, base_port: u16, token: &str) -> Child {
    Command::new(bin)
        .args([
            "standalone",
            "--dir",
            dir.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &base_port.to_string(),
            "--token",
            token,
            "--storage-backend",
            "orkv",
            "--disable-legacy-raft",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rdb standalone")
}

async fn wait_tcp(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timeout waiting for {addr}");
}

async fn bench_amqp_exchanges(uri: &str) -> Json {
    let conn = Connection::connect(uri, ConnectionProperties::default())
        .await
        .unwrap();
    let ch = conn.create_channel().await.unwrap();
    let mut out = serde_json::Map::new();
    for (name, kind, rk) in [
        ("direct", ExchangeKind::Direct, "orders.new"),
        ("topic", ExchangeKind::Topic, "orders.us.new"),
        ("fanout", ExchangeKind::Fanout, ""),
    ] {
        let ex_name = format!("ex.{name}");
        let q_name = format!("q.{name}");
        ch.exchange_declare(
            ex_name.clone().into(),
            kind,
            ExchangeDeclareOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap();
        ch.queue_declare(
            q_name.clone().into(),
            QueueDeclareOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap();
        let bind_key = if name == "topic" { "orders.*.new" } else { rk };
        ch.queue_bind(
            q_name.clone().into(),
            ex_name.clone().into(),
            bind_key.into(),
            QueueBindOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap();
        let (mut lats, t0) = (Vec::with_capacity(300), Instant::now());
        for _ in 0..300 {
            let s0 = Instant::now();
            ch.basic_publish(ex_name.clone().into(), rk.into(), BasicPublishOptions::default(), b"amqp-payload-128b-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", BasicProperties::default()).await.unwrap().await.unwrap();
            lats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        out.insert(
            name.to_string(),
            pct_stats(lats, t0.elapsed().as_secs_f64(), 300, 0),
        );
    }

    // Persistent + Publisher Confirms (200 messages)
    ch.confirm_select(ConfirmSelectOptions::default())
        .await
        .unwrap();
    ch.exchange_declare(
        "ex.persist".into(),
        ExchangeKind::Direct,
        ExchangeDeclareOptions {
            durable: true,
            ..Default::default()
        },
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_declare(
        "q.persist".into(),
        QueueDeclareOptions {
            durable: true,
            ..Default::default()
        },
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_bind(
        "q.persist".into(),
        "ex.persist".into(),
        "rk.p".into(),
        QueueBindOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    let (mut plats, pt0) = (Vec::with_capacity(200), Instant::now());
    for i in 0..200u32 {
        let s0 = Instant::now();
        let conf = ch
            .basic_publish(
                "ex.persist".into(),
                "rk.p".into(),
                BasicPublishOptions::default(),
                format!("persist_msg_{i:04}").as_bytes(),
                BasicProperties::default().with_delivery_mode(2),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        assert!(matches!(conf, Confirmation::Ack(_)));
        plats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    out.insert(
        "persistent_confirmed_200".into(),
        pct_stats(plats, pt0.elapsed().as_secs_f64(), 200, 0),
    );
    // Concurrent/pipelined persistent (delivery_mode=2) + Confirm.Select + real consumer Basic.Ack (`17-3`)
    {
        let q_elr = "q.persist.elr";
        let ex_elr = "ex.persist.elr";
        ch.exchange_declare(
            ex_elr.into(),
            ExchangeKind::Direct,
            ExchangeDeclareOptions { durable: true, ..Default::default() },
            FieldTable::default(),
        ).await.unwrap();
        ch.queue_declare(
            q_elr.into(),
            QueueDeclareOptions { durable: true, ..Default::default() },
            FieldTable::default(),
        ).await.unwrap();
        ch.queue_bind(
            q_elr.into(),
            ex_elr.into(),
            "rk.elr".into(),
            QueueBindOptions::default(),
            FieldTable::default(),
        ).await.unwrap();

        let total_msgs: usize = 4096;
        let n_prod: usize = 16;
        let per_prod = total_msgs / n_prod;
        let c_conn = Connection::connect(uri, ConnectionProperties::default()).await.unwrap();
        let c_ch = c_conn.create_channel().await.unwrap();
        let mut consumer = c_ch
            .basic_consume(q_elr.into(), "c.elr".into(), BasicConsumeOptions::default(), FieldTable::default())
            .await
            .unwrap();
        let cons_task = tokio::spawn(async move {
            let mut acked = 0usize;
            while acked < total_msgs {
                let deliv = tokio::time::timeout(Duration::from_secs(15), consumer.next())
                    .await.unwrap().unwrap().unwrap();
                deliv.ack(BasicAckOptions::default()).await.unwrap();
                acked += 1;
            }
            let _ = c_conn.close(200, "done".into()).await;
            acked
        });

        let mut p_conns = Vec::with_capacity(n_prod);
        for _ in 0..n_prod {
            let pc = Connection::connect(uri, ConnectionProperties::default()).await.unwrap();
            let pch = pc.create_channel().await.unwrap();
            pch.confirm_select(ConfirmSelectOptions::default()).await.unwrap();
            p_conns.push((pc, pch));
        }

        let t_all = Instant::now();
        let mut handles = Vec::with_capacity(n_prod);
        for (idx, (pc, pch)) in p_conns.into_iter().enumerate() {
            handles.push(tokio::spawn(async move {
                let mut lats = Vec::with_capacity(per_prod);
                let mut inflight = Vec::with_capacity(32);
                for j in 0..per_prod {
                    let s0 = Instant::now();
                    let fut = pch.basic_publish(
                        ex_elr.into(),
                        "rk.elr".into(),
                        BasicPublishOptions::default(),
                        format!("elr_{idx:02}_{j:04}_payload_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx").as_bytes(),
                        BasicProperties::default().with_delivery_mode(2),
                    ).await.unwrap();
                    inflight.push((s0, fut));
                    if inflight.len() >= 32 || j + 1 == per_prod {
                        for (t0, cf) in inflight.drain(..) {
                            let c = cf.await.unwrap();
                            assert!(matches!(c, Confirmation::Ack(_)));
                            lats.push(t0.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                }
                let _ = pc.close(200, "done".into()).await;
                lats
            }));
        }
        let mut all_lats = Vec::with_capacity(total_msgs);
        for h in handles {
            all_lats.extend(h.await.unwrap());
        }
        let pub_s = t_all.elapsed().as_secs_f64();
        let acked = cons_task.await.unwrap();
        let e2e_s = t_all.elapsed().as_secs_f64();
        assert_eq!(acked, total_msgs);
        let mut st = pct_stats(all_lats, pub_s, total_msgs as u64, 0);
        st["e2e_pub_confirm_ack_s"] = json!((e2e_s * 1000.0).round() / 1000.0);
        st["e2e_pub_confirm_ack_ops_per_s"] = json!(((total_msgs as f64 / e2e_s) * 10.0).round() / 10.0);
        out.insert("persistent_confirmed_ack_elr_c16".into(), st);
    }
    let _ = conn.close(200, "done".into()).await;
    Json::Object(out)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base_port: u16 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(46200);
    let token = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| "mp-12-2-token".to_string());
    let bin = "/root/rdb/target/release/rdb";
    let dir = PathBuf::from(format!("/tmp/rdb-deep-mp-rust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let kafka_addr = format!("127.0.0.1:{}", base_port + 7);
    let amqp_addr = format!("127.0.0.1:{}", base_port + 13);
    let amqp_uri = format!("amqp://guest:{token}@{amqp_addr}/%2f");

    let mut child = spawn_rdb(bin, &dir, base_port, &token);
    wait_tcp(&kafka_addr).await;
    wait_tcp(&amqp_addr).await;

    let kafka_res = kafka_bench::run_kafka_suite(&kafka_addr, &token).await;
    let amqp_res = bench_amqp_exchanges(&amqp_uri).await;

    // Real SIGKILL crash & restart recovery of the 200 persistent confirmed AMQP messages!
    let _ = child.kill();
    let _ = child.wait();
    let rec_t0 = Instant::now();
    let mut child2 = spawn_rdb(bin, &dir, base_port, &token);
    wait_tcp(&amqp_addr).await;
    let ready_ms = (rec_t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    let conn2 = Connection::connect(&amqp_uri, ConnectionProperties::default())
        .await
        .unwrap();
    let ch2 = conn2.create_channel().await.unwrap();
    let mut consumer = ch2
        .basic_consume(
            "q.persist".into(),
            "c.rec".into(),
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap();
    let mut recovered = 0usize;
    while recovered < 200 {
        let deliv = tokio::time::timeout(Duration::from_secs(5), consumer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        deliv.ack(BasicAckOptions::default()).await.unwrap();
        recovered += 1;
    }
    let full_drain_ms = (rec_t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let _ = conn2.close(200, "done".into()).await;
    let _ = child2.kill();
    let _ = child2.wait();
    let _ = std::fs::remove_dir_all(&dir);

    let out = json!({
        "kafka_wire": kafka_res,
        "amqp_lapin": {
            "exchanges_and_confirms": amqp_res,
            "sigkill_recovery": {
                "published_persistent": 200,
                "recovered_after_sigkill": recovered,
                "zero_loss": recovered == 200,
                "restart_ready_ms": ready_ms,
                "full_200_msg_drain_ms": full_drain_ms
            }
        }
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
