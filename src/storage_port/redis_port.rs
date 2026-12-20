//! Redis multi-model alignment helpers over `StoragePort` (04-1).
//!
//! Bridges `JSON.*`, `FT.*`, `Streams` (Lite), and `VSIM` onto the stable,
//! slot-free `StoragePort` contract (`JsonbPort`, `SearchPort`, `LogPort`,
//! `CF_KV` under `KV_SLOT_FREE_PREFIX`) ready for Stage 2 (`06-1`) ORkv cutover
//! without any protocol-layer rewrites.

use std::sync::Arc;

use serde_json::Value as JsonValue;

use super::keyspace::{KeyspaceLayout, KV_SLOT_FREE_PREFIX};
use super::multimodel::{
    json_delete, json_extract_path, json_get, json_put, log_append, log_bounds, log_fetch,
    search_delete_doc, search_get_doc, search_put_doc, search_scan_docs,
};
use super::types::{LogAppendInput, LogBounds, LogRecord, PortResult, SearchDoc};
use super::{from_legacy_store, StoragePort};
use crate::state::Shared;

/// Construct a `StoragePort` view over the active `Shared` store.
pub fn port_of(shared: &Shared) -> StoragePort {
    from_legacy_store(Arc::clone(&shared.store))
}

/// Canonical physical prefix for any Redis KV / JSON / FT / VectorSet key
/// under `layout` (slot-free `kv/` in `OrderedNative`, CRC16 `<slot>/` in
/// `LegacySlotted`).
pub fn key_prefix_for(layout: KeyspaceLayout, key: &[u8]) -> Vec<u8> {
    if layout.is_ordered_native() {
        KV_SLOT_FREE_PREFIX.to_vec()
    } else {
        crate::hash::slot_with_prefix(crate::hash::hash_tag(key)).1
    }
}

/// Persist a JSON document through `StoragePort::JsonbPort` (`CF_JSON_IDX`).
pub fn json_port_put(
    shared: &Shared,
    collection: &str,
    doc_id: &str,
    doc: &JsonValue,
) -> PortResult<()> {
    let port = port_of(shared);
    json_put(&port, collection, doc_id, doc)
}

/// Read a JSON document through `StoragePort::JsonbPort`.
pub fn json_port_get(
    shared: &Shared,
    collection: &str,
    doc_id: &str,
) -> PortResult<Option<JsonValue>> {
    let port = port_of(shared);
    json_get(&port, collection, doc_id)
}

/// Extract a JSON path (`$.a.b`) through `StoragePort::JsonbPort`.
pub fn json_port_extract(
    shared: &Shared,
    collection: &str,
    doc_id: &str,
    path: &str,
) -> PortResult<Option<JsonValue>> {
    let port = port_of(shared);
    json_extract_path(&port, collection, doc_id, path)
}

/// Delete a JSON document through `StoragePort::JsonbPort`.
pub fn json_port_delete(shared: &Shared, collection: &str, doc_id: &str) -> PortResult<()> {
    let port = port_of(shared);
    json_delete(&port, collection, doc_id)
}

/// Upsert a search document through `StoragePort::SearchPort`.
pub fn search_port_put(shared: &Shared, index: &str, doc: &SearchDoc) -> PortResult<()> {
    let port = port_of(shared);
    search_put_doc(&port, index, doc)
}

/// Get a search document through `StoragePort::SearchPort`.
pub fn search_port_get(
    shared: &Shared,
    index: &str,
    doc_id: &str,
) -> PortResult<Option<SearchDoc>> {
    let port = port_of(shared);
    search_get_doc(&port, index, doc_id)
}

/// Scan documents in a search index through `StoragePort::SearchPort`.
pub fn search_port_scan(shared: &Shared, index: &str, limit: usize) -> PortResult<Vec<SearchDoc>> {
    let port = port_of(shared);
    search_scan_docs(&port, index, limit)
}

/// Delete a search document through `StoragePort::SearchPort`.
pub fn search_port_delete(shared: &Shared, index: &str, doc_id: &str) -> PortResult<()> {
    let port = port_of(shared);
    search_delete_doc(&port, index, doc_id)
}

/// Append records into `StoragePort::LogPort` (`CF_MQ_META`) for stream / MQ parity.
pub fn log_port_append(
    shared: &Shared,
    topic: &str,
    partition: u32,
    entries: &[LogAppendInput],
) -> PortResult<u64> {
    let port = port_of(shared);
    log_append(&port, topic, partition, entries)
}

/// Fetch monotonic records from `StoragePort::LogPort`.
pub fn log_port_fetch(
    shared: &Shared,
    topic: &str,
    partition: u32,
    start_offset: u64,
    max_records: usize,
) -> PortResult<Vec<LogRecord>> {
    let port = port_of(shared);
    log_fetch(&port, topic, partition, start_offset, max_records)
}

/// Query `[earliest_offset, next_offset)` bounds on `StoragePort::LogPort`.
pub fn log_port_bounds(shared: &Shared, topic: &str, partition: u32) -> PortResult<LogBounds> {
    let port = port_of(shared);
    log_bounds(&port, topic, partition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conf::Config;
    use crate::state::testutil;

    #[test]
    fn redis_port_bridges_json_search_and_log_slot_free() {
        let _g = crate::command::string::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let conf = Config {
            keyspace_layout: KeyspaceLayout::OrderedNative,
            ..testutil::test_config()
        };
        let sh = testutil::shared_with(conf);

        assert_eq!(
            key_prefix_for(KeyspaceLayout::OrderedNative, b"any_key"),
            KV_SLOT_FREE_PREFIX
        );
        let doc = serde_json::json!({"user": {"name": "alice"}, "score": 99});
        json_port_put(&sh, "redis_json", "doc:1", &doc).unwrap();
        assert_eq!(
            json_port_get(&sh, "redis_json", "doc:1").unwrap(),
            Some(doc)
        );
        assert_eq!(
            json_port_extract(&sh, "redis_json", "doc:1", "$.user.name").unwrap(),
            Some(serde_json::json!("alice"))
        );
        json_port_delete(&sh, "redis_json", "doc:1").unwrap();
        assert_eq!(json_port_get(&sh, "redis_json", "doc:1").unwrap(), None);

        let sdoc = SearchDoc {
            id: "d1".into(),
            source_json: serde_json::json!({"title": "redis resp3 slot free"}).to_string(),
            vector: None,
        };
        search_port_put(&sh, "idx_docs", &sdoc).unwrap();
        assert_eq!(
            search_port_get(&sh, "idx_docs", "d1").unwrap(),
            Some(sdoc.clone())
        );
        assert_eq!(search_port_scan(&sh, "idx_docs", 10).unwrap().len(), 1);
        search_port_delete(&sh, "idx_docs", "d1").unwrap();
        assert!(search_port_scan(&sh, "idx_docs", 10).unwrap().is_empty());

        let base = log_port_append(
            &sh,
            "events",
            0,
            &[LogAppendInput {
                ts_ms: 1700000000000,
                flags: 0,
                key: b"k1".to_vec(),
                value: b"v1".to_vec(),
                headers: vec![],
            }],
        )
        .unwrap();
        assert_eq!(base, 0);
        assert_eq!(log_port_bounds(&sh, "events", 0).unwrap().next_offset, 1);
        let recs = log_port_fetch(&sh, "events", 0, 0, 10).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].value, b"v1");
    }
}
