//! Native ORkv multi-model (`hybrid` BM25+HNSW RRF, `log` Segmented LogPort)
//! and 3-node `OrkvNativeCluster` (`LocalBypass` vs `LeaderLease` /
//! `SemiSyncQuorumMem` / `SyncQuorumDisk`) kernel benchmark (`06-3`).

use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use orkv_core::{SyncPolicy, CF_KV};
use orkv_lsm::{batch_put, new_write_batch, open_lsm, LsmOptions};
use orkv_search::{DistanceMetric, FusionMode, HnswConfig, TokenizerConfig};
use rdb::cluster_port::{
    open_orkv_native_cluster, orkv_cluster_close, orkv_cluster_dispatch_write,
    orkv_cluster_read_local, OrkvClusterConfig, OrkvPeerSpec, ReadPreference, ReplMode,
};
use rdb::storage_port::orkv_adapter::open_orkv_handle;
use rdb::storage_port::orkv_multimodel::{
    hybrid_query, hybrid_upsert_doc, log_append, open_hybrid_index,
};
use rdb::storage_port::types::LogAppendInput;

use crate::cli::{Config, Workload};
use crate::client::{push_sample, ClientStats};
use crate::embedded_cmp::op_rand;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

fn run_multimodel_bench(cfg: &Config) -> Result<(f64, Vec<ClientStats>), String> {
    let dir = Path::new(&cfg.turso_path);
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let handle = Arc::new(open_orkv_handle(dir).map_err(|e| e.to_string())?);
    let is_hybrid = cfg.turso_op == "hybrid";
    let hidx = if is_hybrid {
        let hcfg = HnswConfig {
            dim: 8,
            metric: DistanceMetric::Cosine,
            ..HnswConfig::default()
        };
        let idx = open_hybrid_index(&handle, "bench_hybrid", TokenizerConfig::default(), hcfg)
            .map_err(|e| e.to_string())?;
        for i in 1..=256u32 {
            let v = [(i % 7) as f32 + 0.1, 1.0, 0.5, 0.25, 0.1, 0.2, 0.3, 0.4];
            let body = format!("orkv rust engine storage vector search doc_{i}");
            hybrid_upsert_doc(&idx, i, &body, &[], &v).map_err(|e| e.to_string())?;
        }
        Some(idx)
    } else {
        None
    };
    let deadline = Instant::now() + Duration::from_secs(cfg.duration);
    let started = Instant::now();
    let mut handles = Vec::with_capacity(cfg.clients);
    for cid in 0..cfg.clients {
        let h_c = Arc::clone(&handle);
        let idx_c = hidx.clone();
        handles.push(std::thread::spawn(move || {
            let mut st = ClientStats {
                samples: Vec::new(),
                ops: 0,
                errors: 0,
                bytes: 0,
                first_error: None,
            };
            let mut seq = 0u64;
            let qv = [1.1f32, 1.0, 0.5, 0.25, 0.1, 0.2, 0.3, 0.4];
            let topic = format!("bench_log_p{}", cid % 2);
            let payload = vec![LogAppendInput {
                ts_ms: 1_700_000_000_000,
                flags: 0,
                key: b"k".to_vec(),
                value: vec![b'x'; 128],
                headers: Vec::new(),
            }];
            let fusion = FusionMode::Rrf {
                k: 60.0,
                fts_weight: 1.0,
                vec_weight: 1.0,
            };
            while Instant::now() < deadline {
                let t0 = Instant::now();
                let res = if let Some(ref idx) = idx_c {
                    hybrid_query(&h_c, idx, "orkv vector search", &qv, None, 5, fusion)
                        .map(|h| (h.len() * 16) as u64)
                        .map_err(|e| e.to_string())
                } else {
                    log_append(&h_c, &topic, 0, &payload)
                        .map(|_| 128)
                        .map_err(|e| e.to_string())
                };
                match res {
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
            }
            st
        }));
    }
    let all = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir);
    Ok((started.elapsed().as_secs_f64(), all))
}

