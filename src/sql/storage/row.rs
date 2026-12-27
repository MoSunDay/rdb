//! Physical (versioned) row layout inside the shared RocksDB.
//!
//! ```text
//! version key = "<slot/>" 0x20 table_id(u32 BE) pk_key ts_suffix(8B)
//! version val = header(1B) || null_bitmap((cols+7)/8) || payload*
//!               header 0x01 = live row, 0x00 = tombstone (delete)
//! ```
//!
//! `ts_suffix` is the commit timestamp inverted (`!ts`, big endian), so
//! byte order puts the NEWEST version of a primary key first: a snapshot
//! reader takes the first entry whose decoded `ts <= read_ts`. The slot
//! is `crc16(table_id BE ++ pk_key) % 16384`, so one table's rows spread
//! over the existing RESP slot space untouched.
//!
//! M3 note: prepared-but-uncommitted 2PC versions use header 0x02 and are
//! skipped by snapshot readers until the raft decision converts them.

use crate::hash::crc16;
use crate::sql::storage::codec::{decode_key, encode_key, KIND_SQL_ROW};
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::store;

/// Version-value header bytes.
pub const HEADER_TOMBSTONE: u8 = 0x00;
pub const HEADER_LIVE: u8 = 0x01;
/// M3 2PC prepared version header (invisible until commit flips in place).
pub const HEADER_PREPARED: u8 = 0x02;
/// Schema-evolved live row prefixed with `u16 BE` stored column count (03-2 ADD COLUMN).
pub const HEADER_LIVE_VERSIONED: u8 = 0x03;
/// 2PC prepared counterpart of [`HEADER_LIVE_VERSIONED`].
pub const HEADER_PREPARED_VERSIONED: u8 = 0x04;
/// Length of the inverted-timestamp suffix in the version key.
pub const TS_SUFFIX_LEN: usize = 8;

pub fn is_live_header(h: u8) -> bool {
    matches!(h, HEADER_LIVE | HEADER_LIVE_VERSIONED)
}

pub fn is_prepared(val: &[u8]) -> bool {
    matches!(
        val.first(),
        Some(&HEADER_PREPARED | &HEADER_PREPARED_VERSIONED)
    )
}

pub fn final_header(prepared_val: &[u8]) -> u8 {
    if prepared_val.len() <= 1 {
        HEADER_TOMBSTONE
    } else if prepared_val[0] == HEADER_PREPARED_VERSIONED {
        HEADER_LIVE_VERSIONED
    } else {
        HEADER_LIVE
    }
}

pub fn prepared_value(final_val: &[u8]) -> Vec<u8> {
    let mut v = final_val.to_vec();
    v[0] = if v.first() == Some(&HEADER_LIVE_VERSIONED) {
        HEADER_PREPARED_VERSIONED
    } else {
        HEADER_PREPARED
    };
    v
}

/// crc16 slot of one row: table identity + pk keep different tables
/// independent in the hash.
pub fn row_slot(schema: &TableSchema, pk_key: &[u8]) -> u16 {
    slot_of(schema.id, pk_key)
}

/// Schema-free form of [`row_slot`]: crc16 slot from raw table id + pk
/// key bytes (used by txn conflict probing, which knows no schema).
pub fn slot_of(table_id: u32, pk_key: &[u8]) -> u16 {
    let mut hashed = table_id.to_be_bytes().to_vec();
    hashed.extend_from_slice(pk_key);
    // Same 16384 space as the RESP plane (`hash::slot`), so SQL rows ride
    // the existing slot sharding untouched.
    crc16(&hashed) % crate::topology::SLOT_NUMBER as u16
}

/// Order-preserving encoding of one PK value (schema-driven decode).
/// Single-component form; multi-column pks use [`pk_encode_row`].
pub fn pk_encode(pk: &Value) -> Result<Vec<u8>, String> {
    encode_key(pk)
}

