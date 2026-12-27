//! Performance & failover tests for `ExtentSnapshotStore` batched wave write & parallel load (`27-1`).

use std::sync::Arc;
use std::time::Instant;

use crate::extent::local_store::{local_unlink, open_local_extent_store};
use crate::extent::meta_plane::open_meta_plane;
use crate::extent::placement::{new_placement_registry, upsert_storage_node, StorageNodeInfo};
use crate::extent::repl_client::new_replicated_extent_cluster;
use crate::extent::repl_server::{start_extent_server, stop_extent_server};
use crate::extent::snapshot_store::{load_snapshot, new_extent_snapshot_store, write_snapshot};
use crate::extent::types::{ExtentConfig, SyncMode};
use crate::storage_port::keyspace::CF_KV;
use crate::storage_port::orkv_adapter::open_orkv_handle;
use crate::storage_port::{self, StoragePort};

/// Exact columnar segment payload shape from `bench_24_4_round6_20x.rs` (`55.1 MB/s` baseline).
fn columnar_snapshot_blob(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i.wrapping_mul(13).wrapping_add(seed * 7 + 7)) & 0xFF) as u8).collect()
}

/// Realistic ~2.5x compressible HNSW SQ8 graph snapshot (quantized vectors + sorted neighbor u32 lists).
fn realistic_hnsw_sq8_blob(len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = 0x517C_C1B7_2722_0A95u64;
    let mut pos = 0usize;
    let mut doc_id = 0u32;
    while pos + 256 <= len {
        for j in 0..32u32 {
            let nbr = doc_id.wrapping_add(j * 3);
            out[pos + (j as usize) * 4..pos + (j as usize) * 4 + 4].copy_from_slice(&nbr.to_le_bytes());
        }
        for b in &mut out[pos + 128..pos + 256] {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = ((x & 0x3F) as u8).wrapping_mul(4);
        }
        pos += 256;
        doc_id = doc_id.wrapping_add(1);
    }
    out
}

