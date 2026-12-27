//! Kafka RecordBatch v2 encoding & builder helpers (`32-3` split from `record.rs`).

use super::*;

/// broker write path itself.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchRecord<'a> {
    pub timestamp_delta: i64,
    pub key: Option<&'a [u8]>,
    pub value: Option<&'a [u8]>,
    pub headers: Vec<(&'a [u8], Option<&'a [u8]>)>,
}

/// Encode a LEGAL RecordBatch v2: attributes 0 (never compressed), CRC
/// filled over `attributes..end`, ids -1/-1/-1 (no idempotence). An
/// empty `records` list is allowed (clients probe with empty batches).
pub fn build_batch(base_offset: i64, first_timestamp: i64, records: &[BatchRecord<'_>]) -> Vec<u8> {
    build_batch_with_codec(base_offset, first_timestamp, records, 0)
}

/// Encode a RecordBatch v2 with optional pure-Rust compression (`0=none, 1=gzip, 2=snappy, 3=lz4`).
pub fn build_batch_with_codec(
    base_offset: i64,
    first_timestamp: i64,
    records: &[BatchRecord<'_>],
    codec: u8,
) -> Vec<u8> {
    build_idempotent_batch(base_offset, first_timestamp, -1, -1, -1, codec, records)
}

/// Encode a RecordBatch v2 with explicit producer idempotency fields and compression codec.
pub fn build_idempotent_batch(
    base_offset: i64,
    first_timestamp: i64,
    producer_id: i64,
    producer_epoch: i16,
    base_sequence: i32,
    codec: u8,
    records: &[BatchRecord<'_>],
) -> Vec<u8> {
    use crate::kafka::frame::{put_i16, put_i32, put_i64, put_i8, put_varint};
    let est: usize = records
        .iter()
        .map(|r| {
            24 + r.key.map_or(0, <[u8]>::len)
                + r.value.map_or(0, <[u8]>::len)
                + r.headers.len() * 16
        })
        .sum();
    let mut rec_bytes = Vec::with_capacity(est);
    let mut rec = Vec::with_capacity(256);
    for (delta, r) in records.iter().enumerate() {
        rec.clear();
        put_i8(&mut rec, 0); // record attributes
        put_varint(&mut rec, r.timestamp_delta);
        put_varint(&mut rec, delta as i64); // offset_delta
        put_varint_bytes(&mut rec, r.key);
        put_varint_bytes(&mut rec, r.value);
        put_varint(&mut rec, r.headers.len() as i64);
        for (name, val) in &r.headers {
            put_varint(&mut rec, name.len() as i64);
            rec.extend_from_slice(name);
            put_varint_bytes(&mut rec, val.as_deref());
        }
        put_varint(&mut rec_bytes, rec.len() as i64);
        rec_bytes.extend_from_slice(&rec);
    }
    let (eff_codec, payload) = if codec != 0 && !records.is_empty() {
        #[cfg(feature = "kafka-codecs")]
        match crate::kafka::codec::compress_batch(codec, &rec_bytes) {
            Ok(compressed) => (codec, compressed),
            Err(_) => (0, rec_bytes),
        }
        #[cfg(not(feature = "kafka-codecs"))]
        {
            (0, rec_bytes)
        }
    } else {
        (0, rec_bytes)
    };
    let mut body = Vec::with_capacity(40 + payload.len());
    put_i16(&mut body, (eff_codec & 0x7) as i16);
    put_i32(&mut body, records.len().saturating_sub(1) as i32); // last_offset_delta
    put_i64(&mut body, first_timestamp);
    let max_ts = first_timestamp + records.iter().map(|r| r.timestamp_delta).max().unwrap_or(0);
    put_i64(&mut body, max_ts);
    put_i64(&mut body, producer_id);
    put_i16(&mut body, producer_epoch);
    put_i32(&mut body, base_sequence);
    put_i32(&mut body, records.len() as i32);
    body.extend_from_slice(&payload);
    let crc = crc32c(&body);
    let mut out = Vec::with_capacity(12 + 4 + 1 + 4 + body.len());
    put_i64(&mut out, base_offset);
    put_i32(&mut out, (4 + 1 + 4 + body.len()) as i32); // batch_length
    put_i32(&mut out, 0); // partition_leader_epoch
    put_i8(&mut out, 2); // magic
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Append one v2 record into `rec_bytes` using a reusable `scratch` buffer (`15-4`).
pub fn append_v2_record(
    rec_bytes: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    delta: usize,
    ts_delta: i64,
    key: Option<&[u8]>,
    value: Option<&[u8]>,
    headers: &[(Vec<u8>, Option<Vec<u8>>)],
) {
    use crate::kafka::frame::{put_i8, put_varint};
    scratch.clear();
    put_i8(scratch, 0);
    put_varint(scratch, ts_delta);
    put_varint(scratch, delta as i64);
    put_varint_bytes(scratch, key);
    put_varint_bytes(scratch, value);
    put_varint(scratch, headers.len() as i64);
    for (name, val) in headers {
        put_varint(scratch, name.len() as i64);
        scratch.extend_from_slice(name);
        put_varint_bytes(scratch, val.as_deref());
    }
    put_varint(rec_bytes, scratch.len() as i64);
    rec_bytes.extend_from_slice(scratch);
}

/// Wrap pre-encoded v2 record bytes into a complete framed RecordBatch v2 (`15-4`).
pub fn finish_batch_from_records(
    base_offset: i64,
    first_timestamp: i64,
    max_ts: i64,
    count: usize,
    codec: u8,
    rec_bytes: Vec<u8>,
) -> Vec<u8> {
    use crate::kafka::frame::{put_i16, put_i32, put_i64, put_i8};
    let (eff_codec, payload) = if codec != 0 && count > 0 {
        #[cfg(feature = "kafka-codecs")]
        match crate::kafka::codec::compress_batch(codec, &rec_bytes) {
            Ok(compressed) => (codec, compressed),
            Err(_) => (0, rec_bytes),
        }
        #[cfg(not(feature = "kafka-codecs"))]
        {
            (0, rec_bytes)
        }
    } else {
        (0, rec_bytes)
    };
    let mut body = Vec::with_capacity(40 + payload.len());
    put_i16(&mut body, (eff_codec & 0x7) as i16);
    put_i32(&mut body, count.saturating_sub(1) as i32);
    put_i64(&mut body, first_timestamp);
    put_i64(&mut body, max_ts);
    put_i64(&mut body, -1);
    put_i16(&mut body, -1);
    put_i32(&mut body, -1);
    put_i32(&mut body, count as i32);
    body.extend_from_slice(&payload);
    let crc = crc32c(&body);
    let mut out = Vec::with_capacity(12 + 4 + 1 + 4 + body.len());
    put_i64(&mut out, base_offset);
    put_i32(&mut out, (4 + 1 + 4 + body.len()) as i32);
    put_i32(&mut out, 0);
    put_i8(&mut out, 2);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// varint length + bytes / -1 for null (encoder twin of `varint_bytes`).
fn put_varint_bytes(out: &mut Vec<u8>, b: Option<&[u8]>) {
    use crate::kafka::frame::put_varint;
    match b {
        Some(b) => {
            put_varint(out, b.len() as i64);
            out.extend_from_slice(b);
        }
        None => put_varint(out, -1),
    }
}

