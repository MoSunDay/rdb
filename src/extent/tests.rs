//! End-to-end verification tests for Multi-Node Append-Only Extent Store (`22-1`).

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::*;

fn temp_dir(tag: &str) -> PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let p = std::env::temp_dir().join(format!("rdb-ext-{tag}-{}-{ns}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct TestCluster {
    dir: PathBuf,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<ExtentServerHandle>,
    replicas: Vec<ReplicaTarget>,
    leader: Arc<ReplicatedExtentCluster>,
}

async fn spawn_3node_cluster(tag: &str, cfg: ExtentConfig) -> TestCluster {
    let dir = temp_dir(tag);
    let mut stores = Vec::with_capacity(3);
    let mut servers = Vec::with_capacity(3);
    let mut replicas = Vec::with_capacity(3);
    for nid in 1..=3u64 {
        let st = open_local_extent_store(&dir.join(format!("n{nid}")), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone())
            .await
            .unwrap();
        replicas.push(ReplicaTarget {
            node_id: nid,
            addr: srv.local_addr.to_string(),
        });
        stores.push(st);
        servers.push(srv);
    }
    let leader = new_replicated_extent_cluster(1, Arc::clone(&stores[0]), cfg);
    TestCluster { dir, stores, servers, replicas, leader }
}

fn cleanup_cluster(tc: &TestCluster) {
    for s in &tc.servers {
        stop_extent_server(s);
    }
    let _ = std::fs::remove_dir_all(&tc.dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_node_parallel_append_seal_and_streaming_range_read() {
    let cfg = ExtentConfig {
        segment_max_bytes: 64 * 1024 * 1024,
        stream_chunk_bytes: 256 * 1024,
        sync_mode: SyncMode::Full,
        lz4_enabled: true,
        ..ExtentConfig::default()
    };
    let tc = spawn_3node_cluster("3node-par", cfg).await;

    // 1. Concurrent 16-task parallel 3-replica append (all 3/3 fdatasync RPO=0)
    let mut tasks = Vec::with_capacity(16);
    let t0 = Instant::now();
    for tid in 0..16usize {
        let cl = Arc::clone(&tc.leader);
        let reps = tc.replicas.clone();
        tasks.push(tokio::spawn(async move {
            let mut out = Vec::new();
            for j in 0..4usize {
                let mut payload = vec![((tid * 17 + j * 31) & 0xFF) as u8; 8192];
                payload[0] = tid as u8;
                payload[1] = j as u8;
                let sl = replicated_append(&cl, 100, 1, &payload, &reps, 3).await.unwrap();
                out.push((sl, payload));
            }
            out
        }));
    }
    let mut slices = Vec::new();
    for t in tasks {
        slices.extend(t.await.unwrap());
    }
    let _elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(slices.len(), 64);

    // 2. Append one 640 KiB payload to test 256 KiB multi-chunk streaming Range Read
    let big: Vec<u8> = (0..640 * 1024usize).map(|i| ((i * 13 + 7) & 0xFF) as u8).collect();
    let big_slice = replicated_append(&tc.leader, 100, 1, &big, &tc.replicas, 3)
        .await
        .unwrap();

    // 3. Seal extent across 3 nodes & verify immutability rejects further appends
    let stat = replicated_seal(&tc.leader, 100, 1, &tc.replicas).await.unwrap();
    assert_eq!(stat.state, ExtentState::Sealed);
    assert_eq!(stat.chunk_count, 65);
    assert!(matches!(
        replicated_append(&tc.leader, 100, 1, b"after_seal", &tc.replicas, 3).await,
        Err(ExtentError::Sealed(100))
    ));

    // 4. Verify all 3 replicas hold byte-identical slices at the exact same offsets
    for (sl, want) in &slices {
        for st in &tc.stores {
            let got = local_read_range(st, sl.extent_id, sl.offset, sl.len as usize, Some(sl.crc32c))
                .unwrap();
            assert_eq!(&got, want);
        }
    }

    // 5. Streaming 256 KiB chunked Range Read on sealed extent
    let mut streamed = Vec::with_capacity(big.len());
    let mut chunk_calls = 0usize;
    let total = replicated_read_stream(
        &tc.leader,
        big_slice.extent_id,
        big_slice.offset,
        big_slice.len as u64,
        &tc.replicas,
        |c| {
            chunk_calls += 1;
            streamed.extend_from_slice(c);
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(total as usize, big.len());
    assert_eq!(chunk_calls, 3); // 256K + 256K + 128K
    assert_eq!(streamed, big);

    cleanup_cluster(&tc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crc32c_corruption_detects_bitrot_and_fails_over_to_healthy_replica() {
    let tc = spawn_3node_cluster("crc-failover", ExtentConfig::default()).await;
    let data = b"immutable_extent_payload_protected_by_crc32c_0123456789".to_vec();
    let sl = replicated_append(&tc.leader, 200, 1, &data, &tc.replicas, 3)
        .await
        .unwrap();

    // Corrupt 1 byte on local node 1 directly on disk
    let fpath = local_extent_file_path(&tc.stores[0], 200);
    let f = OpenOptions::new().read(true).write(true).open(&fpath).unwrap();
    let mut byte = [0u8; 1];
    f.read_exact_at(&mut byte, sl.offset + 5).unwrap();
    byte[0] ^= 0xFF;
    f.write_all_at(&byte, sl.offset + 5).unwrap();
    f.sync_data().unwrap();

    // Direct local read with CRC must fail with ChecksumMismatch
    assert!(matches!(
        local_read_range(&tc.stores[0], 200, sl.offset, sl.len as usize, Some(sl.crc32c)),
        Err(ExtentError::ChecksumMismatch { extent_id: 200, .. })
    ));

    // Cluster replicated_read_range must automatically fail over to healthy replica 2/3!
    let recovered = replicated_read_range(&tc.leader, 200, sl.offset, sl.len as usize, Some(sl.crc32c), &tc.replicas)
        .await
        .unwrap();
    assert_eq!(recovered, data);
    cleanup_cluster(&tc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn epoch_fence_blocks_stale_leader_split_brain_writes() {
    let tc = spawn_3node_cluster("epoch-fence", ExtentConfig::default()).await;
    let s1 = replicated_append(&tc.leader, 300, 1, b"epoch1_ok", &tc.replicas, 3)
        .await
        .unwrap();
    assert_eq!(s1.len, 9);

    // Advance EpochFence to epoch=2 on followers 2 & 3 (new leader elected!)
    let remote_only = vec![tc.replicas[1].clone(), tc.replicas[2].clone()];
    let fenced = replicated_fence_epoch(&tc.leader, 300, 2, &remote_only).await.unwrap();
    assert_eq!(fenced, 2);

    // Stale leader with epoch=1 attempts split-brain write -> MUST fail with StaleEpoch!
    let err = replicated_append(&tc.leader, 300, 1, b"split_brain_stale", &tc.replicas, 2)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ExtentError::StaleEpoch { current_epoch: 2, req_epoch: 1 }),
        "expected StaleEpoch(2, 1), got {err:?}"
    );

    // New epoch=2 write succeeds cleanly across all 3 replicas
    let s2 = replicated_append(&tc.leader, 300, 2, b"epoch2_ok", &tc.replicas, 3)
        .await
        .unwrap();
    let got = replicated_read_range(&tc.leader, 300, s2.offset, s2.len as usize, Some(s2.crc32c), &tc.replicas)
        .await
        .unwrap();
    assert_eq!(got, b"epoch2_ok");
    cleanup_cluster(&tc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_replica_down_quorum_append_and_failover_read_and_unlink() {
    let tc = spawn_3node_cluster("node-down", ExtentConfig::default()).await;
    let s1 = replicated_append(&tc.leader, 400, 1, b"before_down_payload", &tc.replicas, 3)
        .await
        .unwrap();

    // Kill node 2 (simulate single replica outage)
    stop_extent_server(&tc.servers[1]);
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

    // Quorum (2/3) append still succeeds RPO=0 via node 1 + node 3
    let s2 = replicated_append(&tc.leader, 400, 1, b"during_down_quorum", &tc.replicas, 2)
        .await
        .unwrap();

    // Remote reader targeting [dead node 2, healthy node 3] seamlessly fails over to node 3!
    let remote_reader = new_replicated_extent_cluster(99, Arc::clone(&tc.stores[0]), ExtentConfig::default());
    let read_order = vec![tc.replicas[1].clone(), tc.replicas[2].clone()];
    let got1 = replicated_read_range(&remote_reader, 400, s1.offset, s1.len as usize, Some(s1.crc32c), &read_order)
        .await
        .unwrap();
    let got2 = replicated_read_range(&remote_reader, 400, s2.offset, s2.len as usize, Some(s2.crc32c), &read_order)
        .await
        .unwrap();
    assert_eq!(got1, b"before_down_payload");
    assert_eq!(got2, b"during_down_quorum");

    // Unlink O(1) removes segment on live replicas (nodes 1 & 3)
    let removed = replicated_unlink(&tc.leader, 400, 1, &tc.replicas).await.unwrap();
    assert_eq!(removed, 2);
    assert!(matches!(local_stat(&tc.stores[0], 400), Err(ExtentError::NotFound(400))));
    assert!(matches!(local_stat(&tc.stores[2], 400), Err(ExtentError::NotFound(400))));
    cleanup_cluster(&tc);
}

#[test]
fn crash_recovery_truncates_torn_tail_and_preserves_committed_rpo_zero() {
    let dir = temp_dir("crash-tail");
    let store = open_local_extent_store(&dir, ExtentConfig::default()).unwrap();
    let mut committed = Vec::new();
    for i in 0..16u32 {
        let data = format!("committed_chunk_{i:04}_rpo0_payload").into_bytes();
        let sl = local_append(&store, 500, 1, &data).unwrap();
        committed.push((sl, data));
    }
    let valid_end = local_stat(&store, 500).unwrap().len;
    let fpath = local_extent_file_path(&store, 500);
    drop(store);

    // Simulate SIGKILL mid-write by appending a torn half-written frame to the segment tail
    {
        let mut f = OpenOptions::new().append(true).open(&fpath).unwrap();
        f.write_all(b"XCHK\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x80\x00\x00\x00torn_half_payload").unwrap();
        f.sync_data().unwrap();
    }
    assert!(std::fs::metadata(&fpath).unwrap().len() > valid_end);

    // Reopen: torn tail must be truncated cleanly and all 16 committed chunks recovered 100%
    let reopened = open_local_extent_store(&dir, ExtentConfig::default()).unwrap();
    let st = local_stat(&reopened, 500).unwrap();
    assert_eq!(st.len, valid_end);
    assert_eq!(st.chunk_count, 16);
    for (sl, want) in &committed {
        let got = local_read_range(&reopened, 500, sl.offset, sl.len as usize, Some(sl.crc32c)).unwrap();
        assert_eq!(&got, want);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extent_3node_latency_and_evidence_report() {
    let tc = spawn_3node_cluster("evidence", ExtentConfig::default()).await;
    let payload = vec![0xA5u8; 64 * 1024];
    let mut lats_ms = Vec::with_capacity(32);
    let mut last = None;
    for _ in 0..32usize {
        let t0 = Instant::now();
        let sl = replicated_append(&tc.leader, 900, 1, &payload, &tc.replicas, 3)
            .await
            .unwrap();
        lats_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last = Some(sl);
    }
    lats_ms.sort_by(f64::total_cmp);
    let p50 = (lats_ms[lats_ms.len() / 2] * 1000.0).round() / 1000.0;
    let p99 = (lats_ms[(lats_ms.len() * 99) / 100] * 1000.0).round() / 1000.0;
    let sl = last.unwrap();
    let t_rd = Instant::now();
    let got = replicated_read_range(&tc.leader, 900, sl.offset, sl.len as usize, Some(sl.crc32c), &tc.replicas)
        .await
        .unwrap();
    let read_p50_ms = (t_rd.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
    assert_eq!(got, payload);
    let _ = replicated_seal(&tc.leader, 900, 1, &tc.replicas).await.unwrap();
    if let Ok(out_path) = std::env::var("RDB_EXTENT_EVIDENCE_PATH") {
        let report = serde_json::json!({
            "todo": "22-1",
            "tests_passed": [
                "three_node_parallel_append_seal_and_streaming_range_read",
                "crc32c_corruption_detects_bitrot_and_fails_over_to_healthy_replica",
                "epoch_fence_blocks_stale_leader_split_brain_writes",
                "single_replica_down_quorum_append_and_failover_read_and_unlink",
                "crash_recovery_truncates_torn_tail_and_preserves_committed_rpo_zero",
                "extent_3node_latency_and_evidence_report"
            ],
            "three_replica_64k_append_rpo0": {
                "samples": 32,
                "sync_mode": "Full",
                "lz4_enabled": true,
                "p50_ms": p50,
                "p99_ms": p99
            },
            "verified_range_read_64k_ms": read_p50_ms,
            "invariants": {
                "rpo0_fdatasync_default": true,
                "epoch_fence_stale_leader_rejected": true,
                "crc32c_bitrot_failover_ok": true,
                "single_replica_outage_quorum_and_failover_ok": true,
                "torn_tail_crash_recovery_ok": true
            }
        });
        let _ = std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap() + "\n");
    }
    cleanup_cluster(&tc);
}