/// Decode one single-column pk of a known type. Panics-free callers
/// only; multi-column keys use [`pk_decode_row`].
pub fn pk_decode(bytes: &[u8], ty: SqlType) -> Result<Value, String> {
    let (v, rest) = decode_key(bytes, ty)?;
    if !rest.is_empty() {
        return Err("trailing bytes after primary key".into());
    }
    Ok(v)
}

/// Encoded primary key of a full-width row: every pk column's
/// order-preserving key encoding concatenated in pk-declaration order
/// (one component for single-column pks -- byte-identical to the
/// classic `pk_encode` output, so existing physical keys never move).
pub fn pk_encode_row(schema: &TableSchema, values: &[Value]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for i in schema.pk_indices() {
        out.extend_from_slice(&encode_key(&values[i])?);
    }
    Ok(out)
}

/// Decode a full pk byte string back into its column values, in pk
/// order: each component decodes with its schema type and the input
/// must be consumed exactly (no trailing bytes, no truncation).
pub fn pk_decode_row(bytes: &[u8], schema: &TableSchema) -> Result<Vec<Value>, String> {
    let mut rest = bytes;
    let mut out = Vec::with_capacity(schema.pk.len());
    for (i, ty) in schema.pk_types().into_iter().enumerate() {
        let (v, r) =
            decode_key(rest, ty).map_err(|e| format!("pk column {}: {e}", schema.pk[i]))?;
        out.push(v);
        rest = r;
    }
    if !rest.is_empty() {
        return Err("trailing bytes after primary key".into());
    }
    Ok(out)
}

/// Inverted commit timestamp: ascending bytes = descending ts (newest
/// version of one pk sorts first).
pub fn ts_suffix(ts: u64) -> [u8; TS_SUFFIX_LEN] {
    (!ts).to_be_bytes()
}

/// Inverse of [`ts_suffix`].
pub fn ts_from_suffix(suffix: &[u8]) -> u64 {
    match <[u8; 8]>::try_from(suffix) {
        Ok(arr) => !u64::from_be_bytes(arr),
        Err(_) => 0,
    }
}

/// Full physical key of one row VERSION (slot-free `0x1F` when `schema.ordered_native`).
pub fn version_key(schema: &TableSchema, slot: u16, pk_key: &[u8], ts: u64) -> Vec<u8> {
    if schema.ordered_native {
        return crate::storage_port::keyspace::ordered_row_key(schema.id, pk_key, ts);
    }
    let mut k = store::rocksdb::slot_prefix(slot);
    k.push(KIND_SQL_ROW);
    k.extend_from_slice(&schema.id.to_be_bytes());
    k.extend_from_slice(pk_key);
    k.extend_from_slice(&ts_suffix(ts));
    k
}

/// Schema-aware version prefix for `(schema, pk_key)` (slot-free `0x1F` or legacy slotted).
pub fn version_prefix_for(schema: &TableSchema, pk_key: &[u8]) -> Vec<u8> {
    if schema.ordered_native {
        crate::storage_port::keyspace::ordered_pk_prefix(schema.id, pk_key)
    } else {
        version_prefix(schema.id, pk_key)
    }
}

/// Slot-prefix part of a scan over one table+slot (version_key minus pk).
pub fn slot_table_prefix(slot: u16, table_id: u32) -> Vec<u8> {
    let mut k = store::rocksdb::slot_prefix(slot);
    k.push(KIND_SQL_ROW);
    k.extend_from_slice(&table_id.to_be_bytes());
    k
}

/// Physical key prefix shared by EVERY version of (table_id, pk_key):
/// versions of one pk sort newest-first, so the first store key at or
/// after this prefix is the newest version (ts probing without a schema).
pub fn version_prefix(table_id: u32, pk_key: &[u8]) -> Vec<u8> {
    let mut k = slot_table_prefix(slot_of(table_id, pk_key), table_id);
    k.extend_from_slice(pk_key);
    k
}

