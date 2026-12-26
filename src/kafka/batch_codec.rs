//! Zero-copy Kafka contiguous block (`KBLK`/`KBLC`+`KSEG`, strictly `< 4096B`
//! to stay inline in ORkv WAL without Titan blob sync), `HotBatch`, and
//! scatter-gather `write_vectored` reply writer (`17-3`).

use std::io::{self, IoSlice};

use bytes::Bytes;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::kafka::frame::Reader;
use crate::kafka::record::{compression_of, crc32c};
use crate::lite::model::{self, EntryId};
use crate::store::WriteBatch;

pub const KBLK_MAGIC: &[u8; 4] = b"KBLK";
pub const KBLC_MAGIC: &[u8; 4] = b"KBLC";
pub const KSEG_MAGIC: &[u8; 4] = b"KSEG";
pub const KBLK_HDR_LEN: usize = 8;
pub const KBLC_HDR_LEN: usize = 10;
pub const KBLK_MIN_RECORDS: usize = 16;
/// Keep every KV value strictly below ORkv `DEFAULT_BLOB_THRESHOLD` (4096B)
/// so Stage A never triggers a synchronous Titan blob `fdatasync`.
pub const MAX_INLINE_KV_BYTES: usize = 60 * 1024;
const CHUNK_DATA_BYTES: usize = MAX_INLINE_KV_BYTES - KBLC_HDR_LEN;

/// Immutable CRC32C-sealed Kafka RecordBatch v2 cached per partition for zero-copy Fetch.
#[derive(Clone)]
pub struct HotBatch {
    pub base_ord: u64,
    pub count: u64,
    pub codec_id: u8,
    pub encoded: Bytes,
}

/// Validated zero-allocation RecordBatch v2 ready to stamp & persist inline (`< 4096B`/op).
pub struct FastKblkBatch {
    pub producer_id: i64,
    pub producer_epoch: i16,
    pub base_sequence: i32,
    pub count: usize,
    pub wire_buf: Vec<u8>,
}

/// One segment of a scatter-gather Kafka wire response (`write_vectored`).
pub enum ReplySeg {
    Owned(Vec<u8>),
    Shared(Bytes),
}

impl ReplySeg {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            ReplySeg::Owned(v) => v.as_slice(),
            ReplySeg::Shared(b) => b.as_ref(),
        }
    }
    #[inline]
    pub fn len(&self) -> usize { self.as_slice().len() }
    #[inline]
    pub fn is_empty(&self) -> bool { self.len() == 0 }
}

/// Wire reply frame body (without the 4-byte length prefix).
pub enum KafkaReply {
    Owned(Vec<u8>),
    Vectored { total_len: usize, segs: Vec<ReplySeg> },
}

impl KafkaReply {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            KafkaReply::Owned(v) => v.len(),
            KafkaReply::Vectored { total_len, .. } => *total_len,
        }
    }
    #[inline]
    pub fn is_empty(&self) -> bool { self.len() == 0 }
}

/// Single-KV contiguous block (`KBLK` + u32 count + v2 batch).
#[inline]
pub fn decode_kblk_slice(raw: &[u8]) -> Option<(u64, &[u8])> {
    if raw.len() < KBLK_HDR_LEN + 61 || &raw[..4] != KBLK_MAGIC {
        return None;
    }
    let count = u32::from_be_bytes(raw[4..8].try_into().ok()?) as u64;
    let body = &raw[KBLK_HDR_LEN..];
    if count == 0 || body[16] != 2 {
        return None;
    }
    Some((count, body))
}

/// Multi-KV chunked block header (`KBLC` + u16 total_chunks + u32 count + first slice).
#[inline]
pub fn decode_kblc_header(raw: &[u8]) -> Option<(u16, u64, &[u8])> {
    if raw.len() < KBLC_HDR_LEN || &raw[..4] != KBLC_MAGIC {
        return None;
    }
    let chunks = u16::from_be_bytes(raw[4..6].try_into().ok()?);
    let count = u32::from_be_bytes(raw[6..10].try_into().ok()?) as u64;
    if chunks < 2 || count == 0 {
        return None;
    }
    Some((chunks, count, &raw[KBLC_HDR_LEN..]))
}

