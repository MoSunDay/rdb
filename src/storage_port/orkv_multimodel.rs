//! Native ORkv multi-model ports (`orkv-log`, `orkv-jsonb`, `orkv-search`,
//! and `orkv-columnar`) wired beneath `StoragePort::Orkv` (06-1).

use std::sync::Arc;

use bytes::Bytes;
use orkv::{
    orkv_get_vec, orkv_htap_aggregate, orkv_hybrid_search_shared, orkv_json_delete, orkv_json_get,
    orkv_json_put, orkv_json_query_eq, orkv_log_append_async, orkv_log_fetch,
    orkv_log_wait_durable, orkv_open_htap_table,
    orkv_open_hybrid_index, orkv_put,
};
use orkv_columnar::{
    htap_ingest_rows, AggQuery, ColValue, GroupAggRow, HtapTable, QueryStats, TableSchema,
};
use orkv_jsonb::JsonPathIndexSpec;
use orkv_log::{log_append_async_range, log_trim_before_offset, log_watermarks, AppendPayload};
use orkv_search::{
    hybrid_add_doc, hybrid_commit, hybrid_delete_doc, FtsQuery, FusionMode, HnswConfig, HybridHit,
    HybridIndex, TokenizerConfig,
};
use serde_json::Value as JsonValue;

use super::keyspace::{log_bounds_key, CF_MQ_META};
use super::orkv_adapter::{
    borrow_db, handle_has_cluster_dispatch, map_orkv_err, to_orkv_cf, OrkvHandle,
};
use super::orkv_repl_log::{
    repl_log_append, repl_log_bounds, repl_log_fetch, repl_log_truncate_before,
};
use super::types::{LogAppendInput, LogBounds, LogRecord, PortError, PortResult};

// ---------------------------------------------------------------------------
// Native LogPort (`orkv-log` zero-compaction Segmented Log + `CF_MQ_META` floor)
// ---------------------------------------------------------------------------

/// Path-safe, injective `orkv-log` stream name for `(topic, partition)`.
fn orkv_stream_name(topic: &str, partition: u32) -> String {
    format!("rdb_{}_p{partition}", hex::encode(topic.as_bytes()))
}

fn encode_headers(headers: &[(String, Vec<u8>)]) -> Bytes {
    if headers.is_empty() {
        return Bytes::new();
    }
    let mut out = Vec::new();
    out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    for (k, v) in headers {
        out.extend_from_slice(&(k.len() as u32).to_be_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&(v.len() as u32).to_be_bytes());
        out.extend_from_slice(v);
    }
    Bytes::from(out)
}

fn decode_headers(raw: &[u8]) -> PortResult<Vec<(String, Vec<u8>)>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let count_arr: [u8; 4] = raw
        .get(0..4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| PortError::Corruption("truncated log headers count".into()))?;
    let count = u32::from_be_bytes(count_arr) as usize;
    let mut pos = 4;
    let mut out = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let klen_arr: [u8; 4] = raw
            .get(pos..pos + 4)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| PortError::Corruption("truncated header key len".into()))?;
        let klen = u32::from_be_bytes(klen_arr) as usize;
        pos += 4;
        if pos + klen + 4 > raw.len() {
            return Err(PortError::Corruption("truncated header key".into()));
        }
        let key = String::from_utf8(raw[pos..pos + klen].to_vec())
            .map_err(|e| PortError::Corruption(e.to_string()))?;
        pos += klen;
        let vlen_arr: [u8; 4] = raw
            .get(pos..pos + 4)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| PortError::Corruption("truncated header val len".into()))?;
        let vlen = u32::from_be_bytes(vlen_arr) as usize;
        pos += 4;
        if pos + vlen > raw.len() {
            return Err(PortError::Corruption("truncated header value".into()));
        }
        let val = raw[pos..pos + vlen].to_vec();
        pos += vlen;
        out.push((key, val));
    }
    Ok(out)
}

fn read_logical_earliest(handle: &OrkvHandle, topic: &str, partition: u32) -> PortResult<u64> {
    let db = borrow_db(handle)?;
    let key = log_bounds_key(topic, partition);
    match orkv_get_vec(db, to_orkv_cf(CF_MQ_META), &key).map_err(map_orkv_err)? {
        Some(raw) => match raw.get(0..8).and_then(|s| s.try_into().ok()) {
            Some(arr) => Ok(u64::from_be_bytes(arr)),
            None => Err(PortError::Corruption("invalid log earliest floor".into())),
        },
        None => Ok(0),
    }
}