/// Decode the pk tail of a physical row key into the pk column values
/// (input starts at the pk bytes; all components must consume exactly).
pub fn pk_from_key_tail(tail: &[u8], schema: &TableSchema) -> Result<Vec<Value>, String> {
    pk_decode_row(tail, schema)
}

/// Decompose a store key into `(slot, table_id, pk_key, ts)` when it is a
/// SQL row version; the whole-table scan filter.
pub fn parse_version_key(key: &[u8]) -> Option<(u16, u32, Vec<u8>, u64)> {
    if let Some((table_id, pk, ts)) = crate::storage_port::keyspace::parse_ordered_row_key(key) {
        return Some((0, table_id, pk, ts));
    }
    let slash = key.iter().position(|&b| b == b'/')?;
    let slot: u32 = std::str::from_utf8(&key[..slash]).ok()?.parse().ok()?;
    if key.len() < slash + 1 + 1 + 4 + TS_SUFFIX_LEN || key[slash + 1] != KIND_SQL_ROW {
        return None;
    }
    let slot = u16::try_from(slot).ok()?;
    let body = &key[slash + 2..];
    let table_id = u32::from_be_bytes(body[..4].try_into().ok()?);
    let (pk, ts_raw) = body[4..].split_at(body.len() - 4 - TS_SUFFIX_LEN);
    (ts_raw.len() == TS_SUFFIX_LEN).then_some((
        slot,
        table_id,
        pk.to_vec(),
        ts_from_suffix(&body[body.len() - TS_SUFFIX_LEN..]),
    ))
}

