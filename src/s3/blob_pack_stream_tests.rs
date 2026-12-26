//! Regression tests for `20-2` S3 streaming BlobPack segment-rotation RPO=0,
//! legacy flat-file shadow cleanup, and GC compaction of `OP_NOP` / `flags=1` slots.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::s3::{blob_pack, blob_pack_gc, object};

#[tokio::test]
async fn coalesce_segment_sync_fsyncs_every_rotated_segment_in_wave() {
    let dir = std::env::temp_dir().join(format!("s3-20-2-rot-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let store = object::open(&dir).expect("open store");
    let bp = blob_pack::get_or_open(&store).expect("open blob pack");

    let p0 = dir.join("rot_seg_0.pack");
    let p1 = dir.join("rot_seg_1.pack");
    let f0 = Arc::new(OpenOptions::new().create(true).truncate(true).read(true).write(true).open(&p0).unwrap());
    let f1 = Arc::new(OpenOptions::new().create(true).truncate(true).read(true).write(true).open(&p1).unwrap());
    f0.write_all_at(b"seg0_payload", 0).unwrap();
    f1.write_all_at(b"seg1_payload", 0).unwrap();

    // Hold a brief inflight slot so both segment writers coalesce into the same wave.
    {
        let mut slots = bp.stream_coord.inflight_slots.lock().unwrap();
        slots.insert((0, 0));
    }
    let bp0 = Arc::clone(&bp);
    let bp1 = Arc::clone(&bp);
    let bp_rel = Arc::clone(&bp);
    let t0 = tokio::spawn(async move { coalesce_segment_sync(&bp0, 0, f0).await });
    let t1 = tokio::spawn(async move { coalesce_segment_sync(&bp1, 1, f1).await });
    tokio::time::sleep(Duration::from_millis(1)).await;
    finish_slot(&bp_rel, 0, 0);

    t0.await.unwrap().expect("seg 0 sync ok");
    t1.await.unwrap().expect("seg 1 sync ok");

    let synced: HashSet<u64> = bp
        .stream_coord
        .synced_seg_ids_for_test()
        .into_iter()
        .collect();
    assert!(synced.contains(&0), "seg 0 must be fsynced: {synced:?}");
    assert!(synced.contains(&1), "seg 1 must be fsynced: {synced:?}");
    blob_pack::evict_registry_for_test(&store);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stream_put_cleans_legacy_disk_shadow_and_gc_reclaims_stream_slots() {
    let dir = std::env::temp_dir().join(format!("s3-20-2-shadow-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let store = object::open(&dir).expect("open store");
    object::create_bucket(&store, "b1").expect("bucket");

    // 1. Create a legacy flat-disk object first (simulating prior >16 MiB or Multipart object).
    let old_bytes = vec![0x41u8; 4096];
    object::put_bytes_fast(&store, "b1", "k_over", &old_bytes, "\"oldetag\"", "text/plain")
        .expect("legacy put");
    let disk_path = object::object_path(&store, "b1", "k_over").unwrap();
    let sc_path = object::sidecar_path(&disk_path);
    assert!(disk_path.exists(), "legacy disk file should exist before overwrite");
    assert!(sc_path.exists(), "legacy sidecar should exist before overwrite");

    // 2. Overwrite the SAME key with a streaming BlobPack PUT (300 KiB > 256 KiB).
    let body = vec![0x5Au8; 300 * 1024];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body_send = body.clone();
    let client_task = tokio::spawn(async move {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(&body_send).await.unwrap();
        s.shutdown().await.unwrap();
    });
    let (mut srv_sock, _) = listener.accept().await.unwrap();
    let mut leftover = Vec::new();
    let outcome = stream_put_large(
        &store,
        "b1",
        "k_over",
        body.len() as u64,
        None,
        "application/octet-stream",
        &mut srv_sock,
        &mut leftover,
        Duration::from_secs(5),
    )
    .await;
    client_task.await.unwrap();
    let StreamPutOutcome::Ok(meta) = outcome else {
        panic!("expected StreamPutOutcome::Ok");
    };
    assert_eq!(meta.size, body.len() as u64);
    assert!(!disk_path.exists(), "stale legacy disk file must be cleaned on stream_put_large");
    assert!(!sc_path.exists(), "stale legacy sidecar must be cleaned on stream_put_large");

    // 3. Send a bad-MD5 streaming PUT to stamp an OP_NOP dead slot, then overwrite `k_over`
    //    again so >= 50% of the segment is dead, and verify GC compacts cleanly.
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let bad_body = vec![0x33u8; 300 * 1024];
    let bad_send = bad_body.clone();
    let c2 = tokio::spawn(async move {
        let mut s = TcpStream::connect(addr2).await.unwrap();
        s.write_all(&bad_send).await.unwrap();
        s.shutdown().await.unwrap();
    });
    let (mut srv2, _) = listener2.accept().await.unwrap();
    let mut lo2 = Vec::new();
    let bad_out = stream_put_large(
        &store,
        "b1",
        "k_bad",
        bad_body.len() as u64,
        Some([0u8; 16]), // intentionally wrong MD5 -> OP_NOP
        "application/octet-stream",
        &mut srv2,
        &mut lo2,
        Duration::from_secs(5),
    )
    .await;
    c2.await.unwrap();
    assert!(matches!(bad_out, StreamPutOutcome::BadDigest));

    let bp = blob_pack::get_or_open(&store).unwrap();
    let gc = blob_pack_gc::compact_with_thresholds(&bp, 64 * 1024, 30, true).expect("gc");
    assert!(gc.segments_removed >= 1, "GC must reclaim segment containing OP_NOP: {gc:?}");
    let read_back = blob_pack::read_all(&store, "b1", "k_over").unwrap().expect("live object");
    assert_eq!(read_back, body);

    blob_pack::evict_registry_for_test(&store);
    let _ = fs::remove_dir_all(&dir);
}
