use crate::storage_port::from_legacy_store;
use crate::storage_port::multimodel::*;
use crate::storage_port::types::{LogAppendInput, LogBounds, SearchDoc};
use crate::storage_port::StoragePort;
use serde_json::json;
use std::sync::Arc;

fn test_port() -> (tempfile::TempDir, StoragePort) {
    let dir = tempfile::tempdir().unwrap();
    let st = crate::store::open(dir.path().join("db").to_str().unwrap()).unwrap();
    (dir, from_legacy_store(Arc::new(st)))
}

#[test]
fn log_monotonic_offsets_and_truncate_never_renumber() {
    let (_dir, port) = test_port();
    let inputs = vec![
        LogAppendInput {
            ts_ms: 100,
            flags: 0,
            key: b"k0".to_vec(),
            value: b"v0".to_vec(),
            headers: vec![],
        },
        LogAppendInput {
            ts_ms: 101,
            flags: 0,
            key: b"k1".to_vec(),
            value: b"v1".to_vec(),
            headers: vec![],
        },
        LogAppendInput {
            ts_ms: 102,
            flags: 0,
            key: b"k2".to_vec(),
            value: b"v2".to_vec(),
            headers: vec![],
        },
    ];
    assert_eq!(log_append(&port, "events", 0, &inputs).unwrap(), 0);
    let bounds = log_truncate_before(&port, "events", 0, 2).unwrap();
    assert_eq!(
        bounds,
        LogBounds {
            earliest_offset: 2,
            next_offset: 3
        }
    );
    let fetched = log_fetch(&port, "events", 0, 0, 10).unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].offset, 2);
    assert_eq!(fetched[0].value, b"v2");
    let next = log_append(&port, "events", 0, &inputs[..1]).unwrap();
    assert_eq!(next, 3);
}

#[test]
fn jsonb_search_columnar_and_mq_meta_roundtrip() {
    let (_dir, port) = test_port();
    json_put(&port, "users", "u1", &json!({"profile": {"name": "alice"}})).unwrap();
    assert_eq!(
        json_extract_path(&port, "users", "u1", "$.profile.name").unwrap(),
        Some(json!("alice"))
    );
    mq_meta_put(&port, "amqp.ex", b"amq.topic", b"topic").unwrap();
    assert_eq!(
        mq_meta_get(&port, "amqp.ex", b"amq.topic").unwrap(),
        Some(b"topic".to_vec())
    );
    search_put_doc(
        &port,
        "docs",
        &SearchDoc {
            id: "d1".into(),
            source_json: r#"{"t":"hi"}"#.into(),
            vector: Some(vec![1.0, 0.0]),
        },
    )
    .unwrap();
    assert_eq!(search_scan_docs(&port, "docs", 10).unwrap().len(), 1);
    columnar_put_meta(&port, 7, 1, b"seg1").unwrap();
    assert_eq!(
        columnar_list_metas(&port, 7).unwrap(),
        vec![(1, b"seg1".to_vec())]
    );
}
