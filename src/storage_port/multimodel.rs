//! Multi-model ports aligned with `orkv-log`, `orkv-jsonb`, `orkv-search`, and
//! `orkv-columnar` (02-2 -> 06-1 ORkv native dispatch).

use serde_json::Value as JsonValue;

#[cfg(feature = "backend-rocksdb")]
use super::keyspace::{
    log_bounds_key, log_entry_key, log_partition_prefix, parse_log_offset, CF_JSON_IDX,
    NAMESPACE_JSON,
};
use super::keyspace::{
    CF_MQ_META, CF_SYS, NAMESPACE_COLUMNAR, NAMESPACE_MQ_META, NAMESPACE_SEARCH,
};
#[cfg(feature = "backend-rocksdb")]
use super::types::{batch_delete_range, batch_put, new_batch};
use super::types::{LogAppendInput, LogBounds, LogRecord, PortError, PortResult, SearchDoc};
use super::{kv_delete, kv_get, kv_put, kv_scan_prefix, StoragePort};
#[cfg(feature = "backend-rocksdb")]
use super::{kv_scan_range, kv_write_batch};

// ---------------------------------------------------------------------------
// Log Port (unified segmented log for Kafka, RabbitMQ AMQP, and Redis Streams)
// ---------------------------------------------------------------------------

/// Read current `[earliest_offset, next_offset)` monotonic physical bounds.
pub fn log_bounds(port: &StoragePort, topic: &str, partition: u32) -> PortResult<LogBounds> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_multimodel::log_bounds(h, topic, partition),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let key = log_bounds_key(topic, partition);
            match kv_get(port, CF_MQ_META, &key)? {
                Some(raw) if raw.len() == 16 => match (
                    raw.get(0..8).and_then(|s| <[u8; 8]>::try_from(s).ok()),
                    raw.get(8..16).and_then(|s| <[u8; 8]>::try_from(s).ok()),
                ) {
                    (Some(lo), Some(hi)) => Ok(LogBounds {
                        earliest_offset: u64::from_be_bytes(lo),
                        next_offset: u64::from_be_bytes(hi),
                    }),
                    _ => Err(PortError::Corruption("invalid log bounds payload".into())),
                },
                Some(_) => Err(PortError::Corruption("invalid log bounds payload".into())),
                None => Ok(LogBounds::default()),
            }
        }
    }
}

#[cfg(feature = "backend-rocksdb")]
fn encode_bounds(b: LogBounds) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&b.earliest_offset.to_be_bytes());
    out.extend_from_slice(&b.next_offset.to_be_bytes());
    out
}

/// Append a batch of records assigning strict monotonic physical offsets.
pub fn log_append(
    port: &StoragePort,
    topic: &str,
    partition: u32,
    entries: &[LogAppendInput],
) -> PortResult<u64> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_multimodel::log_append(h, topic, partition, entries),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let mut bounds = log_bounds(port, topic, partition)?;
            let base = bounds.next_offset;
            if entries.is_empty() {
                return Ok(base);
            }
            let mut wb = new_batch();
            for (i, input) in entries.iter().enumerate() {
                let offset = base + i as u64;
                let rec = LogRecord {
                    offset,
                    ts_ms: input.ts_ms,
                    flags: input.flags,
                    key: input.key.clone(),
                    value: input.value.clone(),
                    headers: input.headers.clone(),
                };
                let bytes = serde_json::to_vec(&rec).map_err(|e| PortError::Io(e.to_string()))?;
                batch_put(
                    &mut wb,
                    CF_MQ_META,
                    log_entry_key(topic, partition, offset),
                    bytes,
                );
            }
            bounds.next_offset = base + entries.len() as u64;
            batch_put(
                &mut wb,
                CF_MQ_META,
                log_bounds_key(topic, partition),
                encode_bounds(bounds),
            );
            kv_write_batch(port, wb)?;
            Ok(base)
        }
    }
}

/// Stage a batch onto `LogPort` without a redundant second `fdatasync` when
/// standalone primary storage already durably committed (`15-4`).
/// Zero-copy single-payload `LogPort` append (`17-3`, strict `fdatasync` `RPO=0`).
pub fn log_append_bytes(
    port: &StoragePort,
    topic: &str,
    partition: u32,
    ts_ms: i64,
    key: bytes::Bytes,
    value: bytes::Bytes,
) -> PortResult<u64> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => {
            super::orkv_multimodel::log_append_bytes(h, topic, partition, ts_ms, key, value)
        }
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let input = LogAppendInput {
                ts_ms,
                flags: 0,
                key: key.to_vec(),
                value: value.to_vec(),
                headers: Vec::new(),
            };
            log_append(port, topic, partition, &[input])
        }
    }
}

pub fn log_append_staged(
    port: &StoragePort,
    topic: &str,
    partition: u32,
    entries: &[LogAppendInput],
) -> PortResult<u64> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_multimodel::log_append_staged(h, topic, partition, entries),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => log_append(port, topic, partition, entries),
    }
}