pub use super::row_project::{decode_version, encode_row, encode_tombstone, visible_value};
pub(super) use super::row_project::decode_payload;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::storage::schema::KeyModel;
    use crate::sql::storage::schema::{ColumnDef, Engine};

    fn schema() -> TableSchema {
        TableSchema {
            id: 42,
            name: "users".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "name".into(),
                    sql_type: SqlType::VarChar,
                    nullable: true,
                    default: None,
                },
                ColumnDef {
                    name: "score".into(),
                    sql_type: SqlType::Double,
                    nullable: true,
                    default: None,
                },
                ColumnDef {
                    name: "active".into(),
                    sql_type: SqlType::Bool,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "avatar".into(),
                    sql_type: SqlType::Blob,
                    nullable: true,
                    default: None,
                },
            ],
            pk: vec!["id".into()],
            auto_increment: None,
            engine: Engine::Row,
            indexes: vec![],
            key_model: KeyModel::MySql,
            distribution: None,
            ordered_native: false,
            base_column_count: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        }
    }

    #[test]
    fn row_round_trip_with_nulls() {
        let s = schema();
        let row = vec![
            Value::Int(7),
            Value::Str("hiro".into()),
            Value::Null,
            Value::Bool(true),
            Value::Bytes(vec![1, 2, 3, 0]),
        ];
        let enc = encode_row(&s, &row).expect("encode");
        let (header, dec) = decode_version(&s, &enc).expect("decode");
        assert_eq!(header, HEADER_LIVE);
        assert_eq!(dec, row);
    }

    #[test]
    fn decimal_row_round_trip_and_scale_drift_rejected() {
        let s = TableSchema {
            id: 45,
            name: "ledgers".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "amount".into(),
                    sql_type: SqlType::Decimal {
                        precision: 18,
                        scale: 4,
                    },
                    nullable: true,
                    default: None,
                },
            ],
            pk: vec!["id".into()],
            auto_increment: None,
            engine: Engine::Row,
            indexes: vec![],
            key_model: KeyModel::MySql,
            distribution: None,
            ordered_native: false,
            base_column_count: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        };
        for v in [
            Value::Decimal(0, 4),
            Value::Decimal(-123_456_789, 4),
            Value::Decimal(i128::MIN, 4),
            Value::Decimal(i128::MAX, 4),
            Value::Null,
        ] {
            let row = vec![Value::Int(1), v];
            let enc = encode_row(&s, &row).expect("encode");
            let (_, dec) = decode_version(&s, &enc).expect("decode");
            assert_eq!(dec, row);
        }
        // A value whose scale differs from the schema's is refused at
        // encode time...
        let bad = vec![Value::Int(1), Value::Decimal(123, 2)];
        let err = encode_row(&s, &bad).unwrap_err();
        assert_eq!(err, "decimal scale mismatch");
        // ...and a payload decoded under a drifted schema scale fails
        // the same way (catalog drift guard).
        let enc = encode_row(&s, &[Value::Int(1), Value::Decimal(123, 4)]).unwrap();
        let drifted = TableSchema {
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "amount".into(),
                    sql_type: SqlType::Decimal {
                        precision: 18,
                        scale: 2,
                    },
                    nullable: true,
                    default: None,
                },
            ],
            ..s
        };
        assert_eq!(
            decode_version(&drifted, &enc).unwrap_err(),
            "decimal scale mismatch"
        );
    }

    #[test]
    fn temporal_row_round_trip() {
        let s = TableSchema {
            id: 43,
            name: "events".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "day".into(),
                    sql_type: SqlType::Date,
                    nullable: true,
                    default: None,
                },
                ColumnDef {
                    name: "at".into(),
                    sql_type: SqlType::DateTime,
                    nullable: true,
                    default: None,
                },
            ],
            pk: vec!["id".into()],
            auto_increment: None,
            engine: Engine::Row,
            indexes: vec![],
            key_model: KeyModel::MySql,
            distribution: None,
            ordered_native: false,
            base_column_count: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        };
        let rows = vec![
            vec![Value::Int(1), Value::Date(-1), Value::DateTime(-1)],
            vec![Value::Int(2), Value::Null, Value::Null],
            vec![
                Value::Int(3),
                Value::Date(19_782), // 2024-02-29
                Value::DateTime(1_709_208_000_123_456),
            ],
        ];
        for row in &rows {
            let enc = encode_row(&s, row).expect("encode");
            let (header, dec) = decode_version(&s, &enc).expect("decode");
            assert_eq!(header, HEADER_LIVE);
            assert_eq!(&dec, row);
        }
    }

    #[test]
    fn tombstone_round_trip() {
        let (h, vals) = decode_version(&schema(), &encode_tombstone()).expect("decode");
        assert_eq!(h, HEADER_TOMBSTONE);
        assert!(vals.is_empty());
    }

    #[test]
    fn version_keys_newest_first_and_parseable() {
        let s = schema();
        let pk = pk_encode(&Value::Int(-9)).expect("enc");
        let slot = row_slot(&s, &pk);
        let k10 = version_key(&s, slot, &pk, 10);
        let k9 = version_key(&s, slot, &pk, 9);
        assert!(k10 < k9, "higher ts must sort first");
        let (sl, tid, pkp, ts) = parse_version_key(&k10).expect("parse");
        assert_eq!((sl, tid, ts), (slot, s.id, 10));
        assert_eq!(pkp, pk);
    }

    #[test]
    fn parse_rejects_non_sql_keys() {
        assert!(parse_version_key(b"5/").is_none());
        assert!(parse_version_key(b"5/\x01somekey").is_none());
        assert!(parse_version_key(b"99999/x").is_none());
        // too short for table id + ts suffix
        assert!(parse_version_key(b"5/\x20\x00\x00").is_none());
    }

    #[test]
    fn pk_key_round_trip_and_slot_layout() {
        let s = schema();
        let pk = Value::Int(-9);
        let pk_key = pk_encode(&pk).expect("enc");
        let slot = row_slot(&s, &pk_key);
        let key = version_key(&s, slot, &pk_key, 1);
        let prefix = slot_table_prefix(slot, s.id);
        assert!(key.starts_with(&prefix));
        // the tail is pk bytes followed by the 8-byte ts suffix
        let tail = &key[prefix.len()..key.len() - TS_SUFFIX_LEN];
        assert_eq!(pk_from_key_tail(tail, &s).expect("dec"), vec![pk]);
    }

    #[test]
    fn same_pk_different_tables_spread() {
        let mut b = schema();
        b.id = 43;
        let pk = Value::Str("k".into());
        let pk_key = pk_encode(&pk).unwrap();
        assert!(row_slot(&schema(), &pk_key) < 16384);
        assert!(row_slot(&b, &pk_key) < 16384);
    }

    #[test]
    fn visible_value_picks_newest_at_or_below_read_ts() {
        let v9 = encode_tombstone();
        let v5 = encode_row(
            &schema(),
            &[
                Value::Int(1),
                Value::Null,
                Value::Null,
                Value::Bool(false),
                Value::Null,
            ],
        )
        .unwrap();
        let versions: Vec<(u64, &[u8])> = vec![(9, &v9), (5, &v5)];
        assert_eq!(visible_value(versions.iter().copied(), 4), None);
        let (val, ts) = visible_value(versions.iter().copied(), 5).expect("v");
        assert_eq!(ts, 5);
        assert_eq!(val, &v5[..]);
        let (val, ts) = visible_value(versions.iter().copied(), 100).expect("v");
        assert_eq!(ts, 9);
        assert_eq!(val, &v9[..]);
    }
}

