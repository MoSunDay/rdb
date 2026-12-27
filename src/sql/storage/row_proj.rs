//! Projected row decoding (`T03`): skips unreferenced columns in O(1) using
//! fixed type widths or 4-byte length prefixes without UTF-8 validation or
//! heap allocation, and stops decoding immediately past the last needed column.

use crate::sql::storage::row::{
    decode_payload, decode_version, HEADER_LIVE, HEADER_LIVE_VERSIONED, HEADER_TOMBSTONE,
};
use crate::sql::storage::schema::{SqlType, TableSchema, Value};

/// Advance past one non-NULL encoded column payload without allocating or
/// validating UTF-8.
pub fn skip_payload(rest: &[u8], ty: SqlType) -> Result<&[u8], String> {
    let need = match ty {
        SqlType::Bool => 1,
        SqlType::Int | SqlType::Double | SqlType::Date | SqlType::DateTime => 8,
        SqlType::Decimal { .. } => 17,
        SqlType::VarChar | SqlType::Blob => {
            if rest.len() < 4 {
                return Err("varlen payload truncated".into());
            }
            let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            let total = 4usize
                .checked_add(len)
                .ok_or_else(|| "varlen payload length overflow".to_string())?;
            if rest.len() < total {
                return Err("varlen payload shorter than length".into());
            }
            return Ok(&rest[total..]);
        }
        SqlType::Vector { dim } => {
            let need = 4usize.saturating_mul(dim as usize);
            if need == 0 || rest.len() < need {
                return Err("vector payload truncated".into());
            }
            need
        }
    };
    rest.get(need..)
        .ok_or_else(|| "fixed-width payload truncated".to_string())
}

/// Decode only the columns where `needed[i] == true`, writing `Value::Null`
/// into unmasked slots so column ordinals stay 100% aligned with `schema`.
///
/// Falls back to full [`decode_version`] when `needed` covers every column.
pub fn decode_version_projected(
    schema: &TableSchema,
    bytes: &[u8],
    needed: &[bool],
) -> Result<(u8, Vec<Value>), String> {
    let n = schema.columns.len();
    if needed.len() != n || needed.iter().all(|&b| b) {
        return decode_version(schema, bytes);
    }
    let Some((&header, rest)) = bytes.split_first() else {
        return Err("empty row version".into());
    };
    if header == HEADER_TOMBSTONE {
        return Ok((header, Vec::new()));
    }
    let (stored_n, payload) = match header {
        HEADER_LIVE => (schema.base_column_count.unwrap_or(n), rest),
        HEADER_LIVE_VERSIONED => {
            if rest.len() < 2 {
                return Err("versioned row missing column count".into());
            }
            (u16::from_be_bytes([rest[0], rest[1]]) as usize, &rest[2..])
        }
        _ => return Err(format!("unknown row version header {header:#x}")),
    };

    let Some(last_needed) = needed.iter().rposition(|&b| b) else {
        return Ok((HEADER_LIVE, vec![Value::Null; n]));
    };

    let decode_n = stored_n.min(n);
    let bitmap_len = stored_n.div_ceil(8);
    if payload.len() < bitmap_len {
        return Err("row value shorter than null bitmap".into());
    }
    let (bitmap, mut cur) = payload.split_at(bitmap_len);
    let mut values = vec![Value::Null; n];

    let stored_limit = decode_n.min(last_needed + 1);
    for (i, col) in schema.columns.iter().take(stored_limit).enumerate() {
        let is_null = bitmap[i / 8] & (1 << (i % 8)) != 0;
        if is_null {
            continue;
        }
        if needed[i] {
            let (v, r) = decode_payload(cur, col.sql_type)?;
            values[i] = v;
            cur = r;
        } else {
            cur = skip_payload(cur, col.sql_type)?;
        }
    }

    if last_needed >= decode_n {
        for i in decode_n..=last_needed {
            if needed[i] {
                values[i] = crate::sql::storage::schema::eval_column_default(&schema.columns[i])
                    .unwrap_or(Value::Null);
            }
        }
    }

    Ok((HEADER_LIVE, values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::storage::row::{decode_version, encode_row, HEADER_LIVE};
    use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel};

    fn col(name: &str, sql_type: SqlType, nullable: bool) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            sql_type,
            nullable,
            default: None,
        }
    }

    fn wide_schema() -> TableSchema {
        TableSchema {
            id: 42,
            name: "wide".into(),
            columns: vec![
                col("id", SqlType::Int, false),
                col("tag", SqlType::VarChar, false),
                col("flag", SqlType::Bool, false),
                col("payload", SqlType::Blob, true),
                col("score", SqlType::Double, false),
                col(
                    "price",
                    SqlType::Decimal {
                        precision: 10,
                        scale: 2,
                    },
                    false,
                ),
                col("big_json", SqlType::VarChar, true),
            ],
            pk: vec!["id".into()],
            auto_increment: None,
            engine: Engine::Row,
            indexes: Vec::new(),
            key_model: KeyModel::MySql,
            distribution: None,
            ordered_native: true,
            base_column_count: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        }
    }

    #[test]
    fn projected_decode_skips_wide_columns_and_matches_full_decode() {
        let schema = wide_schema();
        let row = vec![
            Value::Int(77),
            Value::Str("alpha".into()),
            Value::Bool(true),
            Value::Bytes(vec![0xAB; 4096]),
            Value::Double(98.5),
            Value::Decimal(12345, 2),
            Value::Str("x".repeat(8192)),
        ];
        let encoded = encode_row(&schema, &row).unwrap();
        let (h_full, full) = decode_version(&schema, &encoded).unwrap();
        assert_eq!(h_full, HEADER_LIVE);
        assert_eq!(full, row);

        // Project only (id, score): skips 4KB Blob and stops before 8KB JSON.
        let mask = [true, false, false, false, true, false, false];
        let (h_proj, proj) = decode_version_projected(&schema, &encoded, &mask).unwrap();
        assert_eq!(h_proj, HEADER_LIVE);
        assert_eq!(proj[0], Value::Int(77));
        assert_eq!(proj[4], Value::Double(98.5));
        for i in [1, 2, 3, 5, 6] {
            assert_eq!(proj[i], Value::Null);
        }

        // Empty mask (COUNT(*) zero-decode): returns HEADER_LIVE with zero column parses.
        let empty = [false; 7];
        let (h_empty, empty_vals) = decode_version_projected(&schema, &encoded, &empty).unwrap();
        assert_eq!(h_empty, HEADER_LIVE);
        assert!(empty_vals.iter().all(|v| matches!(v, Value::Null)));
    }
}