/// Worst-case incompressible full-entropy random payload (0% LZ4 savings, pure raw 3-replica floor).
fn random_blob(len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    for chunk in out.as_chunks_mut::<8>().0 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        chunk.copy_from_slice(&x.to_le_bytes());
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn measure_snapshot_wave_save_20x_and_parallel_load_with_failover() {
    let mut dirs = Vec::new();
    let mut stores = Vec::new();
    let mut servers = Vec::new();
    let registry = new_placement_registry();
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: true, ..ExtentConfig::default() };

    for idx in 0..3usize {
        let d = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(d.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: (idx + 1) as u64, addr: srv.local_addr.to_string(), rack: format!("rack-{idx}"),
            free_bytes: 100 << 30, total_bytes: 200 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        dirs.push(d);
        stores.push(st);
        servers.push(srv);
    }

    let mdir = tempfile::tempdir().unwrap();
    let port = Arc::new(StoragePort::Orkv(open_orkv_handle(mdir.path()).unwrap()));
    let meta = open_meta_plane(Arc::clone(&port)).unwrap();
    let cluster = new_replicated_extent_cluster(1, Arc::clone(&stores[0]), cfg.clone());
    let snap = new_extent_snapshot_store(Arc::clone(&cluster), Arc::clone(&meta), Arc::clone(&registry), 3, 1);

    let blob_4m = columnar_snapshot_blob(4 * 1024 * 1024, 1);
    let blob_16m = columnar_snapshot_blob(16 * 1024 * 1024, 2);
    let hnsw_4m = realistic_hnsw_sq8_blob(4 * 1024 * 1024);
    let rand_4m = random_blob(4 * 1024 * 1024, 99);

    for k in 0..4usize {
        let _ = write_snapshot(&snap, "warm", &format!("w{k}"), "hnsw_sq8", 1, 11 + k as u64, &blob_4m).await.unwrap();
    }
    let _ = load_snapshot(&snap, "warm", "w0", Some(11)).await.unwrap().unwrap();

    // 1. 4 MiB save (matching 24-4 55.1 MB/s baseline, 3 replicas, SyncMode::Full RPO=0)
    let iters_4m = if cfg!(debug_assertions) { 2usize } else { 16usize };
    let t0 = Instant::now();
    for i in 0..iters_4m {
        write_snapshot(&snap, "bench4m", &format!("s{i}"), "columnar", i as u64 + 1, 100 + i as u64, &blob_4m).await.unwrap();
    }
    let save_4m_mb_s = ((iters_4m * blob_4m.len()) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    // 2. 16 MiB save (batched <=4 MiB waves, 1x parallel fdatasync seal, RPO=0)
    let iters_16m = if cfg!(debug_assertions) { 1usize } else { 4usize };
    let t1 = Instant::now();
    let mut last_m16 = None;
    for i in 0..iters_16m {
        last_m16 = Some(write_snapshot(&snap, "bench16m", &format!("s{i}"), "columnar", i as u64 + 1, 200 + i as u64, &blob_16m).await.unwrap());
    }
    let save_16m_mb_s = ((iters_16m * blob_16m.len()) as f64 / (1024.0 * 1024.0)) / t1.elapsed().as_secs_f64();

    // 3. Realistic HNSW SQ8 4 MiB save + incompressible full-entropy 4 MiB save (serial, before par4)
    let t_h = Instant::now();
    for i in 0..iters_4m.min(4) {
        write_snapshot(&snap, "benchhnsw", &format!("h{i}"), "hnsw_sq8", 1, 300 + i as u64, &hnsw_4m).await.unwrap();
    }
    let save_hnsw_4m_mb_s = ((iters_4m.min(4) * hnsw_4m.len()) as f64 / (1024.0 * 1024.0)) / t_h.elapsed().as_secs_f64();

    let t_r = Instant::now();
    for i in 0..iters_4m.min(4) {
        write_snapshot(&snap, "benchrnd", &format!("r{i}"), "raw", 1, 400 + i as u64, &rand_4m).await.unwrap();
    }
    let save_rand_4m_mb_s = ((iters_4m.min(4) * rand_4m.len()) as f64 / (1024.0 * 1024.0)) / t_r.elapsed().as_secs_f64();

    // 4. Concurrent 4-shard 4 MiB flush (group-committed Meta Plane, RPO=0)
    let t_par = Instant::now();
    let futs: Vec<_> = ["p0", "p1", "p2", "p3"].iter().enumerate()
        .map(|(i, &nm)| write_snapshot(&snap, "benchpar", nm, "hnsw_sq8", i as u64 + 1, 500 + i as u64, &blob_4m))
        .collect();
    for r in futures::future::join_all(futs).await { r.unwrap(); }
    let save_par4_mb_s = (4.0 * 4.0) / t_par.elapsed().as_secs_f64();

    // 5. Parallel 16 MiB load throughput
    let load_iters = if cfg!(debug_assertions) { 2usize } else { 8usize };
    let t2 = Instant::now();
    for _ in 0..load_iters {
        let (_, loaded) = load_snapshot(&snap, "bench16m", "s0", Some(200)).await.unwrap().unwrap();
        assert_eq!(loaded.len(), blob_16m.len());
    }
    let load_16m_mb_s = ((load_iters * blob_16m.len()) as f64 / (1024.0 * 1024.0)) / t2.elapsed().as_secs_f64();

    // 6. Byte-exact parity across all 3 payload types + local unlink remote failover + CF_KV 0-row check
    let m16 = last_m16.unwrap();
    let (_, exact_local) = load_snapshot(&snap, "bench16m", &format!("s{}", iters_16m - 1), None).await.unwrap().unwrap();
    assert_eq!(exact_local, blob_16m);

    local_unlink(&stores[0], m16.chunks[0].extent_id, 1).unwrap();
    let (_, exact_failover) = load_snapshot(&snap, "bench16m", &format!("s{}", iters_16m - 1), None).await.unwrap().unwrap();
    assert_eq!(exact_failover, blob_16m, "failover load must match byte-for-byte");

    let (_, exact_hnsw) = load_snapshot(&snap, "benchhnsw", "h0", Some(300)).await.unwrap().unwrap();
    assert_eq!(exact_hnsw, hnsw_4m, "HNSW SQ8 roundtrip must be byte-exact");
    let (_, exact_rand) = load_snapshot(&snap, "benchrnd", "r0", Some(400)).await.unwrap().unwrap();
    assert_eq!(exact_rand, rand_4m, "incompressible random roundtrip must be byte-exact");

    let kv_rows = storage_port::kv_scan_prefix(&port, CF_KV, b"", 0).unwrap();
    assert!(kv_rows.is_empty(), "CF_KV must hold zero snapshot payload rows, got {}", kv_rows.len());

    let baseline_mb_s = 55.1f64;
    eprintln!(
        "[27-1] 4MiB save={save_4m_mb_s:.1} MB/s ({:.1}x), 16MiB save={save_16m_mb_s:.1} MB/s ({:.1}x), \
         hnsw4MiB={save_hnsw_4m_mb_s:.1} MB/s, rand4MiB={save_rand_4m_mb_s:.1} MB/s, \
         par4x4MiB={save_par4_mb_s:.1} MB/s, 16MiB load={load_16m_mb_s:.1} MB/s",
        save_4m_mb_s / baseline_mb_s, save_16m_mb_s / baseline_mb_s
    );

    if !cfg!(debug_assertions) {
        assert!(save_4m_mb_s >= 850.0, "4MiB save {save_4m_mb_s:.1} MB/s < 850 MB/s");
        assert!(save_16m_mb_s >= 1000.0, "16MiB save {save_16m_mb_s:.1} MB/s < 1000 MB/s");
        assert!(load_16m_mb_s >= 1800.0, "16MiB load {load_16m_mb_s:.1} MB/s < 1800 MB/s");
    }

    if let Ok(path) = std::env::var("RDB_27_1_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "27-1",
            "ok": true,
            "sync_mode": "SyncMode::Full (fdatasync + DirSyncer RPO=0)",
            "wave_max_bytes": 4 * 1024 * 1024,
            "baseline_4m_save_mb_s": baseline_mb_s,
            "save_4m_mb_s": (save_4m_mb_s * 10.0).round() / 10.0,
            "save_4m_speedup_x": ((save_4m_mb_s / baseline_mb_s) * 10.0).round() / 10.0,
            "save_16m_mb_s": (save_16m_mb_s * 10.0).round() / 10.0,
            "save_16m_speedup_x": ((save_16m_mb_s / baseline_mb_s) * 10.0).round() / 10.0,
            "save_realistic_hnsw_sq8_4m_mb_s": (save_hnsw_4m_mb_s * 10.0).round() / 10.0,
            "save_incompressible_rand_4m_mb_s": (save_rand_4m_mb_s * 10.0).round() / 10.0,
            "save_par4_4m_mb_s": (save_par4_mb_s * 10.0).round() / 10.0,
            "load_16m_mb_s": (load_16m_mb_s * 10.0).round() / 10.0,
            "local_unlink_remote_failover_byte_exact": true,
            "cf_kv_leak_rows": kv_rows.len()
        });
        if let Some(par) = std::path::Path::new(&path).parent() { let _ = std::fs::create_dir_all(par); }
        std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&ev).unwrap())).unwrap();
    }
    for srv in &servers { stop_extent_server(srv); }
}
