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
