//! SQL storage: schemas (raft-replicated catalog) and physical row codecs
//! (RocksDB, slot-prefixed keys shared with the RESP data plane).

pub mod catalog;
pub mod codec;
pub mod constraints_schema;
pub mod gc;
pub mod latest;
pub mod replicate;
pub mod row;
pub mod row_project;
pub mod row_proj;
pub mod schema;
pub mod schema_cache;
pub mod vector;

/// True when `physical` is a SQL-owned record inside the shared slot space:
/// - `0x20` row versions: structural parse + non-empty PK + CRC16 slot match;
/// - `0x21`/`0x22` secondary/unique indexes: structural parse + index_slot match;
/// - `0x24`/`0x25`/`0x26` vector index meta/centroid/posting: exact length + index_slot match.
///
/// Ordinary RESP raw strings starting with `0x20..=0x26` (ASCII space through `&`)
/// fail the structural/CRC16 checks and remain user keys.
pub fn is_sql_physical_key(physical: &[u8]) -> bool {
    if crate::storage_port::keyspace::parse_ordered_row_key(physical).is_some()
        || crate::storage_port::keyspace::parse_ordered_index_key(physical).is_some()
    {
        return true;
    }
    let Some(slash) = physical.iter().position(|&b| b == b'/') else {
        return false;
    };
    let Some(kind) = physical.get(slash + 1).copied() else {
        return false;
    };
    match kind {
        codec::KIND_SQL_ROW => {
            if let Some((slot, table_id, pk, _ts)) = row::parse_version_key(physical) {
                !pk.is_empty() && row::slot_of(table_id, &pk) == slot
            } else {
                false
            }
        }
        codec::KIND_SQL_INDEX | codec::KIND_SQL_UNIQUE_INDEX => {
            let Some(slot) = std::str::from_utf8(&physical[..slash])
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
            else {
                return false;
            };
            if let Some((_, table_id, col_pos, _)) =
                crate::sql::index::keys::parse_index_key(physical)
            {
                crate::sql::index::keys::index_slot(table_id, col_pos) == slot
            } else {
                false
            }
        }
        codec::KIND_SQL_VEC_META | codec::KIND_SQL_VEC_CENTROID | codec::KIND_SQL_VEC_POSTING => {
            let Some(slot) = std::str::from_utf8(&physical[..slash])
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
            else {
                return false;
            };
            let body = &physical[slash + 2..];
            let expected_len = if kind == codec::KIND_SQL_VEC_POSTING {
                12
            } else {
                8
            };
            if body.len() != expected_len {
                return false;
            }
            let table_id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            let col_pos = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
            crate::sql::index::keys::index_slot(table_id, col_pos) == slot
        }
        _ => false,
    }
}

#[cfg(test)]
mod keyspace_tests {
    use super::*;
    use crate::sql::index::keys::{index_slot, secondary_key, unique_key};
    use crate::sql::index::vector::{centroid_key, meta_key, posting_key};
    use crate::sql::storage::row::{slot_of, slot_table_prefix, ts_suffix};
    use crate::sql::storage::schema::Value;

    #[test]
    fn identifies_all_sql_physical_keys_and_ignores_ordinary_resp_keys() {
        let pk = row::pk_encode(&Value::Int(42)).unwrap();
        let rslot = slot_of(7, &pk);
        let mut rk = slot_table_prefix(rslot, 7);
        rk.extend_from_slice(&pk);
        rk.extend_from_slice(&ts_suffix(100));
        assert!(is_sql_physical_key(&rk));

        let sk = secondary_key(7, 1, b"\x01abc\x00", &pk);
        let uk = unique_key(7, 1, b"\x01abc\x00");
        assert!(is_sql_physical_key(&sk));
        assert!(is_sql_physical_key(&uk));

        assert!(is_sql_physical_key(&meta_key(7, 2)));
        assert!(is_sql_physical_key(&centroid_key(7, 2)));
        assert!(is_sql_physical_key(&posting_key(7, 2, 0)));

        // Ordinary RESP raw strings starting with 0x20..=0x26 (' ' .. '&')
        assert!(!is_sql_physical_key(b"123/ space-prefixed-redis-key"));
        assert!(!is_sql_physical_key(b"123/!bang-key"));
        assert!(!is_sql_physical_key(b"123/\"quote-key"));
        assert!(!is_sql_physical_key(b"123/$dollar-key"));
        assert!(!is_sql_physical_key(b"123/%pct-key"));
        assert!(!is_sql_physical_key(b"123/&amp-key"));
        // Wrong slot prefix fails CRC16 check
        let wrong_slot = format!("{}/", (index_slot(7, 2) + 1) % 16384);
        let mut fake = wrong_slot.into_bytes();
        fake.push(codec::KIND_SQL_VEC_META);
        fake.extend_from_slice(&7u32.to_be_bytes());
        fake.extend_from_slice(&2u32.to_be_bytes());
        assert!(!is_sql_physical_key(&fake));
    }
}
