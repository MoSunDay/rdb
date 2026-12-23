use crate::store::ops::*;
use crate::store::rocksdb;
use crate::store::{Store, WriteBatch};

fn open_tmp() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = rocksdb::open(dir.path().to_str().unwrap()).expect("open");
    (dir, store)
}

#[test]
fn delete_range_removes_only_window() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"70/", b"a", b"1").unwrap();
    rocksdb::set(&store, b"70/", b"b", b"2").unwrap();
    rocksdb::set(&store, b"70/", b"c", b"3").unwrap();
    delete_range(&store, b"70/b", b"70/c").unwrap();
    assert_eq!(rocksdb::get(&store, b"70/", b"a"), Ok(Some(b"1".to_vec())));
    assert_eq!(rocksdb::get(&store, b"70/", b"b"), Ok(None));
    assert_eq!(rocksdb::get(&store, b"70/", b"c"), Ok(Some(b"3".to_vec())));
}

#[test]
fn delete_range_empty_upper_wipes_to_end() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"10/", b"low", b"0").unwrap();
    rocksdb::set(&store, b"70/", b"a", b"1").unwrap();
    rocksdb::set(&store, b"99/", b"z", b"9").unwrap();
    delete_range(&store, b"70/", b"").unwrap();
    assert_eq!(rocksdb::get(&store, b"70/", b"a"), Ok(None));
    assert_eq!(rocksdb::get(&store, b"99/", b"z"), Ok(None)); // >= 70/
    assert_eq!(
        rocksdb::get(&store, b"10/", b"low"),
        Ok(Some(b"0".to_vec()))
    ); // < 70/
}

#[test]
fn batch_write_is_atomic_and_sync() {
    let (_dir, store) = open_tmp();
    let mut batch = WriteBatch::default();
    batch.put(b"70/x", b"1");
    batch.put(b"70/y", b"2");
    batch.delete(b"70/x");
    batch_write(&store, batch).unwrap();
    assert_eq!(rocksdb::get(&store, b"70/", b"x"), Ok(None));
    assert_eq!(rocksdb::get(&store, b"70/", b"y"), Ok(Some(b"2".to_vec())));
}

#[test]
fn prefix_collect_respects_limit() {
    let (_dir, store) = open_tmp();
    for k in ["a", "b", "c"] {
        rocksdb::set(&store, b"70/", k.as_bytes(), b"v").unwrap();
    }
    rocksdb::set(&store, b"71/", b"other", b"v").unwrap();
    let pairs = prefix_iter_collect(&store, b"70/", 2).unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0, b"70/a".to_vec());
    let all = prefix_iter_collect(&store, b"70/", 0).unwrap();
    assert_eq!(all.len(), 3);
    let keys = prefix_keys_collect(&store, b"70/", 0);
    assert_eq!(
        keys,
        vec![b"70/a".to_vec(), b"70/b".to_vec(), b"70/c".to_vec()]
    );
    assert_eq!(prefix_keys_collect(&store, b"70/", 2).len(), 2);
    assert!(prefix_keys_collect(&store, b"88/", 0).is_empty());
}

#[test]
fn for_each_from_visits_ordered_and_stops() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"70/", b"a", b"1").unwrap();
    rocksdb::set(&store, b"70/", b"b", b"2").unwrap();
    rocksdb::set(&store, b"70/", b"c", b"3").unwrap();
    let mut seen = Vec::new();
    for_each_from(&store, b"70/", false, &mut |k, _| {
        seen.push(k.to_vec());
        true
    })
    .unwrap();
    assert_eq!(seen.len(), 3);
    // stop signal honored
    let mut count = 0;
    for_each_from(&store, b"70/", false, &mut |_, _| {
        count += 1;
        count < 2
    })
    .unwrap();
    assert_eq!(count, 2);
    // exclusive resume skips the cursor key itself
    let mut resumed = Vec::new();
    for_each_from(&store, b"70/a", true, &mut |k, _| {
        resumed.push(k.to_vec());
        true
    })
    .unwrap();
    assert_eq!(resumed, vec![b"70/b".to_vec(), b"70/c".to_vec()]);
}