/// Fetch up to `max_records` starting at monotonic `start_offset`.
pub fn log_fetch(
    port: &StoragePort,
    topic: &str,
    partition: u32,
    start_offset: u64,
    max_records: usize,
) -> PortResult<Vec<LogRecord>> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => {
            super::orkv_multimodel::log_fetch(h, topic, partition, start_offset, max_records)
        }
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let bounds = log_bounds(port, topic, partition)?;
            let lo_off = start_offset.max(bounds.earliest_offset);
            if lo_off >= bounds.next_offset || max_records == 0 {
                return Ok(Vec::new());
            }
            let pfx = log_partition_prefix(topic, partition);
            let lo = log_entry_key(topic, partition, lo_off);
            let hi = log_entry_key(topic, partition, bounds.next_offset);
            let raw = kv_scan_range(port, CF_MQ_META, &lo, &hi, max_records)?;
            let mut out = Vec::with_capacity(raw.len());
            for (k, v) in raw {
                if parse_log_offset(&pfx, &k).is_some() {
                    let rec: LogRecord = serde_json::from_slice(&v)
                        .map_err(|e| PortError::Corruption(e.to_string()))?;
                    out.push(rec);
                }
            }
            Ok(out)
        }
    }
}

/// Advance the partition's low-watermark to `before_offset` (`DeleteRecords`)
/// without ever renumbering surviving records' physical offsets.
pub fn log_truncate_before(
    port: &StoragePort,
    topic: &str,
    partition: u32,
    before_offset: u64,
) -> PortResult<LogBounds> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => {
            super::orkv_multimodel::log_truncate_before(h, topic, partition, before_offset)
        }
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let mut bounds = log_bounds(port, topic, partition)?;
            let target = before_offset.min(bounds.next_offset);
            if target <= bounds.earliest_offset {
                return Ok(bounds);
            }
            let lo = log_entry_key(topic, partition, bounds.earliest_offset);
            let hi = log_entry_key(topic, partition, target);
            bounds.earliest_offset = target;
            let mut wb = new_batch();
            batch_delete_range(&mut wb, CF_MQ_META, lo, hi);
            batch_put(
                &mut wb,
                CF_MQ_META,
                log_bounds_key(topic, partition),
                encode_bounds(bounds),
            );
            kv_write_batch(port, wb)?;
            Ok(bounds)
        }
    }
}

fn mq_meta_scoped(namespace: &str, key: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(2 + namespace.len() + key.len());
    k.push(NAMESPACE_MQ_META);
    k.extend_from_slice(namespace.as_bytes());
    k.push(b':');
    k.extend_from_slice(key);
    k
}

pub fn mq_meta_put(port: &StoragePort, ns: &str, key: &[u8], val: &[u8]) -> PortResult<()> {
    kv_put(port, CF_MQ_META, &mq_meta_scoped(ns, key), val)
}

pub fn mq_meta_get(port: &StoragePort, ns: &str, key: &[u8]) -> PortResult<Option<Vec<u8>>> {
    kv_get(port, CF_MQ_META, &mq_meta_scoped(ns, key))
}

pub fn mq_meta_delete(port: &StoragePort, ns: &str, key: &[u8]) -> PortResult<()> {
    kv_delete(port, CF_MQ_META, &mq_meta_scoped(ns, key))
}

pub fn mq_meta_scan(port: &StoragePort, ns: &str) -> PortResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let pfx = mq_meta_scoped(ns, b"");
    let rows = kv_scan_prefix(port, CF_MQ_META, &pfx, 0)?;
    Ok(rows
        .into_iter()
        .map(|(k, v)| (k[pfx.len()..].to_vec(), v))
        .collect())
}

// ---------------------------------------------------------------------------
// Jsonb Port (`orkv-jsonb` ORJB02/ORJB03 natively under `StoragePort::Orkv`)
// ---------------------------------------------------------------------------

#[cfg(feature = "backend-rocksdb")]
fn json_doc_key(collection: &str, doc_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(3 + collection.len() + doc_id.len());
    k.push(NAMESPACE_JSON);
    k.extend_from_slice(collection.as_bytes());
    k.push(0x00);
    k.extend_from_slice(doc_id.as_bytes());
    k
}

pub fn json_put(
    port: &StoragePort,
    collection: &str,
    doc_id: &str,
    doc: &JsonValue,
) -> PortResult<()> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_multimodel::json_put(h, collection, doc_id, doc),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let bytes =
                serde_json::to_vec(doc).map_err(|e| PortError::InvalidArgument(e.to_string()))?;
            kv_put(port, CF_JSON_IDX, &json_doc_key(collection, doc_id), &bytes)
        }
    }
}

