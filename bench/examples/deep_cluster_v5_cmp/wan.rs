//! WAN RTT delay-injection matrix (0/5/20/50ms via userspace TCP proxy, zero host `tc`)
//! across AsyncReplica / SemiSyncQuorumMem / SyncQuorumDisk and LeaseRead / FollowerOk / AnalyticalLearner.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use orkv_columnar::{
    write_segment_v2, AggOp, AggQuery, ColDef, ColType, ColumnBatch, ColumnVector,
    SegmentWriteOptions, TableSchema,
};
use orkv_core::CF_KV;
use orkv_io::{new_io_engine, IoMode};
use orkv_lsm::{open_lsm, LsmOptions};
use rdb::cluster_port::{
    open_orkv_native_cluster, orkv_cluster_attach_learner, orkv_cluster_close,
    orkv_cluster_drain_follower, orkv_cluster_learner_aggregate,
    orkv_cluster_learner_ingest_segment, orkv_cluster_read_local, orkv_cluster_register_learner,
    OrkvClusterConfig, OrkvNativeCluster, OrkvPeerSpec, ReadPreference, ReplMode,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::{free_port, pct_stats, put_one};

async fn spawn_delay_proxy(
    target_addr: String,
    one_way_ms: u64,
    stop: Arc<AtomicBool>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let accept = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
            let Ok(Ok((client, _))) = accept else { continue };
            let _ = client.set_nodelay(true);
            let tgt = target_addr.clone();
            let stop_c = Arc::clone(&stop);
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(&tgt).await else { return };
                let _ = server.set_nodelay(true);
                let (mut cr, mut cw) = client.into_split();
                let (mut sr, mut sw) = server.into_split();
                let d = Duration::from_millis(one_way_ms);
                let s1 = Arc::clone(&stop_c);
                let f1 = tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    while !s1.load(Ordering::Relaxed) {
                        match cr.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if one_way_ms > 0 { tokio::time::sleep(d).await; }
                                if sw.write_all(&buf[..n]).await.is_err() { break; }
                            }
                        }
                    }
                });
                let f2 = tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    while !stop_c.load(Ordering::Relaxed) {
                        match sr.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if one_way_ms > 0 { tokio::time::sleep(d).await; }
                                if cw.write_all(&buf[..n]).await.is_err() { break; }
                            }
                        }
                    }
                });
                let _ = tokio::join!(f1, f2);
            });
        }
    });
    (port, handle)
}

fn setup_learner_segment(root: &Path, leader: &OrkvNativeCluster) -> Arc<OrkvNativeCluster> {
    let l_port = free_port();
    let l_dir = root.join(format!("wan_learner_{l_port}"));
    let lsm = Arc::new(open_lsm(&l_dir, LsmOptions::default()).expect("open learner lsm"));
    let learner = open_orkv_native_cluster(
        lsm,
        OrkvClusterConfig {
            node_id: 9,
            repl_bind: format!("127.0.0.1:{l_port}"),
            advertise_addr: format!("127.0.0.1:{l_port}"),
            repl_mode: ReplMode::AsyncReplica,
            region_peers: vec![OrkvPeerSpec {
                node_id: 9,
                repl_addr: format!("127.0.0.1:{l_port}"),
                client_addr: format!("127.0.0.1:{l_port}"),
                is_learner: true,
            }],
            read_preference: ReadPreference::AnalyticalLearner,
            initial_leader_id: Some(1),
            ..Default::default()
        },
        None,
    )
    .expect("open learner");
    let schema = TableSchema {
        table_id: 1,
        pk_col_idx: 0,
        columns: vec![
            ColDef { name: "id".into(), col_type: ColType::Int64, nullable: false, bloom_filter: false },
            ColDef { name: "cat".into(), col_type: ColType::Int64, nullable: false, bloom_filter: false },
            ColDef { name: "amt".into(), col_type: ColType::Int64, nullable: false, bloom_filter: false },
        ],
    };
    let lp = orkv_cluster_attach_learner(&learner, "127.0.0.1:0", &l_dir.join("col"), schema.clone())
        .expect("attach learner");
    let _ = orkv_cluster_register_learner(
        leader,
        1,
        OrkvPeerSpec {
            node_id: 9,
            repl_addr: lp.addr,
            client_addr: format!("127.0.0.1:{l_port}"),
            is_learner: true,
        },
    );
    let n_rows = 10_000usize;
    let valid = vec![true; n_rows];
    let batch = ColumnBatch {
        num_rows: n_rows,
        columns: vec![
            ColumnVector::Int64 { data: (1..=n_rows as i64).collect(), valid: valid.clone() },
            ColumnVector::Int64 { data: (0..n_rows as i64).map(|i| i % 8).collect(), valid: valid.clone() },
            ColumnVector::Int64 { data: (0..n_rows as i64).map(|i| (i % 100) + 1).collect(), valid },
        ],
    };
    let seg = l_dir.join("seg_wan.orcol");
    let io = new_io_engine(IoMode::default());
    write_segment_v2(&io, &seg, 1, &schema, &batch, &SegmentWriteOptions::default()).expect("write seg");
    orkv_cluster_learner_ingest_segment(&learner, &seg).expect("ingest seg");
    learner
}