fn write_logical_earliest(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    earliest: u64,
) -> PortResult<()> {
    let db = borrow_db(handle)?;
    let key = log_bounds_key(topic, partition);
    orkv_put(db, to_orkv_cf(CF_MQ_META), &key, &earliest.to_be_bytes()).map_err(map_orkv_err)?;
    Ok(())
}

pub fn log_bounds(handle: &OrkvHandle, topic: &str, partition: u32) -> PortResult<LogBounds> {
    if handle_has_cluster_dispatch(handle) {
        return repl_log_bounds(handle, topic, partition);
    }
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    let wm = log_watermarks(&db.log, &stream).map_err(map_orkv_err)?;
    let logical_earliest = read_logical_earliest(handle, topic, partition)?;
    Ok(LogBounds {
        earliest_offset: wm
            .earliest_offset
            .max(logical_earliest)
            .min(wm.log_end_offset),
        next_offset: wm.log_end_offset,
    })
}

pub fn log_append(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    entries: &[LogAppendInput],
) -> PortResult<u64> {
    if handle_has_cluster_dispatch(handle) {
        return repl_log_append(handle, topic, partition, entries);
    }
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    if entries.is_empty() {
        return Ok(log_bounds(handle, topic, partition)?.next_offset);
    }
    let payloads: Vec<AppendPayload> = entries
        .iter()
        .map(|e| AppendPayload {
            ts_ms: e.ts_ms.max(0) as u64,
            flags: (e.flags & 0xff) as u8,
            key: Bytes::copy_from_slice(&e.key),
            value: Bytes::copy_from_slice(&e.value),
            headers: encode_headers(&e.headers),
        })
        .collect();
    super::log_coalesce::log_append_coalesced(db, &stream, 1, payloads)
}

/// Stage a batch into `orkv-log`'s 2 MiB DMA ring without an extra serial
/// `fdatasync` when the primary Lite LSM write has already synced (`15-4`).
/// Falls back to synchronous `repl_log_append` in cluster mode.
/// Zero-copy single-payload `LogPort` append (`17-3`): transfers `Bytes` directly
/// into `orkv-log` with `synced_units == 1` (`0us` internal sleep, strict `fdatasync` `RPO=0`).
pub fn log_append_bytes(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    ts_ms: i64,
    key: Bytes,
    value: Bytes,
) -> PortResult<u64> {
    if handle_has_cluster_dispatch(handle) {
        let input = LogAppendInput {
            ts_ms,
            flags: 0,
            key: key.to_vec(),
            value: value.to_vec(),
            headers: Vec::new(),
        };
        return repl_log_append(handle, topic, partition, &[input]);
    }
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    let payload = AppendPayload {
        ts_ms: ts_ms.max(0) as u64,
        flags: 0,
        key,
        value,
        headers: Bytes::new(),
    };
    super::log_coalesce::log_append_coalesced(db, &stream, 1, vec![payload])
}

/// Zero-copy batch `LogPort` append (`17-3`): appends N pre-built `(ts_ms, key, value)`
/// `Bytes` entries in ONE `orkv_log_append` call (`fdatasync` `RPO=0`, zero extra copy).
pub fn log_append_bytes_batch(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    items: &[(i64, Bytes, Bytes)],
) -> PortResult<u64> {
    if items.is_empty() {
        return Ok(log_bounds(handle, topic, partition)?.next_offset);
    }
    if handle_has_cluster_dispatch(handle) {
        let inputs: Vec<LogAppendInput> = items
            .iter()
            .map(|(ts, k, v)| LogAppendInput {
                ts_ms: *ts,
                flags: 0,
                key: k.to_vec(),
                value: v.to_vec(),
                headers: Vec::new(),
            })
            .collect();
        return repl_log_append(handle, topic, partition, &inputs);
    }
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    let payloads: Vec<AppendPayload> = items
        .iter()
        .map(|(ts, k, v)| AppendPayload {
            ts_ms: (*ts).max(0) as u64,
            flags: 0,
            key: k.clone(),
            value: v.clone(),
            headers: Bytes::new(),
        })
        .collect();
    super::log_coalesce::log_append_coalesced(db, &stream, 1, payloads)
}

