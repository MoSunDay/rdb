//! RecordBatch v2 decoding + CRC32C (Castagnoli) -- the Kafka message
//! envelope. P0 decodes and CRC-verifies (unit-tested against a
//! hand-built batch); the produce/fetch wire-up lands in P1/P2.
//!
//! Batch layout (v2, big-endian):
//! baseOffset i64 | batchLength i32 (bytes after this field) |
//! partitionLeaderEpoch i32 | magic i8 (== 2) | crc u32 (Castagnoli over
//! everything from `attributes` to the batch end) | attributes i16 |
//! lastOffsetDelta i32 | firstTimestamp i64 | maxTimestamp i64 |
//! producerId i64 | producerEpoch i16 | baseSequence i32 | records i32
//! then varint-length-prefixed records (key/value/headers as varints).

/// Reflected Castagnoli polynomial (CRC-32C).
#[path = "record_build.rs"]
mod record_build;
pub use self::record_build::*;

const CRC32C_POLY: u32 = 0x82F6_3B78;

const fn build_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC32C_POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC32C_TABLE: [u32; 256] = build_table();

/// CRC-32C (iSCSI) of `data`; uses hardware SSE4.2 on x86_64 with table fallback.
/// Incremental Castagnoli CRC32C update (pass `0xFFFF_FFFF` initially, invert `!crc` at end).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_update_sse42(seed: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    if data.len() >= 1536 {
        let blk = (data.len() / 3) & !7usize;
        let (s0, rest) = data.split_at(blk);
        let (s1, rest) = rest.split_at(blk);
        let (s2, tail) = rest.split_at(blk);
        let (c0s, _) = s0.as_chunks::<8>();
        let (c1s, _) = s1.as_chunks::<8>();
        let (c2s, _) = s2.as_chunks::<8>();
        let (mut h0, mut h1, mut h2) = (u64::from(seed), 0xFFFF_FFFFu64, 0xFFFF_FFFFu64);
        for ((&a, &b), &c) in c0s.iter().zip(c1s.iter()).zip(c2s.iter()) {
            h0 = _mm_crc32_u64(h0, u64::from_le_bytes(a));
            h1 = _mm_crc32_u64(h1, u64::from_le_bytes(b));
            h2 = _mm_crc32_u64(h2, u64::from_le_bytes(c));
        }
        let c01 = crate::extent::types::extent_crc32c_combine(!(h0 as u32), !(h1 as u32), blk);
        let mut combined = u64::from(!crate::extent::types::extent_crc32c_combine(c01, !(h2 as u32), blk));
        let (tchunks, trem) = tail.as_chunks::<8>();
        for c in tchunks { combined = _mm_crc32_u64(combined, u64::from_le_bytes(*c)); }
        let mut crc32 = combined as u32;
        for &b in trem { crc32 = _mm_crc32_u8(crc32, b); }
        return crc32;
    }
    let mut crc = u64::from(seed);
    let (chunks, rem) = data.as_chunks::<8>();
    for c in chunks { crc = _mm_crc32_u64(crc, u64::from_le_bytes(*c)); }
    let mut c32 = crc as u32;
    for &b in rem { c32 = _mm_crc32_u8(c32, b); }
    c32
}

