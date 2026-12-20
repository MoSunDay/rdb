//! Immutable Stage-1 -> Stage-2 contract suite for `StoragePort` & `ClusterRuntimePort` (02-3).
//!
//! Stage 1 verifies the transitional `StoragePort::LegacyRocks` implementation;
//! Stage 2 (`06-1` / `06-2`) swaps ONLY `open_contract_port` to `StoragePort::Orkv`
//! and `ClusterRuntimePort::NativeCluster` onto `orkv-cluster` with ZERO changes
//! to the contract assertions below.

use std::sync::Arc;

use serde_json::json;
use tempfile::TempDir;

use rdb::cluster_port::legacy_guard::assert_no_slot_key_prefix;
use rdb::storage_port::keyspace::{CF_JSON_IDX, CF_KV, CF_MQ_META, CF_SQL_IDX, CF_SQL_ROW, CF_SYS};
use rdb::storage_port::multimodel::{
    columnar_delete_meta, columnar_list_metas, columnar_put_meta, json_delete, json_extract_path,
    json_get, json_put, log_append, log_bounds, log_fetch, log_truncate_before, mq_meta_delete,
    mq_meta_get, mq_meta_put, mq_meta_scan, search_delete_doc, search_get_doc, search_put_doc,
    search_scan_docs,
};
use rdb::storage_port::types::{
    batch_delete, batch_delete_range, batch_put, new_batch, LogAppendInput, LogBounds, PortError,
    SearchDoc,
};
use rdb::storage_port::{
    backend_kind, create_checkpoint, from_legacy_store, kv_delete, kv_delete_range, kv_get,
    kv_mget, kv_put, kv_scan_prefix, kv_scan_range, kv_scan_reverse, kv_write_batch,
    sql_latest_row_version, sql_put_index_entry, sql_put_row_version, sql_scan_index_prefix,
    sql_scan_table_versions, tx_begin, tx_commit, tx_delete, tx_delete_range, tx_get, tx_put,
    tx_rollback_to, tx_savepoint, StoragePort,
};
use rdb::store;

/// Single backend factory: Stage 2 (`06-1`) switches this factory to `StoragePort::Orkv`.
fn open_contract_port() -> (TempDir, StoragePort) {
    let dir = tempfile::tempdir().expect("tempdir");
    let st = store::open(dir.path().join("db").to_str().unwrap()).expect("open store");
    (dir, from_legacy_store(Arc::new(st)))
}

fn reopen_checkpoint_port(ckpt_dir: &std::path::Path) -> StoragePort {
    let st = store::open(ckpt_dir.to_str().unwrap()).expect("reopen checkpoint store");
    from_legacy_store(Arc::new(st))
}