/// Non-blocking Stage-A `orkv-log` append returning `(offset, LogDurableTicket)` for
/// zero-mutex `LogStageRing` double-buffered ELR (`17-3`).
pub fn log_append_bytes_async(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    ts_ms: i64,
    key: Bytes,
    value: Bytes,
) -> PortResult<(u64, Option<orkv_log::LogDurableTicket>)> {
    if handle_has_cluster_dispatch(handle) {
        let off = log_append_bytes(handle, topic, partition, ts_ms, key, value)?;
        return Ok((off, None));
    }
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    let payload = AppendPayload {
        ts_ms: ts_ms.max(0) as u64,
        flags: 0,
        key,
        value,
        headers: Bytes::new(),
    };
    let (assigned, ticket) = orkv_log_append_async(db, &stream, 1, &[payload]).map_err(map_orkv_err)?;
    let off = assigned.first().map(|(off, _)| *off).unwrap_or(0);
    Ok((off, Some(ticket)))
}

/// Stage-B `orkv-log` durability barrier (`io_uring WriteFixed + IO_LINK + Fsync`, `RPO=0`).
pub fn log_wait_bytes_durable(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    ticket: orkv_log::LogDurableTicket,
) -> PortResult<()> {
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    orkv_log_wait_durable(db, &stream, ticket).map_err(map_orkv_err)
}

pub fn log_append_staged(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    entries: &[LogAppendInput],
) -> PortResult<u64> {
    if handle_has_cluster_dispatch(handle) {
        return repl_log_append(handle, topic, partition, entries);
    }
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    if entries.is_empty() {
        return Ok(log_bounds(handle, topic, partition)?.next_offset);
    }
    let payloads: Vec<AppendPayload> = entries
        .iter()
        .map(|e| AppendPayload {
            ts_ms: e.ts_ms.max(0) as u64,
            flags: (e.flags & 0xff) as u8,
            key: Bytes::copy_from_slice(&e.key),
            value: Bytes::copy_from_slice(&e.value),
            headers: encode_headers(&e.headers),
        })
        .collect();
    let (range, _ticket) =
        log_append_async_range(&db.log, &stream, 1, &payloads).map_err(map_orkv_err)?;
    Ok(range.first_offset)
}

pub fn log_fetch(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    start_offset: u64,
    max_records: usize,
) -> PortResult<Vec<LogRecord>> {
    if handle_has_cluster_dispatch(handle) {
        return repl_log_fetch(handle, topic, partition, start_offset, max_records);
    }
    if max_records == 0 {
        return Ok(Vec::new());
    }
    let bounds = log_bounds(handle, topic, partition)?;
    let lo_off = start_offset.max(bounds.earliest_offset);
    if lo_off >= bounds.next_offset {
        return Ok(Vec::new());
    }
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    let raw = orkv_log_fetch(db, &stream, lo_off, max_records, 0).map_err(map_orkv_err)?;
    let mut out = Vec::with_capacity(raw.len());
    for rec in raw {
        if rec.offset < bounds.earliest_offset {
            continue;
        }
        out.push(LogRecord {
            offset: rec.offset,
            ts_ms: rec.entry_id.ms as i64,
            flags: rec.flags as u32,
            key: rec.key.to_vec(),
            value: rec.value.to_vec(),
            headers: decode_headers(&rec.headers)?,
        });
    }
    Ok(out)
}

pub fn log_truncate_before(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    before_offset: u64,
) -> PortResult<LogBounds> {
    if handle_has_cluster_dispatch(handle) {
        return repl_log_truncate_before(handle, topic, partition, before_offset);
    }
    let mut bounds = log_bounds(handle, topic, partition)?;
    let target = before_offset.min(bounds.next_offset);
    if target <= bounds.earliest_offset {
        return Ok(bounds);
    }
    write_logical_earliest(handle, topic, partition, target)?;
    let db = borrow_db(handle)?;
    let stream = orkv_stream_name(topic, partition);
    let _ = log_trim_before_offset(&db.log, &stream, target).map_err(map_orkv_err)?;
    bounds.earliest_offset = target;
    Ok(bounds)
}

// ---------------------------------------------------------------------------
// Native JsonbPort (`orkv-jsonb` ORJB02/ORJB03 + `CF_JSON_IDX` secondary indexes)
// ---------------------------------------------------------------------------

pub fn json_put(
    handle: &OrkvHandle,
    collection: &str,
    doc_id: &str,
    doc: &JsonValue,
) -> PortResult<()> {
    let db = borrow_db(handle)?;
    orkv_json_put(db, collection, doc_id, doc, &[]).map_err(map_orkv_err)
}