pub fn crc32c_update(seed: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("sse4.2") {
            return unsafe { crc32c_update_sse42(seed, data) };
        }
    }
    let mut crc = seed;
    for &b in data {
        crc = CRC32C_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

pub fn crc32c(data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("sse4.2") {
            // SAFETY: runtime feature check guarantees SSE4.2 support.
            return !unsafe { crc32c_update_sse42(0xFFFF_FFFF, data) };
        }
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = CRC32C_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Compression codec from the batch attributes bits 0-2 (P0: none only).
pub fn compression_of(attributes: i16) -> u8 {
    (attributes & 0x7) as u8
}

/// One decoded record (varint deltas already resolved to their values).
/// Header names stay RAW WIRE BYTES: the protocol calls them UTF-8
/// strings but never enforces it, so no transcoding happens and even a
/// non-UTF-8 name round-trips byte-exact (bytes are never lost).
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub timestamp_delta: i64,
    pub offset_delta: i32,
    pub key: Option<Vec<u8>>,
    pub value: Option<Vec<u8>>,
    pub headers: RecordHeaders,
}

/// Record headers as (raw name bytes, optional value bytes); the name
/// is never transcoded (see [`Record`]).
pub type RecordHeaders = Vec<(Vec<u8>, Option<Vec<u8>>)>;

/// One decoded RecordBatch v2 (CRC verified on parse).
#[derive(Debug, Clone, PartialEq)]
pub struct RecordBatch {
    pub base_offset: i64,
    pub partition_leader_epoch: i32,
    pub attributes: i16,
    pub last_offset_delta: i32,
    pub first_timestamp: i64,
    pub max_timestamp: i64,
    pub producer_id: i64,
    pub producer_epoch: i16,
    pub base_sequence: i32,
    pub records: Vec<Record>,
}

/// Parse + CRC-verify one RecordBatch v2. `Err` text is log-facing.
pub fn parse_batch(buf: &[u8]) -> Result<RecordBatch, String> {
    let mut r = crate::kafka::frame::Reader::new(buf);
    let base_offset = r.i64().ok_or("truncated base_offset")?;
    let batch_length = r.i32().ok_or("truncated batch_length")?;
    if batch_length < 0 {
        return Err(format!("negative batch_length {batch_length}"));
    }
    // batchLength covers everything after itself: header 21B total.
    let total = batch_length as usize + 12;
    if buf.len() < total {
        return Err(format!("truncated batch: {}/{} bytes", buf.len(), total));
    }
    let partition_leader_epoch = r.i32().ok_or("truncated leader epoch")?;
    let magic = r.i8().ok_or("truncated magic")?;
    if magic != 2 {
        return Err(format!("unsupported magic {magic} (v2 only)"));
    }
    let crc = r.u32().ok_or("truncated crc")?;
    let crc_start = r.pos();
    let computed = crc32c(&buf[crc_start..total]);
    if computed != crc {
        return Err(format!(
            "crc mismatch: stored {crc:08x} computed {computed:08x}"
        ));
    }
    let attributes = r.i16().ok_or("truncated attributes")?;
    let last_offset_delta = r.i32().ok_or("truncated last_offset_delta")?;
    let first_timestamp = r.i64().ok_or("truncated first_timestamp")?;
    let max_timestamp = r.i64().ok_or("truncated max_timestamp")?;
    let producer_id = r.i64().ok_or("truncated producer_id")?;
    let producer_epoch = r.i16().ok_or("truncated producer_epoch")?;
    let base_sequence = r.i32().ok_or("truncated base_sequence")?;
    let count = r.i32().ok_or("truncated record count")?;
    if count < 0 {
        return Err(format!("negative record count {count}"));
    }
    let kind = compression_of(attributes);
    if kind != 0 {
        // Kafka v2 wraps ONLY the records area (bytes after this 61-byte
        // header) -- never the header itself. Inner record deltas stay
        // relative to the outer base_offset/first_timestamp (the Lite
        // write path drops timestamps anyway: arrival-clock entry ids).
        #[cfg(feature = "kafka-codecs")]
        {
            let records = crate::kafka::codec::decompress_records(
                kind,
                &buf[r.pos()..total],
                count as usize,
            )?;
            return Ok(RecordBatch {
                base_offset,
                partition_leader_epoch,
                attributes,
                last_offset_delta,
                first_timestamp,
                max_timestamp,
                producer_id,
                producer_epoch,
                base_sequence,
                records,
            });
        }
        #[cfg(not(feature = "kafka-codecs"))]
        {
            return Err(format!(
                "compressed batches unsupported (attributes {attributes})"
            ));
        }
    }
    let mut records = Vec::new();
    for _ in 0..count {
        records.push(parse_record(&mut r)?);
    }
    Ok(RecordBatch {
        base_offset,
        partition_leader_epoch,
        attributes,
        last_offset_delta,
        first_timestamp,
        max_timestamp,
        producer_id,
        producer_epoch,
        base_sequence,
        records,
    })
}

/// Varint fields: length, attributes i8, timestampDelta, offsetDelta,
/// nullable key, nullable value, headers. `pub(crate)`: the compressed
/// batch path (kafka-codecs feature) reuses this parser over the
/// decompressed headerless records run.
pub(crate) fn parse_record(r: &mut crate::kafka::frame::Reader<'_>) -> Result<Record, String> {
    let _length = r.varint().ok_or("truncated record length")?;
    let _attributes = r.i8().ok_or("truncated record attributes")?;
    let timestamp_delta = r.varint().ok_or("truncated timestamp_delta")?;
    let offset_delta = r.varint().ok_or("truncated offset_delta")? as i32;
    let key = varint_bytes(r)
        .map(|o| o.map(|b| b.to_vec()))
        .ok_or("truncated record key")?;
    let value = varint_bytes(r)
        .map(|o| o.map(|b| b.to_vec()))
        .ok_or("truncated record value")?;
    let header_count = r.varint().ok_or("truncated header count")?;
    let mut headers = Vec::new();
    for _ in 0..header_count {
        // Name kept as raw bytes (see `Record`): the wire never
        // validates UTF-8 here, and a lossy transcoding would be
        // irreversible.
        let name = r
            .varint()
            .and_then(|len| {
                if len < 0 {
                    None
                } else {
                    Some(r.take(len as usize)?.to_vec())
                }
            })
            .ok_or("truncated header key")?;
        let val = varint_bytes(r)
            .map(|o| o.map(|b| b.to_vec()))
            .ok_or("truncated header value")?;
        headers.push((name, val));
    }
    Ok(Record {
        timestamp_delta,
        offset_delta,
        key,
        value,
        headers,
    })
}

/// varint length + bytes; a negative length is null (record key/value
/// and header values are nullable, header keys are not).
fn varint_bytes<'a>(r: &mut crate::kafka::frame::Reader<'a>) -> Option<Option<&'a [u8]>> {
    let len = r.varint()?;
    if len < 0 {
        return Some(None);
    }
    Some(Some(r.take(len as usize)?))
}

// ---- encoder (producer-side helper) ---------------------------------------

#[cfg(test)]
#[path = "record_tests.rs"]
mod tests;
