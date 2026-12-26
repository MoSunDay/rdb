//! Core MVCC GC unit tests (`16-4`).

use super::*;
use crate::sql::storage::row::{
    encode_row, encode_tombstone, pk_encode, row_slot, version_key, visible_value,
};
use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType, TableSchema, Value};
use crate::state::testutil;

pub(super) fn schema(id: u32) -> TableSchema {
    TableSchema {
        id,
        name: "t".into(),
        columns: vec![
            ColumnDef {
                name: "id".into(),
                sql_type: SqlType::Int,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "v".into(),
                sql_type: SqlType::VarChar,
                nullable: true,
                default: None,
            },
        ],
        pk: vec!["id".to_string()],
        auto_increment: None,
        engine: Engine::Row,
        indexes: vec![],
        key_model: KeyModel::MySql,
        distribution: None,
        ordered_native: false,
        base_column_count: None,
        checks: Vec::new(),
        foreign_keys: Vec::new(),
        raw_sql: None,
    }
}

pub(super) fn shared() -> Shared {
    testutil::shared_with(testutil::test_config())
}

/// Write one version: `live = Some(text)` -> live row, `None` -> tombstone.
pub(super) fn put(shared: &Shared, s: &TableSchema, pk: i64, ts: u64, live: Option<&str>) {
    let pk_key = pk_encode(&Value::Int(pk)).unwrap();
    let key = version_key(s, row_slot(s, &pk_key), &pk_key, ts);
    let val = match live {
        Some(text) => encode_row(s, &[Value::Int(pk), Value::Str(text.into())]).unwrap(),
        None => encode_tombstone(),
    };
    let mut batch = WriteBatch::default();
    batch.put(key, val);
    ops::batch_write(&shared.store, batch).unwrap();
}

/// Remaining versions of one pk as `(ts, raw value)`, newest-first
/// (the order the physical walk delivers them in).
pub(super) fn versions_of(shared: &Shared, s: &TableSchema, pk: i64) -> Vec<(u64, Vec<u8>)> {
    let pk_key = pk_encode(&Value::Int(pk)).unwrap();
    let mut out = Vec::new();
    ops::for_each_from(&shared.store, b"0/", false, &mut |key, val| {
        if let Some((_, tid, p, ts)) = parse_version_key(key) {
            if tid == s.id && p == pk_key {
                out.push((ts, val.to_vec()));
            }
        }
        true
    })
    .unwrap();
    out
}

pub(super) fn ts_of(versions: &[(u64, Vec<u8>)]) -> Vec<u64> {
    versions.iter().map(|(ts, _)| *ts).collect()
}

#[test]
fn tombstone_anchor_deletes_whole_group() {
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2"));
    put(&shared, &s, 1, 3, None);
    assert_eq!(sweep(&shared.store, 3, &HashSet::new()), 3);
    assert!(versions_of(&shared, &s, 1).is_empty());
}

#[test]
fn live_anchor_kept_older_deleted_newer_untouched() {
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2"));
    put(&shared, &s, 1, 3, None);
    assert_eq!(sweep(&shared.store, 2, &HashSet::new()), 1);
    assert_eq!(ts_of(&versions_of(&shared, &s, 1)), vec![3, 2]);
    // A reader at read_ts=2 still resolves to the kept ts2 row.
    let expected = encode_row(&s, &[Value::Int(1), Value::Str("v2".into())]).unwrap();
    let left = versions_of(&shared, &s, 1);
    let (val, ts) = visible_value(left.iter().map(|(t, v)| (*t, v.as_slice())), 2).unwrap();
    assert_eq!(ts, 2);
    assert_eq!(val, expected.as_slice());
}

#[test]
fn zero_watermark_deletes_nothing() {
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2"));
    assert_eq!(sweep(&shared.store, 0, &HashSet::new()), 0);
    assert_eq!(ts_of(&versions_of(&shared, &s, 1)), vec![2, 1]);
}

#[test]
fn versions_above_watermark_survive() {
    let shared = shared();
    let s = schema(7);
    for ts in 1..=4u64 {
        put(&shared, &s, 1, ts, Some("v"));
    }
    assert_eq!(sweep(&shared.store, 2, &HashSet::new()), 1); // only ts1 (below the anchor)
    assert_eq!(ts_of(&versions_of(&shared, &s, 1)), vec![4, 3, 2]);
}