pub fn json_get(
    port: &StoragePort,
    collection: &str,
    doc_id: &str,
) -> PortResult<Option<JsonValue>> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_multimodel::json_get(h, collection, doc_id),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            match kv_get(port, CF_JSON_IDX, &json_doc_key(collection, doc_id))? {
                Some(raw) => serde_json::from_slice(&raw)
                    .map(Some)
                    .map_err(|e| PortError::Corruption(e.to_string())),
                None => Ok(None),
            }
        }
    }
}

pub fn json_delete(port: &StoragePort, collection: &str, doc_id: &str) -> PortResult<()> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_multimodel::json_delete(h, collection, doc_id),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            kv_delete(port, CF_JSON_IDX, &json_doc_key(collection, doc_id))
        }
    }
}

/// Extract a JSONPath (`$.a.b`) from a stored JSONB document.
pub fn json_extract_path(
    port: &StoragePort,
    collection: &str,
    doc_id: &str,
    path: &str,
) -> PortResult<Option<JsonValue>> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => {
            super::orkv_multimodel::json_extract_path(h, collection, doc_id, path)
        }
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let Some(doc) = json_get(port, collection, doc_id)? else {
                return Ok(None);
            };
            let trimmed = path.strip_prefix('$').unwrap_or(path);
            let trimmed = trimmed.strip_prefix('.').unwrap_or(trimmed);
            if trimmed.is_empty() {
                return Ok(Some(doc));
            }
            let mut cur = &doc;
            for seg in trimmed.split('.') {
                match cur {
                    JsonValue::Object(map) => match map.get(seg) {
                        Some(v) => cur = v,
                        None => return Ok(None),
                    },
                    _ => return Ok(None),
                }
            }
            Ok(Some(cur.clone()))
        }
    }
}

// ---------------------------------------------------------------------------
// Search Port & Columnar Port (envelope catalog + native ORkv sub-engines)
// ---------------------------------------------------------------------------

fn search_doc_key(index: &str, doc_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(3 + index.len() + doc_id.len());
    k.push(NAMESPACE_SEARCH);
    k.extend_from_slice(index.as_bytes());
    k.push(0x00);
    k.extend_from_slice(doc_id.as_bytes());
    k
}

pub fn search_put_doc(port: &StoragePort, index: &str, doc: &SearchDoc) -> PortResult<()> {
    let raw = serde_json::to_vec(doc).map_err(|e| PortError::Io(e.to_string()))?;
    kv_put(port, CF_SYS, &search_doc_key(index, &doc.id), &raw)
}

pub fn search_get_doc(
    port: &StoragePort,
    index: &str,
    doc_id: &str,
) -> PortResult<Option<SearchDoc>> {
    match kv_get(port, CF_SYS, &search_doc_key(index, doc_id))? {
        Some(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| PortError::Corruption(e.to_string())),
        None => Ok(None),
    }
}

pub fn search_delete_doc(port: &StoragePort, index: &str, doc_id: &str) -> PortResult<()> {
    kv_delete(port, CF_SYS, &search_doc_key(index, doc_id))
}

pub fn search_scan_docs(
    port: &StoragePort,
    index: &str,
    limit: usize,
) -> PortResult<Vec<SearchDoc>> {
    let pfx = search_doc_key(index, "");
    let raw = kv_scan_prefix(port, CF_SYS, &pfx, limit)?;
    raw.into_iter()
        .map(|(_, v)| serde_json::from_slice(&v).map_err(|e| PortError::Corruption(e.to_string())))
        .collect()
}

fn columnar_meta_key(table_id: u32, segment_id: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(13);
    k.push(NAMESPACE_COLUMNAR);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&segment_id.to_be_bytes());
    k
}

pub fn columnar_put_meta(
    port: &StoragePort,
    table_id: u32,
    segment_id: u64,
    payload: &[u8],
) -> PortResult<()> {
    kv_put(
        port,
        CF_SYS,
        &columnar_meta_key(table_id, segment_id),
        payload,
    )
}

pub fn columnar_list_metas(port: &StoragePort, table_id: u32) -> PortResult<Vec<(u64, Vec<u8>)>> {
    let mut pfx = Vec::with_capacity(5);
    pfx.push(NAMESPACE_COLUMNAR);
    pfx.extend_from_slice(&table_id.to_be_bytes());
    let rows = kv_scan_prefix(port, CF_SYS, &pfx, 0)?;
    let mut out = Vec::with_capacity(rows.len());
    for (k, v) in rows {
        if let Some(bytes) = k
            .get(5..13)
            .filter(|_| k.len() == 13)
            .and_then(|s| <[u8; 8]>::try_from(s).ok())
        {
            out.push((u64::from_be_bytes(bytes), v));
        }
    }
    Ok(out)
}

pub fn columnar_delete_meta(port: &StoragePort, table_id: u32, segment_id: u64) -> PortResult<()> {
    kv_delete(port, CF_SYS, &columnar_meta_key(table_id, segment_id))
}