fn peer(id: u64, port: u16) -> OrkvPeerSpec {
    let a = format!("127.0.0.1:{port}");
    OrkvPeerSpec { node_id: id, repl_addr: a.clone(), client_addr: a, is_learner: false }
}

pub async fn bench_wan_rtt_matrix(root: &Path) -> Value {
    let mut matrix = serde_json::Map::new();
    let payload = vec![b'W'; 512];

    for &rtt_ms in &[0u64, 5, 20, 50] {
        let one_way = rtt_ms / 2;
        let ops_per_mode = match rtt_ms {
            0 => 150usize,
            5 => 80,
            20 => 40,
            _ => 25,
        };
        let mut rtt_entry = serde_json::Map::new();

        for &(m_label, rmode) in &[
            ("async_replica", ReplMode::AsyncReplica),
            ("semi_sync_quorum_mem", ReplMode::SemiSyncQuorumMem),
            ("sync_quorum_disk", ReplMode::SyncQuorumDisk),
        ] {
            let stop = Arc::new(AtomicBool::new(false));
            let (p1, p2_real, p3_real) = (free_port(), free_port(), free_port());
            let (p2_proxy, h2) = if one_way > 0 {
                let (pp, h) = spawn_delay_proxy(format!("127.0.0.1:{p2_real}"), one_way, Arc::clone(&stop)).await;
                (pp, Some(h))
            } else {
                (p2_real, None)
            };
            let (p3_proxy, h3) = if one_way > 0 {
                let (pp, h) = spawn_delay_proxy(format!("127.0.0.1:{p3_real}"), one_way, Arc::clone(&stop)).await;
                (pp, Some(h))
            } else {
                (p3_real, None)
            };

            let tag = format!("wan_{rtt_ms}_{m_label}");
            let f_peers = vec![peer(1, p1), peer(2, p2_real), peer(3, p3_real)];
            let l_peers = vec![peer(1, p1), peer(2, p2_proxy), peer(3, p3_proxy)];

            let mk = |nid: u64, port: u16, peers: Vec<OrkvPeerSpec>| {
                open_orkv_native_cluster(
                    Arc::new(open_lsm(&root.join(format!("{tag}_n{nid}")), LsmOptions::default()).unwrap()),
                    OrkvClusterConfig {
                        node_id: nid,
                        repl_bind: format!("127.0.0.1:{port}"),
                        advertise_addr: format!("127.0.0.1:{port}"),
                        repl_mode: rmode,
                        region_peers: peers,
                        initial_leader_id: Some(1),
                        lease_ms: 15_000,
                        ack_timeout_ms: 5_000,
                        ..Default::default()
                    },
                    None,
                )
                .unwrap()
            };
            let f2 = mk(2, p2_real, f_peers.clone());
            let f3 = mk(3, p3_real, f_peers);
            let l1 = mk(1, p1, l_peers);

            let l1_c = Arc::clone(&l1);
            let p_c = payload.clone();
            let w_st = tokio::task::spawn_blocking(move || {
                for i in 0..5usize {
                    put_one(&l1_c, format!("warm/{i}").as_bytes(), &p_c);
                }
                let mut lats = Vec::with_capacity(ops_per_mode);
                let t0 = Instant::now();
                for i in 0..ops_per_mode {
                    let s0 = Instant::now();
                    put_one(&l1_c, format!("wk/{i:04}").as_bytes(), &p_c);
                    lats.push(s0.elapsed().as_secs_f64() * 1000.0);
                }
                pct_stats(&lats, t0.elapsed().as_secs_f64(), ops_per_mode)
            })
            .await
            .unwrap();
            rtt_entry.insert(m_label.to_string(), w_st);

            if m_label == "semi_sync_quorum_mem" {
                let f2_c = Arc::clone(&f2);
                let l1_r = Arc::clone(&l1);
                let root_c = root.to_path_buf();
                let reads = tokio::task::spawn_blocking(move || {
                    let _ = orkv_cluster_drain_follower(&f2_c, Duration::from_secs(3));
                    let mut lr_lats = Vec::with_capacity(200);
                    let t0 = Instant::now();
                    for i in 0..200usize {
                        let k = format!("wk/{:04}", i % ops_per_mode);
                        let s0 = Instant::now();
                        assert!(orkv_cluster_read_local(&l1_r, CF_KV, k.as_bytes(), ReadPreference::Leader).unwrap().is_some());
                        lr_lats.push(s0.elapsed().as_secs_f64() * 1000.0);
                    }
                    let lr_st = pct_stats(&lr_lats, t0.elapsed().as_secs_f64(), 200);

                    let mut fk_lats = Vec::with_capacity(200);
                    let t1 = Instant::now();
                    for i in 0..200usize {
                        let k = format!("wk/{:04}", i % ops_per_mode);
                        let s0 = Instant::now();
                        let _ = orkv_cluster_read_local(&f2_c, CF_KV, k.as_bytes(), ReadPreference::FollowerOk).unwrap();
                        fk_lats.push(s0.elapsed().as_secs_f64() * 1000.0);
                    }
                    let fk_st = pct_stats(&fk_lats, t1.elapsed().as_secs_f64(), 200);

                    let learner = setup_learner_segment(&root_c, &l1_r);
                    let mut al_lats = Vec::with_capacity(50);
                    let t2 = Instant::now();
                    for _ in 0..50usize {
                        let s0 = Instant::now();
                        let (rows, _) = orkv_cluster_learner_aggregate(
                            &learner,
                            &AggQuery { filters: vec![], group_by: vec![1], aggs: vec![AggOp::CountAll, AggOp::Sum(2)] },
                        ).unwrap();
                        assert_eq!(rows.len(), 8);
                        al_lats.push(s0.elapsed().as_secs_f64() * 1000.0);
                    }
                    let al_st = pct_stats(&al_lats, t2.elapsed().as_secs_f64(), 50);
                    orkv_cluster_close(&learner);
                    json!({ "lease_read": lr_st, "follower_ok": fk_st, "analytical_learner_10k_avx2": al_st })
                })
                .await
                .unwrap();
                rtt_entry.insert("read_policies".to_string(), reads);
            }

            orkv_cluster_close(&l1);
            orkv_cluster_close(&f2);
            orkv_cluster_close(&f3);
            stop.store(true, Ordering::Relaxed);
            if let Some(h) = h2 { let _ = h.await; }
            if let Some(h) = h3 { let _ = h.await; }
        }
        matrix.insert(format!("rtt_{rtt_ms}ms"), Value::Object(rtt_entry));
    }
    Value::Object(matrix)
}