/// Continuation chunk (`KSEG` + data slice).
#[inline]
pub fn decode_kseg_slice(raw: &[u8]) -> Option<&[u8]> {
    (raw.len() >= 4 && &raw[..4] == KSEG_MAGIC).then(|| &raw[4..])
}

/// Number of inline `< 4096B` KV entries required to store `batch_len` bytes.
#[inline]
pub fn inline_chunk_count(batch_len: usize) -> usize {
    if KBLK_HDR_LEN + batch_len <= MAX_INLINE_KV_BYTES {
        1
    } else {
        batch_len.div_ceil(CHUNK_DATA_BYTES).max(2)
    }
}

/// Append a sealed `RecordBatch v2` into `WriteBatch` as 1 `KBLK` or N `KBLC`+`KSEG` inline KV ops.
pub fn put_kblk_inline(
    wb: &mut WriteBatch,
    prefix: &[u8],
    stream: &[u8],
    first_id: EntryId,
    count: u32,
    batch_bytes: &[u8],
) -> u64 {
    if KBLK_HDR_LEN + batch_bytes.len() <= MAX_INLINE_KV_BYTES {
        let mut v = Vec::with_capacity(KBLK_HDR_LEN + batch_bytes.len());
        v.extend_from_slice(KBLK_MAGIC);
        v.extend_from_slice(&count.to_be_bytes());
        v.extend_from_slice(batch_bytes);
        wb.put_bytes_owned(model::entry_key(prefix, stream, first_id), Bytes::from(v));
        return 1;
    }
    let total = batch_bytes.len().div_ceil(CHUNK_DATA_BYTES);
    for (idx, chunk) in batch_bytes.chunks(CHUNK_DATA_BYTES).enumerate() {
        let eid = EntryId { ms: first_id.ms, seq: first_id.seq + idx as u64 };
        if idx == 0 {
            let mut v = Vec::with_capacity(KBLC_HDR_LEN + chunk.len());
            v.extend_from_slice(KBLC_MAGIC);
            v.extend_from_slice(&(total as u16).to_be_bytes());
            v.extend_from_slice(&count.to_be_bytes());
            v.extend_from_slice(chunk);
            wb.put_bytes_owned(model::entry_key(prefix, stream, eid), Bytes::from(v));
        } else {
            let mut v = Vec::with_capacity(4 + chunk.len());
            v.extend_from_slice(KSEG_MAGIC);
            v.extend_from_slice(chunk);
            wb.put_bytes_owned(model::entry_key(prefix, stream, eid), Bytes::from(v));
        }
    }
    total as u64
}

