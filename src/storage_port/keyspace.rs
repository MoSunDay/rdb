//! Slot-free keyspace layout & ORkv 6-CF mapping (02-2).
//!
//! Decouples rdb's physical key layout from Redis Cluster's 16,384 CRC16 slots:
//! - Column Family IDs (`CfId`) match `/root/orkv/crates/orkv-core` 1:1.
//! - `OrderedNative` writes contiguous ordered keys per table/index/topic with
//!   ZERO 16,384-slot hash scatter and ZERO `CROSSSLOT` rejections.
//! - Non-ASCII namespace lead bytes (`0x00`, `0x04..=0x08`, `0x1E`, `0x1F`) sit
//!   strictly below ASCII `'0'` (`0x30`), guaranteeing zero collision with legacy
//!   `"<slot>/"` keys during staged migration.

use serde::{Deserialize, Serialize};

/// Column Family identifier aligned 1:1 with `orkv_core::CfId`.
pub type CfId = u32;

pub const CF_KV: CfId = 0;
pub const CF_SQL_ROW: CfId = 1;
pub const CF_SQL_IDX: CfId = 2;
pub const CF_JSON_IDX: CfId = 3;
pub const CF_MQ_META: CfId = 4;
pub const CF_SYS: CfId = 5;

/// Physical keyspace layout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyspaceLayout {
    /// Legacy Redis Cluster 16,384 CRC16 slot-prefixed keyspace (`"<slot>/"`).
    #[default]
    LegacySlotted,
    /// Slot-free contiguous ordered keyspace aligned with ORkv Regions & Multi-CF.
    OrderedNative,
}

impl KeyspaceLayout {
    pub const fn is_ordered_native(self) -> bool {
        matches!(self, KeyspaceLayout::OrderedNative)
    }
}

/// Slot-free constant prefix for KV / Redis data structures in `OrderedNative` mode.
pub const KV_SLOT_FREE_PREFIX: &[u8] = b"kv/";

/// Reserved non-ASCII namespace lead bytes (all `< 0x30` = `'0'`).
pub const NAMESPACE_SYS: u8 = 0x00;
pub const NAMESPACE_CF_SCOPE: u8 = 0x02;
pub const NAMESPACE_LOG: u8 = 0x04;
pub const NAMESPACE_JSON: u8 = 0x05;
pub const NAMESPACE_MQ_META: u8 = 0x06;
pub const NAMESPACE_SEARCH: u8 = 0x07;
pub const NAMESPACE_COLUMNAR: u8 = 0x08;
pub const NAMESPACE_SQL_META: u8 = 0x1C;
pub const NAMESPACE_SQL_IDX: u8 = 0x1E;
pub const NAMESPACE_SQL_ROW: u8 = 0x1F;

const TS_LEN: usize = 8;

/// Prefix of every row version belonging to `table_id` in slot-free ordered mode.
pub fn ordered_table_prefix(table_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(5);
    k.push(NAMESPACE_SQL_ROW);
    k.extend_from_slice(&table_id.to_be_bytes());
    k
}

/// Prefix shared by every MVCC version of `(table_id, pk_key)` (newest ts sorts first).
pub fn ordered_pk_prefix(table_id: u32, pk_key: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(5 + pk_key.len());
    k.push(NAMESPACE_SQL_ROW);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(pk_key);
    k
}

/// Full slot-free SQL MVCC row version key: `0x1F || table_id(4B BE) || pk || (!ts)(8B BE)`.
pub fn ordered_row_key(table_id: u32, pk_key: &[u8], ts: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(5 + pk_key.len() + TS_LEN);
    k.push(NAMESPACE_SQL_ROW);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(pk_key);
    k.extend_from_slice(&(!ts).to_be_bytes());
    k
}

/// Parse a slot-free ordered SQL row key into `(table_id, pk_key, ts)`.
/// Zero-allocation slice view of [`parse_ordered_row_key`].
pub fn parse_ordered_row_key_ref(key: &[u8]) -> Option<(u32, &[u8], u64)> {
    if key.len() < 1 + 4 + 1 + TS_LEN || key[0] != NAMESPACE_SQL_ROW {
        return None;
    }
    let table_id = u32::from_be_bytes(key[1..5].try_into().ok()?);
    let pk_end = key.len() - TS_LEN;
    let ts = !u64::from_be_bytes(key[pk_end..].try_into().ok()?);
    Some((table_id, &key[5..pk_end], ts))
}

pub fn parse_ordered_row_key(key: &[u8]) -> Option<(u32, Vec<u8>, u64)> {
    let (tid, pk, ts) = parse_ordered_row_key_ref(key)?;
    Some((tid, pk.to_vec(), ts))
}

/// Contiguous prefix for one slot-free SQL index: `0x1E || kind(1B) || table_id(4B) || col_pos(4B)`.
pub fn ordered_index_prefix(table_id: u32, col_pos: u32, kind: u8) -> Vec<u8> {
    let mut k = Vec::with_capacity(10);
    k.push(NAMESPACE_SQL_IDX);
    k.push(kind);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&col_pos.to_be_bytes());
    k
}

/// Full slot-free SQL index entry key: `0x1E || kind || table_id || col_pos || col_key || pk_key`.
pub fn ordered_index_key(
    kind: u8,
    table_id: u32,
    col_pos: u32,
    col_key: &[u8],
    pk_key: &[u8],
) -> Vec<u8> {
    let mut k = Vec::with_capacity(10 + col_key.len() + pk_key.len());
    k.push(NAMESPACE_SQL_IDX);
    k.push(kind);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&col_pos.to_be_bytes());
    k.extend_from_slice(col_key);
    k.extend_from_slice(pk_key);
    k
}

