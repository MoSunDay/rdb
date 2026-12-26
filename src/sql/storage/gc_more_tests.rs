//! Dropped-table, capped-sweep, and vector-index GC unit tests (`16-4`).

use super::*;
use super::tests::{put, schema, shared, ts_of, versions_of};
use crate::sql::storage::row::{encode_row, pk_encode, row_slot, version_key, visible_value};
use crate::sql::storage::schema::Value;


#[test]
fn dropped_table_rows_deleted_beyond_watermark() {
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2"));
    put(&shared, &s, 1, 3, None); // newest is a tombstone
    let dropped: HashSet<u32> = [7].into();
    // Watermark 2: the ts3 tombstone is above it, yet the whole
    // dropped group (every version, any header) must go.
    assert_eq!(sweep(&shared.store, 2, &dropped), 3);
    assert!(versions_of(&shared, &s, 1).is_empty());
}

#[test]
fn dropped_table_rows_deleted_with_live_anchor() {
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2")); // would be the live anchor
    let dropped: HashSet<u32> = [7].into();
    assert_eq!(sweep(&shared.store, 2, &dropped), 2);
    assert!(versions_of(&shared, &s, 1).is_empty());
}

#[test]
fn dropped_table_does_not_touch_other_tables() {
    let shared = shared();
    let a = schema(7);
    let b = schema(8);
    put(&shared, &a, 1, 1, Some("a1"));
    put(&shared, &b, 1, 1, Some("b1"));
    put(&shared, &b, 1, 2, Some("b2"));
    let dropped: HashSet<u32> = [7].into();
    // a's dropped version + b's shadowed ts1 version.
    assert_eq!(sweep(&shared.store, 2, &dropped), 2);
    assert!(versions_of(&shared, &a, 1).is_empty());
    assert_eq!(ts_of(&versions_of(&shared, &b, 1)), vec![2]);
}

#[test]
fn dropped_table_index_entries_deleted() {
    use crate::sql::index::keys::{secondary_key, unique_key};
    let shared = shared();
    // One secondary and one unique entry under the dropped table.
    let col_key = crate::sql::storage::codec::encode_key(&Value::Str("x".into())).unwrap();
    let pk_key = pk_encode(&Value::Int(1)).unwrap();
    let mut batch = WriteBatch::default();
    batch.put(secondary_key(7, 0, &col_key, &pk_key), b"".as_slice());
    batch.put(unique_key(7, 1, &col_key), &pk_key);
    ops::batch_write(&shared.store, batch).unwrap();
    let dropped: HashSet<u32> = [7].into();
    assert_eq!(sweep(&shared.store, 1, &dropped), 2);
    let mut leftovers = 0usize;
    ops::for_each_from(&shared.store, b"0/", false, &mut |key, _| {
        if let Some((_, tid, _, _)) = keys::parse_index_key(key) {
            if tid == 7 {
                leftovers += 1;
            }
        }
        true
    })
    .unwrap();
    assert_eq!(leftovers, 0);
}

/// The current Drop shape retires the id via the
/// `sql_dropped/<id>` side entry alone: an id present ONLY there
/// must be fully swept -- rows and index entries alike.
#[test]
fn side_set_dropped_id_is_fully_swept() {
    use crate::sql::index::keys::{secondary_key, unique_key};
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 3, Some("v3"));
    // One secondary and one unique entry under the same id.
    let col_key = crate::sql::storage::codec::encode_key(&Value::Str("x".into())).unwrap();
    let pk_key = pk_encode(&Value::Int(1)).unwrap();
    let mut batch = WriteBatch::default();
    batch.put(secondary_key(7, 0, &col_key, &pk_key), b"".as_slice());
    batch.put(unique_key(7, 1, &col_key), &pk_key);
    ops::batch_write(&shared.store, batch).unwrap();
    // FSM: id-less "" name tombstone + the id-keyed marker.
    {
        let mut raft = shared.raft.write().unwrap();
        raft.kv.insert(catalog::catalog_key("t"), String::new());
        raft.kv.insert(catalog::dropped_id_key(7), "t".to_string());
    }
    let dropped: HashSet<u32> = catalog::dropped_ids(&shared).into_iter().collect();
    assert_eq!(dropped, [7].into());
    // Both row versions and both index entries die in one sweep.
    assert_eq!(sweep(&shared.store, 1, &dropped), 4);
    assert!(versions_of(&shared, &s, 1).is_empty());
    let mut leftovers = 0usize;
    ops::for_each_from(&shared.store, b"0/", false, &mut |key, _| {
        if let Some((_, tid, _, _)) = keys::parse_index_key(key) {
            if tid == 7 {
                leftovers += 1;
            }
        }
        true
    })
    .unwrap();
    assert_eq!(leftovers, 0);
}