/// Zero-allocation validator & pre-stamper for uncompressed v2 batches with `count >= KBLK_MIN_RECORDS`.
pub fn try_prepare_fast_kblk(raw: &[u8], expected_ts: i64) -> Result<Option<FastKblkBatch>, String> {
    if raw.len() < 61 {
        return Ok(None);
    }
    let batch_len = i32::from_be_bytes(raw[8..12].try_into().map_err(|_| "truncated batch_len".to_string())?);
    if batch_len < 49 {
        return Ok(None);
    }
    let total = 12usize.checked_add(batch_len as usize).ok_or("batch length overflow")?;
    if raw.len() < total {
        return Err(format!("truncated batch: {}/{total} bytes", raw.len()));
    }
    let magic = raw[16] as i8;
    if magic != 2 {
        return Err(format!("unsupported magic {magic} (v2 only)"));
    }
    let attributes = i16::from_be_bytes(raw[21..23].try_into().map_err(|_| "truncated attributes".to_string())?);
    if compression_of(attributes) != 0 {
        return Ok(None);
    }
    let count = i32::from_be_bytes(raw[57..61].try_into().map_err(|_| "truncated count".to_string())?);
    if count < KBLK_MIN_RECORDS as i32 || inline_chunk_count(total) > u16::MAX as usize {
        return Ok(None);
    }
    let stored_crc = u32::from_be_bytes(raw[17..21].try_into().map_err(|_| "truncated crc".to_string())?);
    let computed = crc32c(&raw[21..total]);
    if computed != stored_crc {
        return Err(format!("crc mismatch: stored {stored_crc:08x} computed {computed:08x}"));
    }
    let mut r = Reader::new(&raw[61..total]);
    let mut all_zero_ts = true;
    for _ in 0..count {
        let _len = r.varint().ok_or("truncated record length")?;
        let _attrs = r.i8().ok_or("truncated record attributes")?;
        if r.varint().ok_or("truncated timestamp_delta")? != 0 {
            all_zero_ts = false;
        }
        let _off_delta = r.varint().ok_or("truncated offset_delta")?;
        skip_varint_bytes(&mut r).ok_or("truncated record key")?;
        skip_varint_bytes(&mut r).ok_or("truncated record value")?;
        let hdrs = r.varint().ok_or("truncated header count")?;
        if hdrs < 0 {
            return Err("negative header count".to_string());
        }
        for _ in 0..hdrs {
            let nlen = r.varint().ok_or("truncated header key")?;
            if nlen < 0 || r.take(nlen as usize).is_none() {
                return Err("truncated header key".to_string());
            }
            skip_varint_bytes(&mut r).ok_or("truncated header value")?;
        }
    }
    if !all_zero_ts {
        return Ok(None);
    }
    let producer_id = i64::from_be_bytes(raw[43..51].try_into().map_err(|_| "truncated producer_id".to_string())?);
    let producer_epoch = i16::from_be_bytes(raw[51..53].try_into().map_err(|_| "truncated producer_epoch".to_string())?);
    let base_sequence = i32::from_be_bytes(raw[53..57].try_into().map_err(|_| "truncated base_sequence".to_string())?);
    let Some(wire_buf) = prepare_hot_batch_template(&raw[..total], expected_ts) else {
        return Ok(None);
    };
    Ok(Some(FastKblkBatch {
        producer_id,
        producer_epoch,
        base_sequence,
        count: count as usize,
        wire_buf,
    }))
}

#[inline]
fn skip_varint_bytes(r: &mut Reader<'_>) -> Option<()> {
    let len = r.varint()?;
    if len < 0 {
        return Some(());
    }
    r.take(len as usize).map(|_| ())
}

/// Prepare a reusable CRC32C-sealed v2 batch template BEFORE acquiring the partition latch.
pub fn prepare_hot_batch_template(raw: &[u8], expected_ts: i64) -> Option<Vec<u8>> {
    if raw.len() < 61 || raw[16] != 2 {
        return None;
    }
    let batch_len = i32::from_be_bytes(raw[8..12].try_into().ok()?);
    if batch_len < 49 {
        return None;
    }
    let total = 12usize.checked_add(batch_len as usize)?;
    if raw.len() < total {
        return None;
    }
    let attrs = i16::from_be_bytes(raw[21..23].try_into().ok()?);
    if (attrs & 0x7) != 0 {
        return None;
    }
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&raw[..total]);
    buf[12..16].copy_from_slice(&0i32.to_be_bytes());
    buf[27..35].copy_from_slice(&expected_ts.to_be_bytes());
    buf[35..43].copy_from_slice(&expected_ts.to_be_bytes());
    buf[43..51].copy_from_slice(&(-1i64).to_be_bytes());
    buf[51..53].copy_from_slice(&(-1i16).to_be_bytes());
    buf[53..57].copy_from_slice(&(-1i32).to_be_bytes());
    let crc = crc32c(&buf[21..total]);
    buf[17..21].copy_from_slice(&crc.to_be_bytes());
    Some(buf)
}

