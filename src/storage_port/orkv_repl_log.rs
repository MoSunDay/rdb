//! Single-WAL replicated `LogPort` over `CF_MQ_LOG` + `CF_MQ_META` used when
//! `OrkvNativeCluster` replication is attached (`06-2`).
//!
//! Guarantees Kafka and RabbitMQ AMQP 0-9-1 records + offsets replicate over the
//! exact same pipelined WAL stream (`LeaderReplicator` / `FollowerServer`) as
//! KV, SQL, and ES with zero double-WAL and RPO=0 under `SemiSyncQuorumMem`.

use bytes::Bytes;
use orkv::{orkv_get_vec, orkv_scan};
use orkv_lsm::{batch_delete_range, batch_put, new_write_batch};
use serde::{Deserialize, Serialize};

use super::keyspace::CF_MQ_META;
use super::orkv_adapter::{borrow_db, dispatch_cf_batch, map_orkv_err, to_orkv_cf, OrkvHandle};
use super::types::{LogAppendInput, LogBounds, LogRecord, PortError, PortResult};

#[derive(Serialize, Deserialize)]
struct ReplLogEntry {
    ts_ms: i64,
    flags: u32,
    key: Vec<u8>,
    value: Vec<u8>,
    headers: Vec<(String, Vec<u8>)>,
}

fn bounds_meta_key(topic: &str, partition: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(12 + topic.len());
    k.extend_from_slice(b"rlog_wm/");
    k.extend_from_slice(topic.as_bytes());
    k.push(0);
    k.extend_from_slice(&partition.to_be_bytes());
    k
}

fn record_prefix(topic: &str, partition: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(12 + topic.len());
    k.extend_from_slice(b"rlog/");
    k.extend_from_slice(topic.as_bytes());
    k.push(0);
    k.extend_from_slice(&partition.to_be_bytes());
    k.push(b'/');
    k
}

fn record_key(topic: &str, partition: u32, offset: u64) -> Vec<u8> {
    let mut k = record_prefix(topic, partition);
    k.extend_from_slice(&offset.to_be_bytes());
    k
}

fn encode_bounds(b: LogBounds) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&b.earliest_offset.to_be_bytes());
    out[8..16].copy_from_slice(&b.next_offset.to_be_bytes());
    out
}

fn decode_bounds(raw: &[u8]) -> PortResult<LogBounds> {
    let (Some(lo), Some(hi)) = (
        raw.get(0..8).and_then(|s| <[u8; 8]>::try_from(s).ok()),
        raw.get(8..16).and_then(|s| <[u8; 8]>::try_from(s).ok()),
    ) else {
        return Err(PortError::Corruption("corrupt repl log bounds".into()));
    };
    if raw.len() != 16 {
        return Err(PortError::Corruption("corrupt repl log bounds".into()));
    }
    Ok(LogBounds {
        earliest_offset: u64::from_be_bytes(lo),
        next_offset: u64::from_be_bytes(hi),
    })
}

pub fn repl_log_bounds(handle: &OrkvHandle, topic: &str, partition: u32) -> PortResult<LogBounds> {
    let db = borrow_db(handle)?;
    let key = bounds_meta_key(topic, partition);
    match orkv_get_vec(db, to_orkv_cf(CF_MQ_META), &key).map_err(map_orkv_err)? {
        Some(raw) => decode_bounds(&raw),
        None => Ok(LogBounds {
            earliest_offset: 0,
            next_offset: 0,
        }),
    }
}

pub fn repl_log_append(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    entries: &[LogAppendInput],
) -> PortResult<u64> {
    let mut bounds = repl_log_bounds(handle, topic, partition)?;
    if entries.is_empty() {
        return Ok(bounds.next_offset);
    }
    let base = bounds.next_offset;
    let mut wb = new_write_batch();
    let cf_log = to_orkv_cf(CF_MQ_META);
    for (idx, e) in entries.iter().enumerate() {
        let off = base.saturating_add(idx as u64);
        let payload = serde_json::to_vec(&ReplLogEntry {
            ts_ms: e.ts_ms,
            flags: e.flags,
            key: e.key.clone(),
            value: e.value.clone(),
            headers: e.headers.clone(),
        })
        .map_err(|err| PortError::Io(err.to_string()))?;
        batch_put(
            &mut wb,
            cf_log,
            record_key(topic, partition, off),
            Bytes::from(payload),
        );
    }
    bounds.next_offset = base.saturating_add(entries.len() as u64);
    let wm_key = bounds_meta_key(topic, partition);
    batch_put(
        &mut wb,
        to_orkv_cf(CF_MQ_META),
        wm_key.clone(),
        Bytes::copy_from_slice(&encode_bounds(bounds)),
    );
    let _ = dispatch_cf_batch(handle, wb, Some(&wm_key))?;
    Ok(base)
}

pub fn repl_log_fetch(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    start_offset: u64,
    max_records: usize,
) -> PortResult<Vec<LogRecord>> {
    if max_records == 0 {
        return Ok(Vec::new());
    }
    let bounds = repl_log_bounds(handle, topic, partition)?;
    let lo_off = start_offset.max(bounds.earliest_offset);
    if lo_off >= bounds.next_offset {
        return Ok(Vec::new());
    }
    let db = borrow_db(handle)?;
    let start_k = record_key(topic, partition, lo_off);
    let end_k = record_key(topic, partition, bounds.next_offset);
    let rows = orkv_scan(
        db,
        to_orkv_cf(CF_MQ_META),
        Some(&start_k),
        Some(&end_k),
        None,
        false,
        max_records,
    )
    .map_err(map_orkv_err)?;
    let pfx_len = record_prefix(topic, partition).len();
    let mut out = Vec::with_capacity(rows.len());
    for (k, v) in rows {
        let Some(off_bytes) = k
            .get(pfx_len..pfx_len + 8)
            .filter(|_| k.len() == pfx_len + 8)
            .and_then(|s| <[u8; 8]>::try_from(s).ok())
        else {
            continue;
        };
        let offset = u64::from_be_bytes(off_bytes);
        let entry: ReplLogEntry =
            serde_json::from_slice(&v).map_err(|e| PortError::Corruption(e.to_string()))?;
        out.push(LogRecord {
            offset,
            ts_ms: entry.ts_ms,
            flags: entry.flags,
            key: entry.key,
            value: entry.value,
            headers: entry.headers,
        });
    }
    Ok(out)
}

pub fn repl_log_truncate_before(
    handle: &OrkvHandle,
    topic: &str,
    partition: u32,
    before_offset: u64,
) -> PortResult<LogBounds> {
    let mut bounds = repl_log_bounds(handle, topic, partition)?;
    let target = before_offset.min(bounds.next_offset);
    if target <= bounds.earliest_offset {
        return Ok(bounds);
    }
    let mut wb = new_write_batch();
    let lo = record_key(topic, partition, bounds.earliest_offset);
    let hi = record_key(topic, partition, target);
    batch_delete_range(&mut wb, to_orkv_cf(CF_MQ_META), lo, Some(hi));
    bounds.earliest_offset = target;
    let wm_key = bounds_meta_key(topic, partition);
    batch_put(
        &mut wb,
        to_orkv_cf(CF_MQ_META),
        wm_key.clone(),
        Bytes::copy_from_slice(&encode_bounds(bounds)),
    );
    let _ = dispatch_cf_batch(handle, wb, Some(&wm_key))?;
    Ok(bounds)
}