/// D10: the descending twin visits `<= from` (inclusive start),
/// honors the stop signal, and `excl_from` skips a leading key
/// equal to `from` (exclusive cursor). The successor-pinned upper
/// bound keeps `from` itself inside the window.
#[test]
fn for_each_down_from_visits_descending_and_stops() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"70/", b"10", b"1").unwrap();
    rocksdb::set(&store, b"70/", b"20", b"2").unwrap();
    rocksdb::set(&store, b"70/", b"30", b"3").unwrap();
    // `from` does not exist: start at the first key <= it.
    let mut seen = Vec::new();
    for_each_down_from(&store, b"70/25", false, &mut |k, v| {
        seen.push((k.to_vec(), v.to_vec()));
        true
    })
    .unwrap();
    assert_eq!(
        seen,
        vec![
            (b"70/20".to_vec(), b"2".to_vec()),
            (b"70/10".to_vec(), b"1".to_vec()),
        ]
    );
    // `from` exists and is inclusive: it is the first visit.
    let mut incl = Vec::new();
    for_each_down_from(&store, b"70/20", false, &mut |k, _| {
        incl.push(k.to_vec());
        true
    })
    .unwrap();
    assert_eq!(incl, vec![b"70/20".to_vec(), b"70/10".to_vec()]);
    // Exclusive start skips the cursor key itself.
    let mut excl = Vec::new();
    for_each_down_from(&store, b"70/20", true, &mut |k, _| {
        excl.push(k.to_vec());
        true
    })
    .unwrap();
    assert_eq!(excl, vec![b"70/10".to_vec()]);
    // Stop signal honored mid-scan.
    let mut count = 0;
    for_each_down_from(&store, b"70/30", false, &mut |_, _| {
        count += 1;
        count < 2
    })
    .unwrap();
    assert_eq!(count, 2);
    // Starting below every key exhausts cleanly.
    assert_eq!(
        for_each_down_from(&store, b"70/05", false, &mut |_, _| true),
        Ok(())
    );
}

/// D9: reaching the range tail is a clean `Ok(())` -- the raw iterator
/// is consumed as `Result` items now, so a mid-scan RocksDB error
/// propagates as `Err` instead of silently truncating the scan (a
/// store error cannot be injected cheaply here; the Err-shaped
/// contract is exercised by the `Result<(), String>` signature and
/// every caller already treats it as fallible).
#[test]
fn for_each_from_exhaustion_is_clean_ok() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"70/", b"a", b"1").unwrap();
    // full traversal ends Ok at the tail
    let mut seen = 0;
    assert_eq!(
        for_each_from(&store, b"70/", false, &mut |_, _| {
            seen += 1;
            true
        }),
        Ok(())
    );
    assert_eq!(seen, 1);
    // starting past every key also exhausts cleanly
    assert_eq!(
        for_each_from(&store, b"99/", false, &mut |_, _| true),
        Ok(())
    );
    // exclusive start on the last key visits nothing
    assert_eq!(
        for_each_from(&store, b"70/a", true, &mut |_, _| true),
        Ok(())
    );
}

#[test]
fn first_key_from_bounds() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"70/", b"m", b"v").unwrap();
    assert_eq!(
        first_key_from(&store, b"70/").unwrap(),
        Some(b"70/m".to_vec())
    );
    assert_eq!(first_key_from(&store, b"70/n").unwrap(), None);
    assert_eq!(first_key_from(&store, b"").unwrap(), Some(b"70/m".to_vec()));
}