/// Parse a slot-free SQL index key into `(kind, table_id, col_pos, tail)`.
pub fn parse_ordered_index_key(key: &[u8]) -> Option<(u8, u32, u32, Vec<u8>)> {
    if key.len() < 10 || key[0] != NAMESPACE_SQL_IDX {
        return None;
    }
    let kind = key[1];
    let table_id = u32::from_be_bytes(key[2..6].try_into().ok()?);
    let col_pos = u32::from_be_bytes(key[6..10].try_into().ok()?);
    Some((kind, table_id, col_pos, key[10..].to_vec()))
}

/// Contiguous prefix of all log records for `(topic, partition)` in `LogPort`.
pub fn log_partition_prefix(topic: &str, partition: u32) -> Vec<u8> {
    let tb = topic.as_bytes();
    let len = u16::try_from(tb.len()).unwrap_or(u16::MAX);
    let mut k = Vec::with_capacity(1 + 2 + len as usize + 4);
    k.push(NAMESPACE_LOG);
    k.extend_from_slice(&len.to_be_bytes());
    k.extend_from_slice(&tb[..len as usize]);
    k.extend_from_slice(&partition.to_be_bytes());
    k
}

/// Monotonic physical-offset log entry key: `0x04 || topic_len(2B) || topic || part(4B) || offset(8B BE)`.
pub fn log_entry_key(topic: &str, partition: u32, offset: u64) -> Vec<u8> {
    let mut k = log_partition_prefix(topic, partition);
    k.extend_from_slice(&offset.to_be_bytes());
    k
}

/// Parse trailing 8-byte monotonic offset from a log entry key sharing `prefix`.
pub fn parse_log_offset(prefix: &[u8], key: &[u8]) -> Option<u64> {
    if key.len() != prefix.len() + 8 || !key.starts_with(prefix) {
        return None;
    }
    Some(u64::from_be_bytes(key[prefix.len()..].try_into().ok()?))
}

/// Metadata key tracking `(earliest_offset, next_offset)` for `(topic, partition)`.
pub fn log_bounds_key(topic: &str, partition: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(8 + topic.len() + 4);
    k.push(NAMESPACE_MQ_META);
    k.extend_from_slice(b"bounds:");
    k.extend_from_slice(topic.as_bytes());
    k.push(0x00);
    k.extend_from_slice(&partition.to_be_bytes());
    k
}

/// Transitional single-CF physical key scoping `cf` cleanly without touching legacy `"<slot>/"` keys.
pub fn cf_scoped_key(cf: CfId, logical_key: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(2 + logical_key.len());
    k.push(NAMESPACE_CF_SCOPE);
    k.push((cf & 0xff) as u8);
    k.extend_from_slice(logical_key);
    k
}

/// Strip the 2-byte transitional CF scope prefix if present and matching `cf`.
pub fn strip_cf_scope(cf: CfId, physical_key: &[u8]) -> Option<&[u8]> {
    if physical_key.len() >= 2
        && physical_key[0] == NAMESPACE_CF_SCOPE
        && physical_key[1] == (cf & 0xff) as u8
    {
        Some(&physical_key[2..])
    } else {
        None
    }
}

/// Lexicographic exclusive upper bound for prefix scans (returns `None` if all `0xFF`).
pub fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    crate::store::rocksdb::key_upper_bound(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_row_keys_sort_by_pk_then_newest_ts_and_never_collide_with_slots() {
        let k1_10 = ordered_row_key(7, b"pk_a", 10);
        let k1_20 = ordered_row_key(7, b"pk_a", 20);
        let k2_05 = ordered_row_key(7, b"pk_b", 5);
        assert!(k1_20 < k1_10, "newer ts sorts first within same pk");
        assert!(k1_10 < k2_05, "pk_a sorts before pk_b within same table");
        assert!(
            k1_20[0] < b'0',
            "must sort strictly below ASCII slot prefixes"
        );
        assert_eq!(
            parse_ordered_row_key(&k1_20),
            Some((7, b"pk_a".to_vec(), 20))
        );
        assert_eq!(parse_ordered_row_key(b"0/\x20\x00\x00\x00\x07pk"), None);
    }

    #[test]
    fn ordered_index_keys_roundtrip_and_stay_contiguous() {
        let pfx = ordered_index_prefix(9, 2, 0x21);
        let k = ordered_index_key(0x21, 9, 2, b"abc", b"pk1");
        assert!(k.starts_with(&pfx));
        assert_eq!(
            parse_ordered_index_key(&k),
            Some((0x21, 9, 2, b"abcpk1".to_vec()))
        );
    }

    #[test]
    fn log_keys_preserve_monotonic_offset_order() {
        let pfx = log_partition_prefix("orders", 3);
        let k0 = log_entry_key("orders", 3, 0);
        let k1 = log_entry_key("orders", 3, 1);
        let k9 = log_entry_key("orders", 3, 999);
        assert!(k0 < k1 && k1 < k9);
        assert_eq!(parse_log_offset(&pfx, &k9), Some(999));
    }

    #[test]
    fn cf_scope_isolates_column_families() {
        let a = cf_scoped_key(CF_KV, b"hello");
        let b = cf_scoped_key(CF_SQL_ROW, b"hello");
        assert_ne!(a, b);
        assert_eq!(strip_cf_scope(CF_KV, &a), Some(b"hello".as_slice()));
        assert_eq!(strip_cf_scope(CF_SQL_ROW, &a), None);
    }
}