/// The RENAME shape -- id-less "" tombstone at the old name, the
/// id live under the new name, NO side entry -- must never sweep
/// the id's data: only the ordinary MVCC rules apply.
#[test]
fn renamed_live_id_is_never_swept() {
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2"));
    put(&shared, &s, 1, 3, Some("v3"));
    let mut renamed = schema(7);
    renamed.name = "renamed".into();
    {
        let mut raft = shared.raft.write().unwrap();
        raft.kv.insert(catalog::catalog_key("t"), String::new());
        raft.kv.insert(
            catalog::catalog_key("renamed"),
            serde_json::to_string(&renamed).unwrap(),
        );
    }
    let dropped: HashSet<u32> = catalog::dropped_ids(&shared).into_iter().collect();
    assert!(dropped.is_empty(), "rename must not retire the id");
    // Normal sweep only: the shadowed ts1 goes, the ts2 anchor and
    // the above-watermark ts3 stay (a mis-retired id would have
    // deleted all three).
    assert_eq!(sweep(&shared.store, 2, &dropped), 1);
    assert_eq!(ts_of(&versions_of(&shared, &s, 1)), vec![3, 2]);
}

#[test]
fn prepared_version_does_not_become_anchor_or_delete_live_row() {
    let shared = shared();
    let s = schema(9);
    // Live committed row at ts=10, uncommitted 2PC PREPARED version at ts=20.
    put(&shared, &s, 1, 10, Some("live"));
    let pk_key = pk_encode(&Value::Int(1)).unwrap();
    let prep_key = version_key(&s, row_slot(&s, &pk_key), &pk_key, 20);
    let mut batch = WriteBatch::default();
    let mut prep_val = vec![crate::sql::storage::row::HEADER_PREPARED];
    prep_val.extend_from_slice(
        &encode_row(&s, &[Value::Int(1), Value::Str("prep".into())]).unwrap(),
    );
    batch.put(prep_key, prep_val);
    ops::batch_write(&shared.store, batch).unwrap();

    let deleted = sweep(&shared.store, 30, &HashSet::new());
    assert_eq!(
        deleted, 0,
        "PREPARED must never shadow a live committed row"
    );
    assert_eq!(ts_of(&versions_of(&shared, &s, 1)), vec![20, 10]);
    let vs = versions_of(&shared, &s, 1);
    assert!(visible_value(vs.iter().map(|(t, b)| (*t, b.as_slice())), 30).is_some());
}

#[test]
fn dropped_table_sweeps_vector_keys_and_live_table_sweeps_orphan_indexes() {
    let shared = shared();
    let dropped_tid = 77u32;
    let live_tid = 88u32;
    let v_meta = crate::sql::index::vector::meta_key(dropped_tid, 1);
    let v_cent = crate::sql::index::vector::centroid_key(dropped_tid, 1);
    let v_post = crate::sql::index::vector::posting_key(dropped_tid, 1, 0);
    let ck = crate::sql::storage::codec::encode_key(&Value::Int(42)).unwrap();
    let orphan_sec = crate::sql::index::keys::secondary_key(live_tid, 1, &ck, b"pk1");
    let live_uniq = crate::sql::index::keys::unique_key(live_tid, 1, &ck);

    let mut batch = WriteBatch::default();
    batch.put(&v_meta, b"m");
    batch.put(&v_cent, b"c");
    batch.put(&v_post, b"p");
    batch.put(&orphan_sec, b"");
    batch.put(&live_uniq, b"pk1");
    ops::batch_write(&shared.store, batch).unwrap();

    let mut dropped = HashSet::new();
    dropped.insert(dropped_tid);
    let mut live_indexes = HashSet::new();
    live_indexes.insert((
        live_tid,
        1u32,
        crate::sql::storage::codec::KIND_SQL_UNIQUE_INDEX,
    ));

    let mut live_tables = HashSet::new();
    live_tables.insert(live_tid);
    let live_vec: HashSet<(u32, u32)> = HashSet::new();
    let deleted = sweep_with_live_indexes(
        &shared.store,
        100,
        &dropped,
        Some((&live_tables, &live_indexes, &live_vec)),
        1000,
    );
    assert_eq!(deleted, 4, "3 dropped vector keys + 1 orphan secondary key");
    assert!(ops::get_physical(&shared.store, &v_meta).unwrap().is_none());
    assert!(ops::get_physical(&shared.store, &v_cent).unwrap().is_none());
    assert!(ops::get_physical(&shared.store, &v_post).unwrap().is_none());
    assert!(ops::get_physical(&shared.store, &orphan_sec)
        .unwrap()
        .is_none());
    assert!(ops::get_physical(&shared.store, &live_uniq)
        .unwrap()
        .is_some());
}