pub fn json_put_indexed(
    handle: &OrkvHandle,
    collection: &str,
    doc_id: &str,
    doc: &JsonValue,
    specs: &[JsonPathIndexSpec],
) -> PortResult<()> {
    let db = borrow_db(handle)?;
    orkv_json_put(db, collection, doc_id, doc, specs).map_err(map_orkv_err)
}

pub fn json_get(
    handle: &OrkvHandle,
    collection: &str,
    doc_id: &str,
) -> PortResult<Option<JsonValue>> {
    let db = borrow_db(handle)?;
    orkv_json_get(db, collection, doc_id, "$").map_err(map_orkv_err)
}

pub fn json_delete(handle: &OrkvHandle, collection: &str, doc_id: &str) -> PortResult<()> {
    let db = borrow_db(handle)?;
    let _ = orkv_json_delete(db, collection, doc_id, &[]).map_err(map_orkv_err)?;
    Ok(())
}

pub fn json_extract_path(
    handle: &OrkvHandle,
    collection: &str,
    doc_id: &str,
    path: &str,
) -> PortResult<Option<JsonValue>> {
    let db = borrow_db(handle)?;
    orkv_json_get(db, collection, doc_id, path).map_err(map_orkv_err)
}

pub fn json_query_eq(
    handle: &OrkvHandle,
    spec: &JsonPathIndexSpec,
    target: &JsonValue,
    limit: usize,
) -> PortResult<Vec<String>> {
    let db = borrow_db(handle)?;
    orkv_json_query_eq(db, &spec.collection, &spec.name, target, limit).map_err(map_orkv_err)
}

// ---------------------------------------------------------------------------
// Native SearchPort (`orkv-search`: Block-Max WAND BM25 + AVX2 HNSW + RRF)
// ---------------------------------------------------------------------------

pub fn open_hybrid_index(
    handle: &OrkvHandle,
    name: &str,
    tok_cfg: TokenizerConfig,
    hnsw_cfg: HnswConfig,
) -> PortResult<Arc<parking_lot::RwLock<HybridIndex>>> {
    let db = borrow_db(handle)?;
    orkv_open_hybrid_index(db, name, tok_cfg, hnsw_cfg).map_err(map_orkv_err)
}

pub fn hybrid_upsert_doc(
    idx: &parking_lot::RwLock<HybridIndex>,
    doc_id: u32,
    text: &str,
    numeric_fields: &[(&str, f64)],
    vec: &[f32],
) -> PortResult<()> {
    let mut w = idx.write();
    hybrid_add_doc(&mut w, doc_id, text, numeric_fields, vec).map_err(map_orkv_err)?;
    hybrid_commit(&mut w);
    Ok(())
}

pub fn hybrid_remove_doc(idx: &parking_lot::RwLock<HybridIndex>, doc_id: u32) {
    let mut w = idx.write();
    hybrid_delete_doc(&mut w, doc_id);
    hybrid_commit(&mut w);
}

#[allow(clippy::too_many_arguments)]
pub fn hybrid_query(
    handle: &OrkvHandle,
    idx: &parking_lot::RwLock<HybridIndex>,
    query_text: &str,
    query_vec: &[f32],
    metadata_filter: Option<&FtsQuery>,
    top_k: usize,
    fusion: FusionMode,
) -> PortResult<Vec<HybridHit>> {
    let db = borrow_db(handle)?;
    orkv_hybrid_search_shared(
        db,
        idx,
        query_text,
        query_vec,
        metadata_filter,
        top_k,
        fusion,
    )
    .map_err(map_orkv_err)
}

// ---------------------------------------------------------------------------
// Native ColumnarPort (`orkv-columnar`: StarRocks-style HTAP + AVX2 GROUP BY)
// ---------------------------------------------------------------------------

pub fn open_htap_table(
    handle: &OrkvHandle,
    name: &str,
    schema: TableSchema,
) -> PortResult<Arc<HtapTable>> {
    let db = borrow_db(handle)?;
    orkv_open_htap_table(db, name, schema).map_err(map_orkv_err)
}

pub fn ingest_htap_rows(table: &HtapTable, rows: &[Vec<ColValue>]) -> PortResult<u64> {
    htap_ingest_rows(table, rows).map_err(map_orkv_err)
}

pub fn aggregate_htap(
    handle: &OrkvHandle,
    table: &HtapTable,
    query: &AggQuery,
) -> PortResult<(Vec<GroupAggRow>, QueryStats)> {
    let db = borrow_db(handle)?;
    orkv_htap_aggregate(db, table, query).map_err(map_orkv_err)
}