#[test]
fn contract_kv_cf_isolation_scans_batch_and_delete_range() {
    let (_dir, port) = open_contract_port();
    let _kind = backend_kind(&port);

    // Same logical key across distinct ORkv-aligned CFs MUST remain strictly isolated.
    let key = b"kv/shared_id";
    assert_no_slot_key_prefix(key).unwrap();
    kv_put(&port, CF_KV, key, b"kv_val").unwrap();
    kv_put(&port, CF_SQL_ROW, key, b"sql_val").unwrap();
    kv_put(&port, CF_MQ_META, key, b"mq_val").unwrap();
    kv_put(&port, CF_SYS, key, b"sys_val").unwrap();

    assert_eq!(kv_get(&port, CF_KV, key).unwrap(), Some(b"kv_val".to_vec()));
    assert_eq!(
        kv_get(&port, CF_SQL_ROW, key).unwrap(),
        Some(b"sql_val".to_vec())
    );
    assert_eq!(
        kv_get(&port, CF_MQ_META, key).unwrap(),
        Some(b"mq_val".to_vec())
    );
    assert_eq!(
        kv_get(&port, CF_SYS, key).unwrap(),
        Some(b"sys_val".to_vec())
    );

    // MGET, prefix scan, range scan, reverse scan, WriteBatch, and DeleteRange.
    let mut batch = new_batch();
    for i in 1..=5u8 {
        let k = format!("kv/item:{i:02}").into_bytes();
        batch_put(&mut batch, CF_KV, k, vec![i]);
    }
    kv_write_batch(&port, batch).unwrap();

    let got = kv_mget(&port, CF_KV, &[b"kv/item:01", b"kv/missing", b"kv/item:05"]).unwrap();
    assert_eq!(got, vec![Some(vec![1]), None, Some(vec![5])]);

    let pfx = kv_scan_prefix(&port, CF_KV, b"kv/item:", 10).unwrap();
    assert_eq!(pfx.len(), 5);
    assert_eq!(pfx[0].0, b"kv/item:01");
    assert_eq!(pfx[4].0, b"kv/item:05");

    let rng = kv_scan_range(&port, CF_KV, b"kv/item:02", b"kv/item:05", 10).unwrap();
    assert_eq!(rng.len(), 3);
    assert_eq!(rng[0].0, b"kv/item:02");
    assert_eq!(rng[2].0, b"kv/item:04");

    let rev = kv_scan_reverse(&port, CF_KV, b"kv/item:", 2).unwrap();
    assert_eq!(rev.len(), 2);
    assert_eq!(rev[0].0, b"kv/item:05");
    assert_eq!(rev[1].0, b"kv/item:04");

    kv_delete_range(&port, CF_KV, b"kv/item:02", b"kv/item:05").unwrap();
    let after = kv_scan_prefix(&port, CF_KV, b"kv/item:", 10).unwrap();
    let keys: Vec<Vec<u8>> = after.into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, vec![b"kv/item:01".to_vec(), b"kv/item:05".to_vec()]);

    let mut cleanup = new_batch();
    batch_delete(&mut cleanup, CF_KV, b"kv/item:01".to_vec());
    batch_delete_range(
        &mut cleanup,
        CF_KV,
        b"kv/item:05".to_vec(),
        b"kv/item:99".to_vec(),
    );
    kv_write_batch(&port, cleanup).unwrap();
    assert!(kv_scan_prefix(&port, CF_KV, b"kv/item:", 10)
        .unwrap()
        .is_empty());

    kv_delete(&port, CF_KV, key).unwrap();
    assert_eq!(kv_get(&port, CF_KV, key).unwrap(), None);
    // Other CFs unaffected by CF_KV delete.
    assert_eq!(
        kv_get(&port, CF_SYS, key).unwrap(),
        Some(b"sys_val".to_vec())
    );
}

#[test]
fn contract_ordered_sql_mvcc_and_index_scans() {
    let (_dir, port) = open_contract_port();
    let tid = 42u32;

    sql_put_row_version(&port, tid, b"pk_01", 10, b"v10").unwrap();
    sql_put_row_version(&port, tid, b"pk_01", 25, b"v25").unwrap();
    sql_put_row_version(&port, tid, b"pk_02", 15, b"v15").unwrap();

    // Snapshot reads must observe exact visible version at read_ts.
    assert_eq!(
        sql_latest_row_version(&port, tid, b"pk_01", 5).unwrap(),
        None
    );
    assert_eq!(
        sql_latest_row_version(&port, tid, b"pk_01", 10).unwrap(),
        Some((10, b"v10".to_vec()))
    );
    assert_eq!(
        sql_latest_row_version(&port, tid, b"pk_01", 24).unwrap(),
        Some((10, b"v10".to_vec()))
    );
    assert_eq!(
        sql_latest_row_version(&port, tid, b"pk_01", 25).unwrap(),
        Some((25, b"v25".to_vec()))
    );

    // Single-seek table scan returns the latest MVCC-visible version per PK at `read_ts`.
    assert_eq!(
        sql_scan_table_versions(&port, tid, 20).unwrap(),
        vec![
            (b"pk_01".to_vec(), 10, b"v10".to_vec()),
            (b"pk_02".to_vec(), 15, b"v15".to_vec()),
        ]
    );
    assert_eq!(
        sql_scan_table_versions(&port, tid, 100).unwrap(),
        vec![
            (b"pk_01".to_vec(), 25, b"v25".to_vec()),
            (b"pk_02".to_vec(), 15, b"v15".to_vec()),
        ]
    );

    // Secondary index contiguous prefix scan (`CF_SQL_IDX`, 0x1E).
    sql_put_index_entry(&port, 0x02, tid, 1, b"cat:book", b"pk_01", b"pk_01").unwrap();
    sql_put_index_entry(&port, 0x02, tid, 1, b"cat:game", b"pk_02", b"pk_02").unwrap();
    let idx_entries = sql_scan_index_prefix(&port, tid, 1, 0x02, 10).unwrap();
    assert_eq!(idx_entries.len(), 2);
    assert_eq!(idx_entries[0].1, b"pk_01");
    assert_eq!(idx_entries[1].1, b"pk_02");
    assert_ne!(CF_SQL_ROW, CF_SQL_IDX);
}

