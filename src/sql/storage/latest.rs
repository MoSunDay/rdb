//! O(1) latest-version direct shadow key (`0x1D || table_id(4B) || pk_bytes` ->
//! `[ts_be(8B) || raw_version]`) for `ordered_native` tables (`06-3`).
//!
//! Written atomically in the exact same `WriteBatch` as the MVCC version key
//! (`0x1F || table_id || pk || !ts`), allowing point lookups, small dense integer
//! PK range `multi_get`, and OCC-FCW conflict checks to hit ORkv's single-shard
//! AHI `orkv_get` / `orkv_mget` instead of scanning all 32 MemTable shards.
//! Snapshot reads with `ts > read_ts` fall back cleanly to the MVCC chain.

use crate::sql::storage::row;
use crate::sql::storage::schema::TableSchema;
use crate::store::{ops, Store, WriteBatch};

/// Distinct single-byte namespace prefix for latest-row direct keys (never collides with `0x1F` MVCC or `0x1E` index).
pub const LATEST_ROW_TAG: u8 = 0x1D;

/// Compose `0x1D || table_id_be(4B) || pk_bytes`.
#[inline]
pub fn latest_key(table_id: u32, pk_key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + pk_key.len());
    out.push(LATEST_ROW_TAG);
    out.extend_from_slice(&table_id.to_be_bytes());
    out.extend_from_slice(pk_key);
    out
}

/// Encode `[ts_be(8B) || raw_version]` shadow payload.
#[inline]
pub fn encode_shadow(ts: u64, raw_version: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + raw_version.len());
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(raw_version);
    out
}

/// Decode `(ts, raw_version)` from a shadow payload.
#[inline]
pub fn decode_shadow(buf: &[u8]) -> Option<(u64, &[u8])> {
    if buf.len() < 9 {
        return None;
    }
    let ts = u64::from_be_bytes(buf[0..8].try_into().ok()?);
    Some((ts, &buf[8..]))
}

/// Atomically stage BOTH the MVCC version key AND (for `ordered_native` tables)
/// the O(1) `0x1D` latest-row shadow key in the same `WriteBatch`.
#[inline]
pub fn put_version_and_shadow(
    batch: &mut WriteBatch,
    schema: &TableSchema,
    slot: u16,
    pk_key: &[u8],
    ts: u64,
    encoded: Vec<u8>,
) {
    if schema.ordered_native {
        let shadow = encode_shadow(ts, &encoded);
        batch.put(latest_key(schema.id, pk_key), shadow);
    }
    batch.put(row::version_key(schema, slot, pk_key, ts), encoded);
}

/// Fast O(1) latest-version timestamp probe given an `ordered_native` version prefix
/// (`0x1F || table_id(4B) || pk_bytes`). Returns `Ok(Some(ts))` on hit, `Ok(None)` to
/// let the caller fall back to `first_key_from` when the shadow key is absent.
pub fn probe_newest_ts_from_version_prefix(
    store: &Store,
    version_prefix: &[u8],
) -> Result<Option<u64>, String> {
    if version_prefix.len() < 6 || version_prefix[0] != 0x1F {
        return Ok(None);
    }
    let mut sk = Vec::with_capacity(version_prefix.len());
    sk.push(LATEST_ROW_TAG);
    sk.extend_from_slice(&version_prefix[1..]);
    let Some(buf) = ops::get_physical_published(store, &sk)? else {
        return Ok(None);
    };
    Ok(decode_shadow(&buf).map(|(ts, _)| ts))
}