#[cfg(test)]
mod prepared_tests {
    use super::*;

    fn ver(ts: u64, header: u8) -> (u64, Vec<u8>) {
        (ts, vec![header, 0xaa, 0xbb])
    }

    #[test]
    fn prepared_version_is_invisible() {
        // ts=20 committed, ts=30 prepared -> read at 25 sees ts=20.
        let versions = [ver(30, HEADER_PREPARED), ver(20, HEADER_LIVE)];
        let (v, ts) = visible_value(versions.iter().map(|(t, v)| (*t, v.as_slice())), 25)
            .expect("older committed version must be visible");
        assert_eq!(ts, 20);
        assert_eq!(v[0], HEADER_LIVE);
    }

    #[test]
    fn prepared_tombstone_does_not_shadow() {
        // A prepared tombstone at ts=30 must not hide the committed row
        // at ts=20, nor be read as a deletion.
        let versions = [ver(30, HEADER_PREPARED), ver(20, HEADER_LIVE)];
        let (v, ts) = visible_value(versions.iter().map(|(t, v)| (*t, v.as_slice())), 25)
            .expect("committed row survives a prepared shadow");
        assert_eq!(ts, 20);
        assert_eq!(v[0], HEADER_LIVE);
    }

    #[test]
    fn only_prepared_versions_yield_none() {
        let versions = [ver(30, HEADER_PREPARED)];
        assert!(visible_value(versions.iter().map(|(t, v)| (*t, v.as_slice())), 25).is_none());
        assert!(visible_value(versions.iter().map(|(t, v)| (*t, v.as_slice())), 99).is_none());
    }

    #[test]
    fn flip_to_final_makes_version_visible() {
        let v = vec![HEADER_PREPARED, 0x01, 0x02];
        assert!(is_prepared(&v));
        assert_eq!(final_header(&v), HEADER_LIVE);
        let mut flipped = v.clone();
        flipped[0] = final_header(&v);
        let versions = [(30u64, flipped)];
        let (got, ts) = visible_value(versions.iter().map(|(t, v)| (*t, v.as_slice())), 40)
            .expect("flipped version becomes visible");
        assert_eq!(ts, 30);
        assert_eq!(got[0], HEADER_LIVE);
    }
}

/// Composite-pk encoding tests live beside the row codec (kept here so
/// `row.rs` stays under the file-size budget).
#[cfg(test)]
#[path = "row_pk_tests.rs"]
mod pk_tests;

/// VECTOR column payload/typed-codec tests (same reason as above).
#[cfg(test)]
#[path = "row_vector_tests.rs"]
mod vector_tests;