#[test]
fn contract_tx_ryw_savepoint_rollback_and_delete_range() {
    let (_dir, port) = open_contract_port();
    kv_put(&port, CF_KV, b"kv/base", b"orig").unwrap();
    kv_put(&port, CF_KV, b"kv/r:1", b"1").unwrap();
    kv_put(&port, CF_KV, b"kv/r:2", b"2").unwrap();
    kv_put(&port, CF_KV, b"kv/r:3", b"3").unwrap();

    let mut txn = tx_begin(100);
    tx_put(&mut txn, CF_KV, b"kv/a".to_vec(), b"1".to_vec());
    assert_eq!(
        tx_get(&port, &txn, CF_KV, b"kv/a").unwrap(),
        Some(b"1".to_vec())
    );
    assert_eq!(
        tx_get(&port, &txn, CF_KV, b"kv/base").unwrap(),
        Some(b"orig".to_vec())
    );

    tx_savepoint(&mut txn, "sp1");
    tx_put(&mut txn, CF_KV, b"kv/b".to_vec(), b"2".to_vec());
    tx_delete(&mut txn, CF_KV, b"kv/base".to_vec());
    assert_eq!(tx_get(&port, &txn, CF_KV, b"kv/base").unwrap(), None);

    tx_rollback_to(&mut txn, "sp1").unwrap();
    assert_eq!(tx_get(&port, &txn, CF_KV, b"kv/b").unwrap(), None);
    assert_eq!(
        tx_get(&port, &txn, CF_KV, b"kv/base").unwrap(),
        Some(b"orig".to_vec())
    );
    assert!(matches!(
        tx_rollback_to(&mut txn, "nonexistent"),
        Err(PortError::InvalidArgument(_))
    ));

    tx_delete_range(&mut txn, CF_KV, b"kv/r:1".to_vec(), b"kv/r:3".to_vec());
    assert_eq!(tx_get(&port, &txn, CF_KV, b"kv/r:2").unwrap(), None);
    assert_eq!(
        tx_get(&port, &txn, CF_KV, b"kv/r:3").unwrap(),
        Some(b"3".to_vec())
    );

    // Uncommitted writes are invisible outside txn.
    assert_eq!(kv_get(&port, CF_KV, b"kv/a").unwrap(), None);

    tx_commit(&port, txn).unwrap();
    assert_eq!(kv_get(&port, CF_KV, b"kv/a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(kv_get(&port, CF_KV, b"kv/r:1").unwrap(), None);
    assert_eq!(kv_get(&port, CF_KV, b"kv/r:2").unwrap(), None);
    assert_eq!(
        kv_get(&port, CF_KV, b"kv/r:3").unwrap(),
        Some(b"3".to_vec())
    );
}

#[test]
fn contract_multimodel_log_mq_jsonb_search_columnar_and_checkpoint() {
    let (dir, port) = open_contract_port();

    // 1. LogPort: strict monotonic physical offsets + truncate never renumbers.
    let entries = vec![
        LogAppendInput {
            ts_ms: 1_000,
            flags: 0,
            key: b"k0".to_vec(),
            value: b"m0".to_vec(),
            headers: vec![("h".into(), b"v0".to_vec())],
        },
        LogAppendInput {
            ts_ms: 1_001,
            flags: 1,
            key: b"k1".to_vec(),
            value: b"m1".to_vec(),
            headers: vec![],
        },
    ];
    assert_eq!(log_append(&port, "orders", 0, &entries).unwrap(), 0);
    assert_eq!(
        log_bounds(&port, "orders", 0).unwrap(),
        LogBounds {
            earliest_offset: 0,
            next_offset: 2
        }
    );
    let truncated = log_truncate_before(&port, "orders", 0, 1).unwrap();
    assert_eq!(truncated.earliest_offset, 1);
    assert_eq!(truncated.next_offset, 2);
    let fetched = log_fetch(&port, "orders", 0, 0, 10).unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].offset, 1);
    assert_eq!(log_append(&port, "orders", 0, &entries[..1]).unwrap(), 2);

    // 2. MQ Metadata (Kafka groups / AMQP exchanges & queues).
    mq_meta_put(&port, "amqp.queue", b"q.jobs", b"durable").unwrap();
    assert_eq!(
        mq_meta_get(&port, "amqp.queue", b"q.jobs").unwrap(),
        Some(b"durable".to_vec())
    );
    assert_eq!(mq_meta_scan(&port, "amqp.queue").unwrap().len(), 1);
    mq_meta_delete(&port, "amqp.queue", b"q.jobs").unwrap();
    assert_eq!(mq_meta_get(&port, "amqp.queue", b"q.jobs").unwrap(), None);

    // 3. JSONB Port (`CF_JSON_IDX`).
    let _ = CF_JSON_IDX;
    json_put(
        &port,
        "profiles",
        "u42",
        &json!({"user": {"name": "alice", "roles": ["admin", "dev"]}}),
    )
    .unwrap();
    assert_eq!(
        json_extract_path(&port, "profiles", "u42", "$.user.name").unwrap(),
        Some(json!("alice"))
    );
    assert!(json_get(&port, "profiles", "u42").unwrap().is_some());
    json_delete(&port, "profiles", "u42").unwrap();
    assert!(json_get(&port, "profiles", "u42").unwrap().is_none());

    // 4. Search & Columnar Ports.
    search_put_doc(
        &port,
        "code_symbols",
        &SearchDoc {
            id: "sym1".into(),
            source_json: r#"{"name":"open_db"}"#.into(),
            vector: Some(vec![0.5, 0.5]),
        },
    )
    .unwrap();
    assert_eq!(
        search_get_doc(&port, "code_symbols", "sym1")
            .unwrap()
            .unwrap()
            .vector,
        Some(vec![0.5, 0.5])
    );
    assert_eq!(
        search_scan_docs(&port, "code_symbols", 10).unwrap().len(),
        1
    );
    search_delete_doc(&port, "code_symbols", "sym1").unwrap();

    columnar_put_meta(&port, 9, 100, b"seg_meta_100").unwrap();
    assert_eq!(
        columnar_list_metas(&port, 9).unwrap(),
        vec![(100, b"seg_meta_100".to_vec())]
    );
    columnar_delete_meta(&port, 9, 100).unwrap();

    // 5. BackupPort: online hot checkpoint MUST reopen cleanly with committed state.
    kv_put(&port, CF_KV, b"kv/durable", b"checkpoint_ok").unwrap();
    let ckpt_dir = dir.path().join("ckpt");
    let summary = create_checkpoint(&port, &ckpt_dir).unwrap();
    assert!(summary.file_count >= 1 && summary.total_bytes > 0);
    let reopened = reopen_checkpoint_port(&ckpt_dir);
    assert_eq!(
        kv_get(&reopened, CF_KV, b"kv/durable").unwrap(),
        Some(b"checkpoint_ok".to_vec())
    );
}
