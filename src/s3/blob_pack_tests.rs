//! Unit & crash-recovery tests for S3 BlobPack Append-Only WAL + Group-Commit (`17-1`).

use std::fs::OpenOptions;
use std::io::Write;

use super::blob_pack::{
    delete_sync, evict_registry_for_test, head, put_async, put_sync, read_all, read_range,
    stats_for_test,
};
use super::object;

#[tokio::test]
async fn concurrent_32_puts_coalesce_and_survive_reopen_and_torn_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let store = object::open(tmp.path()).unwrap();
    object::create_bucket(&store, "bkt").unwrap();

    // 1. 32 concurrent 16 KiB PUTs must coalesce into far fewer than 32 fdatasync waves.
    let mut handles = Vec::new();
    for i in 0..32usize {
        let st = store.clone();
        handles.push(tokio::spawn(async move {
            let body = vec![(i as u8).wrapping_mul(7).wrapping_add(1); 16 * 1024];
            let etag = format!("\"e{i:04}\"");
            let meta = put_async(&st, "bkt", &format!("k{i:02}"), &body, &etag, "application/octet-stream")
                .await
                .unwrap();
            assert_eq!(meta.size, 16 * 1024);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let (waves, items) = stats_for_test(&store);
    assert_eq!(items, 32);
    assert!(waves < 32, "expected group-commit coalescing, got waves={waves}");

    // 2. Append torn/garbage bytes to segment tail (simulating SIGKILL mid-write).
    let seg = tmp.path().join(".blobpack").join("seg_000001.pack");
    {
        let mut f = OpenOptions::new().append(true).open(&seg).unwrap();
        f.write_all(b"S3BP\x01\x01\x00\x00\xDE\xAD\xBE\xEFpartial_torn_frame").unwrap();
        f.sync_data().unwrap();
    }

    // 3. Evict in-memory cache & reopen: CRC32C replay must truncate torn tail and keep all 32 objects (RPO=0).
    evict_registry_for_test(&store);
    for i in 0..32usize {
        let key = format!("k{i:02}");
        let m = head(&store, "bkt", &key).expect("recovered object meta");
        assert_eq!(m.size, 16 * 1024);
        assert_eq!(m.etag, format!("\"e{i:04}\""));
        let slice = read_range(&store, "bkt", &key, 100, 64).unwrap().unwrap();
        assert_eq!(slice, vec![(i as u8).wrapping_mul(7).wrapping_add(1); 64]);
        let full = read_all(&store, "bkt", &key).unwrap().unwrap();
        assert_eq!(full.len(), 16 * 1024);
    }

    // 4. Delete persists tombstone across reopen.
    assert!(delete_sync(&store, "bkt", "k00"));
    assert!(head(&store, "bkt", "k00").is_none());
    evict_registry_for_test(&store);
    assert!(head(&store, "bkt", "k00").is_none());
    assert!(head(&store, "bkt", "k01").is_some());

    // 5. Overwrite works cleanly across reopen.
    let updated = vec![0xABu8; 2048];
    put_sync(&store, "bkt", "k01", &updated, "\"newetag\"", "text/plain").unwrap();
    evict_registry_for_test(&store);
    assert_eq!(head(&store, "bkt", "k01").unwrap().etag, "\"newetag\"");
    assert_eq!(read_all(&store, "bkt", "k01").unwrap().unwrap(), updated);
}

#[test]
fn online_gc_reclaims_overwritten_and_deleted_space_by_at_least_45_pct_rpo_zero() {
    use super::blob_pack::compact_now;

    let tmp = tempfile::tempdir().unwrap();
    let store = object::open(tmp.path()).unwrap();
    object::create_bucket(&store, "gcbkt").unwrap();

    let pack_dir = tmp.path().join(".blobpack");
    let total_pack_bytes = || -> u64 {
        std::fs::read_dir(&pack_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
            .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
            .sum()
    };

    // Write 300 x 16 KiB objects (~4.8 MiB >= 4 MiB GC segment threshold).
    for i in 0..300u32 {
        let body = vec![(i % 251) as u8; 16 * 1024];
        put_sync(&store, "gcbkt", &format!("k{i:04}"), &body, &format!("\"v1-{i}\""), "application/octet-stream")
            .unwrap();
    }
    // Overwrite 150 objects with updated payloads & delete 100 objects -> ~250 dead frames (>55% dead).
    // (Use put_sync so we can measure pre-GC size cleanly before triggering compact_now.)
    for i in 0..150u32 {
        let body = vec![((i + 77) % 251) as u8; 16 * 1024];
        put_sync(&store, "gcbkt", &format!("k{i:04}"), &body, &format!("\"v2-{i}\""), "text/plain")
            .unwrap();
    }
    let peak_bytes = total_pack_bytes();
    for i in 150..250u32 {
        assert!(delete_sync(&store, "gcbkt", &format!("k{i:04}")));
    }
    let before_gc = total_pack_bytes().max(peak_bytes);
    let stats = compact_now(&store).unwrap();
    let after_gc = total_pack_bytes();

    assert!(
        after_gc * 100 <= before_gc * 55,
        "expected >= 45% disk space reclamation: before={before_gc}, after={after_gc}, stats={stats:?}"
    );

    // Reopen from disk (simulating restart/crash recovery): all 200 live objects intact, 100 deleted gone.
    evict_registry_for_test(&store);
    for i in 0..150u32 {
        let m = head(&store, "gcbkt", &format!("k{i:04}")).expect("overwritten live obj");
        assert_eq!(m.etag, format!("\"v2-{i}\""));
        assert_eq!(m.content_type, "text/plain");
        let got = read_all(&store, "gcbkt", &format!("k{i:04}")).unwrap().unwrap();
        assert_eq!(got, vec![((i + 77) % 251) as u8; 16 * 1024]);
    }
    for i in 150..250u32 {
        assert!(head(&store, "gcbkt", &format!("k{i:04}")).is_none(), "deleted obj {i} resurrected");
    }
    for i in 250..300u32 {
        let m = head(&store, "gcbkt", &format!("k{i:04}")).expect("untouched live obj");
        assert_eq!(m.etag, format!("\"v1-{i}\""));
        let got = read_all(&store, "gcbkt", &format!("k{i:04}")).unwrap().unwrap();
        assert_eq!(got, vec![(i % 251) as u8; 16 * 1024]);
    }
}

#[test]
fn cold_open_16_concurrent_puts_never_truncate_segment() {
    let dir = std::env::temp_dir().join(format!("rdb-bp-cold-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = object::open(&dir).expect("open");
    object::create_bucket(&store, "bcold").expect("bucket");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
    let mut handles = Vec::new();
    for tid in 0..16usize {
        let s = store.clone();
        let b = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            for j in 0..4usize {
                let key = format!("k_{tid:02}_{j}");
                let val = vec![(tid * 13 + j) as u8; 512];
                put_sync(&s, "bcold", &key, &val, "\"e\"", "application/octet-stream")
                    .expect("put_sync");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    evict_registry_for_test(&store);
    let reopened = object::open(&dir).expect("reopen");
    for tid in 0..16usize {
        for j in 0..4usize {
            let key = format!("k_{tid:02}_{j}");
            let got = read_all(&reopened, "bcold", &key)
                .expect("read")
                .expect("present after reopen");
            assert_eq!(got, vec![(tid * 13 + j) as u8; 512]);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