fn run_ha_kernel_bench(cfg: &Config) -> Result<(f64, Vec<ClientStats>), String> {
    let root = Path::new(&cfg.turso_path);
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let op = cfg.turso_op.as_str();
    let is_local = matches!(op, "local-read" | "local-write");
    let repl_mode = match op {
        "local-read" | "local-write" => ReplMode::LocalBypass,
        "sync-disk-write" => ReplMode::SyncQuorumDisk,
        _ => ReplMode::SemiSyncQuorumMem,
    };
    let mut clusters = Vec::new();
    let mut shm_cleanup = Vec::new();
    let leader = if is_local {
        let lsm =
            Arc::new(open_lsm(&root.join("n1"), LsmOptions::default()).map_err(|e| e.to_string())?);
        let c = open_orkv_native_cluster(
            lsm,
            OrkvClusterConfig {
                repl_mode,
                ..Default::default()
            },
            None,
        )
        .map_err(|e| e.to_string())?;
        clusters.push(Arc::clone(&c));
        c
    } else {
        let (p1, p2, p3) = (free_port(), free_port(), free_port());
        let peers: Vec<OrkvPeerSpec> = [(1u64, p1), (2, p2), (3, p3)]
            .into_iter()
            .map(|(nid, port)| OrkvPeerSpec {
                node_id: nid,
                repl_addr: format!("127.0.0.1:{port}"),
                client_addr: format!("127.0.0.1:{port}"),
                is_learner: false,
            })
            .collect();
        let f_sync = if repl_mode == ReplMode::SyncQuorumDisk {
            SyncPolicy::GroupCommitSync
        } else {
            SyncPolicy::NoSync
        };
        let f_opts = LsmOptions {
            sync_policy: f_sync,
            ..LsmOptions::default()
        };
        let use_shm = Path::new("/dev/shm").is_dir();
        for (nid, port) in [(2u64, p2), (3, p3)] {
            let fdir = if use_shm {
                let d = Path::new("/dev/shm").join(format!("rdb_ha_f{nid}_{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&d);
                std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
                shm_cleanup.push(d.clone());
                d
            } else {
                root.join(format!("n{nid}"))
            };
            let lsm = Arc::new(open_lsm(&fdir, f_opts.clone()).map_err(|e| e.to_string())?);
            let fcfg = OrkvClusterConfig {
                node_id: nid,
                repl_bind: format!("127.0.0.1:{port}"),
                advertise_addr: format!("127.0.0.1:{port}"),
                repl_mode,
                region_peers: peers.clone(),
                initial_leader_id: Some(1),
                lease_ms: 15_000,
                ..Default::default()
            };
            clusters.push(open_orkv_native_cluster(lsm, fcfg, None).map_err(|e| e.to_string())?);
        }
        let lsm1 =
            Arc::new(open_lsm(&root.join("n1"), LsmOptions::default()).map_err(|e| e.to_string())?);
        let lcfg = OrkvClusterConfig {
            node_id: 1,
            repl_bind: format!("127.0.0.1:{p1}"),
            advertise_addr: format!("127.0.0.1:{p1}"),
            repl_mode,
            region_peers: peers,
            initial_leader_id: Some(1),
            lease_ms: 15_000,
            ..Default::default()
        };
        let c1 = open_orkv_native_cluster(lsm1, lcfg, None).map_err(|e| e.to_string())?;
        clusters.push(Arc::clone(&c1));
        c1
    };
    for i in 1..=cfg.rows.max(100) {
        let mut wb = new_write_batch();
        batch_put(
            &mut wb,
            CF_KV,
            format!("kv/k{i:06}").into_bytes(),
            Bytes::from(format!("v{i:032}")),
        );
        orkv_cluster_dispatch_write(&leader, wb, None).map_err(|e| e.to_string())?;
    }
    let is_read = matches!(op, "local-read" | "lease-read");
    for w in 0..64u64 {
        let k = format!("kv/k{:06}", (w % 100) + 1).into_bytes();
        if is_read {
            let _ = orkv_cluster_read_local(&leader, CF_KV, &k, ReadPreference::Leader);
        } else {
            let mut wb = new_write_batch();
            batch_put(
                &mut wb,
                CF_KV,
                k.clone(),
                Bytes::from_static(b"warmup_ha_payload_32_bytes_xxxxx"),
            );
            let _ = orkv_cluster_dispatch_write(&leader, wb, Some(&k));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(cfg.duration);
    let started = Instant::now();
    let mut handles = Vec::with_capacity(cfg.clients);
    for cid in 0..cfg.clients {
        let cl = Arc::clone(&leader);
        let kr = cfg.key_range.max(1);
        handles.push(std::thread::spawn(move || {
            let mut st = ClientStats {
                samples: Vec::new(),
                ops: 0,
                errors: 0,
                bytes: 0,
                first_error: None,
            };
            let (mut seq, mut i) = (0u64, 0u64);
            while Instant::now() < deadline {
                let k = format!("kv/k{:06}", (op_rand(cid, i) % kr as u64) + 1).into_bytes();
                let t0 = Instant::now();
                let res = if is_read {
                    orkv_cluster_read_local(&cl, CF_KV, &k, ReadPreference::Leader)
                        .map(|v| v.map_or(0, |b| b.len() as u64))
                        .map_err(|e| e.to_string())
                } else {
                    let mut wb = new_write_batch();
                    batch_put(
                        &mut wb,
                        CF_KV,
                        k.clone(),
                        Bytes::from_static(b"updated_ha_payload_32_bytes_xxxx"),
                    );
                    orkv_cluster_dispatch_write(&cl, wb, Some(&k))
                        .map(|_| 32)
                        .map_err(|e| e.to_string())
                };
                match res {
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
                i += 1;
            }
            st
        }));
    }
    let all = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let elapsed = started.elapsed().as_secs_f64();
    for c in clusters.iter().rev() {
        orkv_cluster_close(c);
    }
    for d in shm_cleanup {
        let _ = std::fs::remove_dir_all(d);
    }
    let _ = std::fs::remove_dir_all(root);
    Ok((elapsed, all))
}

pub async fn run_ha_or_mm(cfg: &Config) -> Result<(f64, Vec<ClientStats>), String> {
    let cfg_c = cfg.clone();
    tokio::task::spawn_blocking(move || match cfg_c.workload {
        Workload::RdbHa => run_ha_kernel_bench(&cfg_c),
        _ => run_multimodel_bench(&cfg_c),
    })
    .await
    .map_err(|e| format!("ha_cmp join: {e}"))?
}
