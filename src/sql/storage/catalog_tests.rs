use super::*;
use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType};
use crate::state::testutil;
use std::collections::HashMap;
use std::sync::Arc;

#[test]
fn catalog_key_shape() {
    assert_eq!(catalog_key("users"), "sql_catalog/users");
}

fn schema_json(id: u32, name: &str) -> String {
    serde_json::to_string(&TableSchema {
        id,
        name: name.to_string(),
        columns: vec![ColumnDef {
            name: "id".to_string(),
            sql_type: SqlType::Int,
            nullable: false,
            default: None,
        }],
        pk: vec!["id".to_string()],
        auto_increment: None,
        engine: Engine::Row,
        indexes: Vec::new(),
        key_model: KeyModel::MySql,
        distribution: None,
        ordered_native: false,
        base_column_count: None,
        checks: Vec::new(),
        foreign_keys: Vec::new(),
        raw_sql: None,
    })
    .unwrap()
}

fn shared_with_kv(entries: Vec<(String, String)>) -> Arc<Shared> {
    let shared = Arc::new(testutil::shared_with(testutil::test_config()));
    {
        let mut raft = shared.raft.write().unwrap();
        for (k, v) in entries {
            raft.kv.insert(k, v);
        }
    }
    shared
}

/// Id allocation is monotone over BOTH id sources on the stub kv
/// view: live schemas and decimal drop tombstones. Empty values
/// (pre-upgrade "" tombstones) and non-catalog keys never feed it.
#[test]
fn next_table_id_is_monotone_over_stub_kv_tombstones() {
    let shared = shared_with_kv(vec![
        (catalog_key("live"), schema_json(5, "live")),
        (catalog_key("gone"), "3".to_string()),
        (catalog_key("gone_hi"), "9".to_string()),
        (catalog_key("legacy"), String::new()),
        ("other/42".to_string(), "42".to_string()),
    ]);
    let mut dropped = dropped_ids(&shared);
    dropped.sort_unstable();
    assert_eq!(dropped, vec![3, 9]);
    assert_eq!(next_table_id(&shared), 10, "max(live=5, dropped=9) + 1");
    assert_eq!(next_table_id(&shared_with_kv(Vec::new())), 1);
}

/// Real nodes (and any restart) read the FSM `live_kv` map, not the
/// stub kv: tombstones must stay visible to id allocation there.
#[test]
fn dropped_ids_reads_the_fsm_live_kv_view() {
    let map: crate::rpc_util::KvMap = Arc::new(std::sync::RwLock::new(HashMap::new()));
    {
        let mut m = map.write().unwrap();
        m.insert(catalog_key("t"), schema_json(2, "t"));
        m.insert(catalog_key("dropped"), "7".to_string());
        m.insert("unrelated".to_string(), "99".to_string());
    }
    let raft = std::sync::RwLock::new(RaftState {
        live_kv: Some(map),
        ..Default::default()
    });
    assert_eq!(dropped_ids_raft(&raft), vec![7]);
    assert_eq!(list_tables_raft(&raft).len(), 1, "live schema still listed");
}

/// `queue_drop` writes the id-less name tombstone AND the
/// `sql_dropped/<id>` marker; a later same-name Put (recreate /
/// TRUNCATE's fresh id) overwrites only the name entry, so the id
/// STAYS in the dropped set and GC still reclaims its bytes.
#[test]
fn queue_drop_side_entry_survives_same_name_put() {
    let shared = shared_with_kv(vec![(catalog_key("t"), schema_json(4, "t"))]);
    let queued = {
        let mut guard = shared.raft.write().unwrap();
        let mut txn = begin(&mut guard, "DDL").unwrap();
        txn.queue_drop("t", 4).unwrap()
    };
    assert_eq!(queued.len(), 2, "name tombstone + id marker");
    assert_eq!(
        (queued[0].key.as_str(), queued[0].value.as_str()),
        (catalog_key("t").as_str(), ""),
        "name tombstone is id-less"
    );
    assert_eq!(
        (queued[1].key.as_str(), queued[1].value.as_str()),
        (dropped_id_key(4).as_str(), "t")
    );
    // The stub kv applies eagerly: the id already reads as dropped.
    assert_eq!(dropped_ids(&shared), vec![4]);
    // ... and survives the same-name Put that follows a recreate.
    {
        let mut guard = shared.raft.write().unwrap();
        let mut txn = begin(&mut guard, "DDL").unwrap();
        let schema = serde_json::from_str::<TableSchema>(&schema_json(9, "t")).unwrap();
        txn.queue_put(&schema).unwrap();
    }
    assert_eq!(
        dropped_ids(&shared),
        vec![4],
        "same-name put must not erase the dropped-id record"
    );
}

/// The RENAME shape -- id-less `""` tombstone at the old name, NO
/// side entry, the id live under the new name -- never reads as
/// dropped: GC leaves the renamed table's rows alone and id
/// allocation still counts the live id.
#[test]
fn rename_shape_tombstone_is_not_a_dropped_id() {
    let shared = shared_with_kv(vec![
        (catalog_key("old"), String::new()),
        (catalog_key("new"), schema_json(6, "new")),
    ]);
    assert!(dropped_ids(&shared).is_empty());
    assert_eq!(
        next_table_id(&shared),
        7,
        "the live id 6 still bounds allocation"
    );
}