#[test]
fn cap_bounds_one_sweep() {
    let shared = shared();
    let s = schema(7);
    for ts in 1..=4u64 {
        put(&shared, &s, 1, ts, Some("v"));
    }
    // anchor ts4 kept; ts3+ts2 fill the cap; ts1 waits for the next sweep.
    assert_eq!(sweep_capped(&shared.store, 4, &HashSet::new(), 2), 2);
    assert_eq!(ts_of(&versions_of(&shared, &s, 1)), vec![4, 1]);
    assert_eq!(sweep_capped(&shared.store, 4, &HashSet::new(), 2), 1);
    assert_eq!(ts_of(&versions_of(&shared, &s, 1)), vec![4]);
}

#[test]
fn adjacent_pk_groups_fold_independently() {
    let shared = shared();
    let s = schema(7);
    // Insertion order interleaves; the physical walk groups by pk_key.
    put(&shared, &s, 1, 1, Some("a1"));
    put(&shared, &s, 2, 1, Some("b1"));
    put(&shared, &s, 1, 2, Some("a2"));
    put(&shared, &s, 2, 2, None);
    put(&shared, &s, 1, 3, None);
    put(&shared, &s, 2, 3, Some("b3"));
    // wm=3: pk1's tombstone anchor wipes its group (3 deletes);
    // pk2 keeps its live anchor (2 deletes).
    assert_eq!(sweep(&shared.store, 3, &HashSet::new()), 5);
    assert!(versions_of(&shared, &s, 1).is_empty());
    assert_eq!(ts_of(&versions_of(&shared, &s, 2)), vec![3]);
}

#[test]
fn same_pk_different_tables_are_separate_groups() {
    let shared = shared();
    let a = schema(7);
    let b = schema(9);
    put(&shared, &a, 1, 1, Some("a1"));
    put(&shared, &a, 1, 2, Some("a2"));
    put(&shared, &b, 1, 1, Some("b1"));
    put(&shared, &b, 1, 2, None);
    // wm=2: table a keeps its live anchor (ts1 dies); table b's
    // tombstone anchor takes the whole group out.
    assert_eq!(sweep(&shared.store, 2, &HashSet::new()), 3);
    assert_eq!(ts_of(&versions_of(&shared, &a, 1)), vec![2]);
    assert!(versions_of(&shared, &b, 1).is_empty());
}

#[test]
fn oldest_registered_snapshot_pins_its_anchor() {
    let shared = shared();
    let s = schema(7);
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2"));
    put(&shared, &s, 1, 5, Some("v5"));
    shared.sql_ts.register_snapshot(2); // BEGIN at read_ts=2
    assert_eq!(
        sweep(&shared.store, shared.sql_ts.watermark(), &HashSet::new()),
        1
    );
    let left = versions_of(&shared, &s, 1);
    assert_eq!(ts_of(&left), vec![5, 2]);
    let (val, ts) = visible_value(left.iter().map(|(t, v)| (*t, v.as_slice())), 2).unwrap();
    assert_eq!(ts, 2);
    assert_eq!(val.first(), Some(&crate::sql::storage::row::HEADER_LIVE));
    shared.sql_ts.unregister_snapshot(2);
}

#[test]
fn resp_keys_sharing_the_slot_are_untouched() {
    let shared = shared();
    let s = schema(7);
    // RESP-plane key in the SAME slot, kind byte < 0x20: sorts ahead
    // of the SQL rows, must be skipped (not used as a region bound).
    let pk_key = pk_encode(&Value::Int(1)).unwrap();
    let mut resp_key = crate::store::rocksdb::slot_prefix(row_slot(&s, &pk_key));
    resp_key.push(0x01);
    resp_key.extend_from_slice(b"plain");
    let mut batch = WriteBatch::default();
    batch.put(resp_key.clone(), b"v");
    ops::batch_write(&shared.store, batch).unwrap();
    put(&shared, &s, 1, 1, Some("v1"));
    put(&shared, &s, 1, 2, Some("v2"));
    assert_eq!(sweep(&shared.store, 2, &HashSet::new()), 1);
    assert_eq!(
        ops::get_physical(&shared.store, &resp_key).unwrap(),
        Some(b"v".to_vec())
    );
}