#[test]
fn delete_range_paged_wipes_in_multiple_batches() {
    let (_dir, store) = open_tmp();
    for (k, v) in [
        ("a", b"1"),
        ("b", b"2"),
        ("c", b"3"),
        ("d", b"4"),
        ("e", b"5"),
    ] {
        rocksdb::set(&store, b"70/", k.as_bytes(), v).unwrap();
    }
    rocksdb::set(&store, b"90/", b"keep", b"x").unwrap(); // outside the window
    let upper = b"70/z".to_vec();
    // page=2: three deleting rounds (2 + 2 + 1), then an empty page.
    let (n1, c1) = delete_page_once(&store, b"70/a", &upper, 2).unwrap();
    assert_eq!((n1, c1.as_slice()), (2, b"70/c".as_slice()));
    let (n2, c2) = delete_page_once(&store, &c1, &upper, 2).unwrap();
    assert_eq!((n2, c2.as_slice()), (2, b"70/e".as_slice()));
    let (n3, c3) = delete_page_once(&store, &c2, &upper, 2).unwrap();
    assert_eq!((n3, c3.as_slice()), (1, b"70/e".as_slice()));
    let (n4, _) = delete_page_once(&store, &c3, &upper, 2).unwrap();
    assert_eq!(n4, 0);
    for k in ["a", "b", "c", "d", "e"] {
        assert_eq!(rocksdb::get(&store, b"70/", k.as_bytes()), Ok(None));
    }
    assert_eq!(
        rocksdb::get(&store, b"90/", b"keep"),
        Ok(Some(b"x".to_vec()))
    );
    // reseed: the packaged loop returns the same total
    for (k, v) in [
        ("a", b"1"),
        ("b", b"2"),
        ("c", b"3"),
        ("d", b"4"),
        ("e", b"5"),
    ] {
        rocksdb::set(&store, b"70/", k.as_bytes(), v).unwrap();
    }
    assert_eq!(
        delete_range_paged_inner(&store, b"70/a", &upper, 2).unwrap(),
        5
    );
}

#[test]
fn delete_range_paged_empty_upper_wipes_to_end() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"10/", b"low", b"0").unwrap();
    rocksdb::set(&store, b"70/", b"a", b"1").unwrap();
    rocksdb::set(&store, b"99/", b"z", b"9").unwrap();
    assert_eq!(delete_range_paged_inner(&store, b"70/", b"", 2).unwrap(), 2);
    assert_eq!(rocksdb::get(&store, b"70/", b"a"), Ok(None));
    assert_eq!(rocksdb::get(&store, b"99/", b"z"), Ok(None)); // >= 70/
    assert_eq!(
        rocksdb::get(&store, b"10/", b"low"),
        Ok(Some(b"0".to_vec()))
    ); // < 70/
}

#[test]
fn delete_range_paged_empty_range_returns_zero() {
    let (_dir, store) = open_tmp();
    rocksdb::set(&store, b"70/", b"a", b"1").unwrap();
    // window with nothing inside
    assert_eq!(
        delete_range_paged_inner(&store, b"80/", b"90/", 2).unwrap(),
        0
    );
    // open-ended range starting past the last key
    assert_eq!(
        delete_range_paged_inner(&store, b"70/b", b"", 2).unwrap(),
        0
    );
    assert_eq!(rocksdb::get(&store, b"70/", b"a"), Ok(Some(b"1".to_vec())));
}

#[tokio::test]
async fn async_twins_match_sync_results() {
    let (_dir, store) = open_tmp();
    let shared = Arc::new(store);
    let mut batch = WriteBatch::default();
    batch.put(b"70/k", b"v");
    batch_write_async(Arc::clone(&shared), batch).await.unwrap();
    assert_eq!(get_physical(&shared, b"70/k").unwrap(), Some(b"v".to_vec()));
    delete_range_async(Arc::clone(&shared), b"70/k".to_vec(), b"70/l".to_vec())
        .await
        .unwrap();
    assert_eq!(get_physical(&shared, b"70/k").unwrap(), None);
    // paged async twin deletes to the same effect and reports the total
    let mut batch = WriteBatch::default();
    batch.put(b"70/p1", b"1");
    batch.put(b"70/p2", b"2");
    batch_write_async(Arc::clone(&shared), batch).await.unwrap();
    assert_eq!(
        delete_range_paged_async(Arc::clone(&shared), b"70/p".to_vec(), b"70/q".to_vec())
            .await
            .unwrap(),
        2
    );
    assert_eq!(get_physical(&shared, b"70/p2").unwrap(), None);
}