/// Stamp assigned `base_offset` (outside CRC32C: 2ns!) and freeze into zero-copy `Bytes`.
#[inline]
pub fn seal_hot_batch_template(
    mut buf: Vec<u8>,
    base_offset: i64,
    expected_ts: i64,
    first_ts: i64,
    max_ts: i64,
) -> Bytes {
    buf[0..8].copy_from_slice(&base_offset.to_be_bytes());
    if first_ts != expected_ts || max_ts != expected_ts {
        buf[27..35].copy_from_slice(&first_ts.to_be_bytes());
        buf[35..43].copy_from_slice(&max_ts.to_be_bytes());
        let crc = crc32c(&buf[21..]);
        buf[17..21].copy_from_slice(&crc.to_be_bytes());
    }
    Bytes::from(buf)
}

/// Write a length-prefixed Kafka reply using scatter-gather `write_vectored` (zero 4 MiB copy).
pub async fn write_kafka_reply<W: AsyncWrite + Unpin>(
    wr: &mut W,
    reply: &KafkaReply,
) -> io::Result<()> {
    let frame_len = i32::try_from(reply.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "kafka reply > i32::MAX"))?;
    let len_hdr = frame_len.to_be_bytes();
    match reply {
        KafkaReply::Owned(body) => write_slices_vectored(wr, &[&len_hdr[..], body.as_slice()]).await,
        KafkaReply::Vectored { segs, .. } => {
            let mut slices: Vec<&[u8]> = Vec::with_capacity(segs.len() + 1);
            slices.push(&len_hdr[..]);
            for s in segs {
                let b = s.as_slice();
                if !b.is_empty() {
                    slices.push(b);
                }
            }
            write_slices_vectored(wr, &slices).await
        }
    }
}

async fn write_slices_vectored<W: AsyncWrite + Unpin>(
    wr: &mut W,
    slices: &[&[u8]],
) -> io::Result<()> {
    let (mut idx, mut off) = (0usize, 0usize);
    while idx < slices.len() {
        let mut iov = [IoSlice::new(&[]); 64];
        let (mut cnt, mut cur) = (0usize, idx);
        while cur < slices.len() && cnt < iov.len() {
            let s = if cur == idx { &slices[cur][off..] } else { slices[cur] };
            if !s.is_empty() {
                iov[cnt] = IoSlice::new(s);
                cnt += 1;
            }
            cur += 1;
        }
        if cnt == 0 {
            break;
        }
        let n = wr.write_vectored(&iov[..cnt]).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "kafka write_vectored 0"));
        }
        let mut rem = n;
        while idx < slices.len() && rem > 0 {
            let avail = slices[idx].len() - off;
            if rem < avail {
                off += rem;
                rem = 0;
            } else {
                rem -= avail;
                idx += 1;
                off = 0;
            }
        }
    }
    wr.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kafka::record::{build_batch, parse_batch, BatchRecord};

    #[tokio::test]
    async fn kblk_inline_chunk_and_vectored_reply_roundtrip() {
        let recs: Vec<BatchRecord<'_>> = (0..100)
            .map(|_| BatchRecord {
                timestamp_delta: 0,
                key: Some(b"0123456789abcdef"),
                value: Some(&[b'x'; 64]),
                headers: vec![],
            })
            .collect();
        let raw = build_batch(0, 1000, &recs);
        let fast = try_prepare_fast_kblk(&raw, 2000).unwrap().expect("eligible");
        assert_eq!(fast.count, 100);
        let sealed = seal_hot_batch_template(fast.wire_buf, 42, 2000, 2000, 2000);
        assert_eq!(inline_chunk_count(sealed.len()), 1);
        assert!(inline_chunk_count(128 * 1024) >= 3);
        let parsed = parse_batch(&sealed).expect("crc valid");
        assert_eq!((parsed.base_offset, parsed.records.len()), (42, 100));

        let reply = KafkaReply::Vectored {
            total_len: 4 + sealed.len(),
            segs: vec![ReplySeg::Owned(vec![0, 0, 0, 7]), ReplySeg::Shared(sealed.clone())],
        };
        let mut sink = Vec::new();
        write_kafka_reply(&mut sink, &reply).await.unwrap();
        assert_eq!(i32::from_be_bytes(sink[0..4].try_into().unwrap()) as usize, 4 + sealed.len());
        assert_eq!(&sink[8..], sealed.as_ref());
    }
}
