//! Versioned row payload encoding/decoding and MVCC visibility helpers (14-4).

use super::row::{is_prepared, HEADER_LIVE, HEADER_LIVE_VERSIONED, HEADER_TOMBSTONE};
use crate::sql::storage::schema::{SqlType, TableSchema, Value};

/// Encode a live row value: header + null bitmap + typed payloads.
/// Encode a live row value into a caller-provided reusable buffer (`15-1`).
/// Append a live row value directly into `out` without clearing existing prefix bytes (`15-1`).
pub fn encode_row_append(
    schema: &TableSchema,
    values: &[Value],
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if values.len() != schema.columns.len() {
        return Err(format!(
            "row has {} values, schema has {} columns",
            values.len(),
            schema.columns.len()
        ));
    }
    let bitmap_len = schema.columns.len().div_ceil(8);
    if schema.base_column_count.is_some() {
        out.push(HEADER_LIVE_VERSIONED);
        out.extend_from_slice(&(schema.columns.len() as u16).to_be_bytes());
    } else {
        out.push(HEADER_LIVE);
    }
    let bm_start = out.len();
    out.resize(bm_start + bitmap_len, 0u8);
    for (i, (col, val)) in schema.columns.iter().zip(values.iter()).enumerate() {
        if matches!(val, Value::Null) {
            out[bm_start + i / 8] |= 1 << (i % 8);
        } else {
            encode_payload(out, col.sql_type, val)?;
        }
    }
    Ok(())
}

pub fn encode_row_into(
    schema: &TableSchema,
    values: &[Value],
    out: &mut Vec<u8>,
) -> Result<(), String> {
    out.clear();
    if values.len() != schema.columns.len() {
        return Err(format!(
            "row has {} values, schema has {} columns",
            values.len(),
            schema.columns.len()
        ));
    }
    let bitmap_len = schema.columns.len().div_ceil(8);
    if schema.base_column_count.is_some() {
        out.push(HEADER_LIVE_VERSIONED);
        out.extend_from_slice(&(schema.columns.len() as u16).to_be_bytes());
    } else {
        out.push(HEADER_LIVE);
    }
    let bm_start = out.len();
    out.resize(bm_start + bitmap_len, 0u8);
    for (i, (col, val)) in schema.columns.iter().zip(values.iter()).enumerate() {
        if matches!(val, Value::Null) {
            out[bm_start + i / 8] |= 1 << (i % 8);
        } else {
            encode_payload(out, col.sql_type, val)?;
        }
    }
    Ok(())
}

pub fn encode_row(schema: &TableSchema, values: &[Value]) -> Result<Vec<u8>, String> {
    if values.len() != schema.columns.len() {
        return Err(format!(
            "row has {} values, table {} has {} columns",
            values.len(),
            schema.name,
            schema.columns.len()
        ));
    }
    let mut out = Vec::with_capacity(19 + values.len() * 8);
    if schema.base_column_count.is_some() {
        out.push(HEADER_LIVE_VERSIONED);
        out.extend_from_slice(&(values.len() as u16).to_be_bytes());
    } else {
        out.push(HEADER_LIVE);
    }
    for chunk in values.chunks(8) {
        let mut bitmap: u8 = 0;
        for (i, v) in chunk.iter().enumerate() {
            if matches!(v, Value::Null) {
                bitmap |= 1 << i;
            }
        }
        out.push(bitmap);
    }
    for (v, col) in values.iter().zip(&schema.columns) {
        if matches!(v, Value::Null) {
            continue;
        }
        encode_payload(&mut out, col.sql_type, v)?;
    }
    Ok(out)
}

/// Encode a deletion tombstone value.
pub fn encode_tombstone() -> Vec<u8> {
    vec![HEADER_TOMBSTONE]
}

/// Decode a version value into `(header, live row values)`; tombstones
/// return an empty value list.
pub fn decode_version(schema: &TableSchema, bytes: &[u8]) -> Result<(u8, Vec<Value>), String> {
    let Some((&header, rest)) = bytes.split_first() else {
        return Err("empty row version".into());
    };
    if header == HEADER_TOMBSTONE {
        return Ok((header, Vec::new()));
    }
    let (stored_n, payload) = match header {
        HEADER_LIVE => (
            schema.base_column_count.unwrap_or(schema.columns.len()),
            rest,
        ),
        HEADER_LIVE_VERSIONED => {
            if rest.len() < 2 {
                return Err("versioned row missing column count".into());
            }
            (u16::from_be_bytes([rest[0], rest[1]]) as usize, &rest[2..])
        }
        _ => return Err(format!("unknown row version header {header:#x}")),
    };
    let values = decode_row_n(schema, payload, stored_n)?;
    Ok((HEADER_LIVE, values))
}

/// Decode `stored_n` persisted columns and lazily pad trailing ADD COLUMN defaults.
fn decode_row_n(schema: &TableSchema, bytes: &[u8], stored_n: usize) -> Result<Vec<Value>, String> {
    let n = schema.columns.len();
    let decode_n = stored_n.min(n);
    let bitmap_len = stored_n.div_ceil(8);
    if bytes.len() < bitmap_len {
        return Err("row value shorter than null bitmap".into());
    }
    let (bitmap, mut rest) = bytes.split_at(bitmap_len);
    let mut values = Vec::with_capacity(n);
    for (i, col) in schema.columns.iter().take(decode_n).enumerate() {
        if bitmap[i / 8] & (1 << (i % 8)) != 0 {
            values.push(Value::Null);
        } else {
            let (v, r) = decode_payload(rest, col.sql_type)?;
            values.push(v);
            rest = r;
        }
    }
    for col in schema.columns.iter().skip(decode_n) {
        values.push(crate::sql::storage::schema::eval_column_default(col).unwrap_or(Value::Null));
    }
    Ok(values)
}

/// Newest version visible at `read_ts` from an iterator ordered by
/// version key (descending ts). Returns the raw value bytes. Prepared
/// (0x02) versions are SKIPPED: an in-flight 2PC write must stay
/// invisible to every reader until its coordinator decides, so the
/// walk continues to the older committed sibling.
pub fn visible_value<'a, I>(versions: I, read_ts: u64) -> Option<(&'a [u8], u64)>
where
    I: IntoIterator<Item = (u64, &'a [u8])>,
{
    versions
        .into_iter()
        .find(|(ts, v)| *ts <= read_ts && !is_prepared(v))
        .map(|(ts, v)| (v, ts))
}

fn encode_payload(out: &mut Vec<u8>, ty: SqlType, v: &Value) -> Result<(), String> {
    match (ty, v) {
        (SqlType::Bool, Value::Bool(b)) => out.push(*b as u8),
        (SqlType::Int, Value::Int(i)) => out.extend_from_slice(&i.to_be_bytes()),
        (SqlType::Double, Value::Double(d)) => out.extend_from_slice(&d.to_bits().to_be_bytes()),
        // Fixed-point payload: scale byte + 16B BE mantissa. The scale
        // is stored AND checked against the schema: a catalog that
        // drifted (same table, different scale) must fail loudly here
        // rather than silently misreading every stored value.
        (SqlType::Decimal { scale, .. }, Value::Decimal(m, s)) => {
            if *s != scale {
                return Err("decimal scale mismatch".to_string());
            }
            out.push(*s);
            out.extend_from_slice(&m.to_be_bytes());
        }
        // Temporal payloads are 8B BE integers (days / micros).
        (SqlType::Date, Value::Date(i)) => out.extend_from_slice(&i.to_be_bytes()),
        (SqlType::DateTime, Value::DateTime(i)) => out.extend_from_slice(&i.to_be_bytes()),
        (SqlType::VarChar, Value::Str(s)) => {
            out.extend_from_slice(&(s.len() as u32).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        (SqlType::Blob, Value::Bytes(b)) => {
            out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            out.extend_from_slice(b);
        }
        // Vector payload: `dim` little-endian f32s, no length prefix
        // (the schema fixes the width, like the fixed-width scalars).
        // The dimension is checked against the schema here too: a
        // drifted catalog must fail loudly, not misread the row.
        (SqlType::Vector { dim }, Value::Vector(v)) => {
            if v.len() as u64 != u64::from(dim) {
                return Err(format!("vector dimension mismatch: {} != {dim}", v.len()));
            }
            for f in v {
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
        (ty, v) => {
            return Err(format!("value {v:?} does not fit column type {ty:?}"));
        }
    }
    Ok(())
}

pub(crate) fn decode_payload(mut rest: &[u8], ty: SqlType) -> Result<(Value, &[u8]), String> {
    let val = match ty {
        SqlType::Bool => {
            let (b, r) = rest.split_first().ok_or("bool payload truncated")?;
            rest = r;
            Value::Bool(*b != 0)
        }
        SqlType::Int => {
            let (raw, r) = split8(rest, "int")?;
            rest = r;
            let arr: [u8; 8] = raw.try_into().map_err(|_| "int payload truncated".to_string())?;
            Value::Int(i64::from_be_bytes(arr))
        }
        SqlType::Double => {
            let (raw, r) = split8(rest, "double")?;
            rest = r;
            let arr: [u8; 8] = raw.try_into().map_err(|_| "double payload truncated".to_string())?;
            Value::Double(f64::from_bits(u64::from_be_bytes(arr)))
        }
        // Fixed-width 1 + 16 bytes; the stored scale must equal the
        // schema's (see `encode_payload`).
        SqlType::Decimal { scale, .. } => {
            let (s, r) = rest.split_first().ok_or("decimal payload truncated")?;
            if *s != scale {
                return Err("decimal scale mismatch".to_string());
            }
            let (raw, r) = r.split_at_checked(16).ok_or("decimal payload truncated")?;
            rest = r;
            let arr: [u8; 16] = raw.try_into().map_err(|_| "decimal payload truncated".to_string())?;
            Value::Decimal(i128::from_be_bytes(arr), *s)
        }
        SqlType::Date => {
            let (raw, r) = split8(rest, "date")?;
            rest = r;
            let arr: [u8; 8] = raw.try_into().map_err(|_| "date payload truncated".to_string())?;
            Value::Date(i64::from_be_bytes(arr))
        }
        SqlType::DateTime => {
            let (raw, r) = split8(rest, "datetime")?;
            rest = r;
            let arr: [u8; 8] = raw.try_into().map_err(|_| "datetime payload truncated".to_string())?;
            Value::DateTime(i64::from_be_bytes(arr))
        }
        SqlType::VarChar | SqlType::Blob => {
            let (len_bytes, _) = rest.split_at_checked(4).ok_or("varlen payload truncated")?;
            let len_arr: [u8; 4] = len_bytes.try_into().map_err(|_| "varlen payload truncated".to_string())?;
            let len = u32::from_be_bytes(len_arr) as usize;
            if rest.len() < 4 + len {
                return Err("varlen payload shorter than length".into());
            }
            let raw = &rest[4..4 + len];
            rest = &rest[4 + len..];
            if ty == SqlType::VarChar {
                Value::Str(String::from_utf8(raw.to_vec()).map_err(|_| "invalid utf8 in row")?)
            } else {
                Value::Bytes(raw.to_vec())
            }
        }
        // Vector payload: 4*dim little-endian f32s, width from the
        // schema (never stored); DDL keeps dim >= 1, so a zero-width
        // request is a corrupt catalog, not an empty vector.
        SqlType::Vector { dim } => {
            let need = 4 * dim as usize;
            if need == 0 || !need.is_multiple_of(4) || rest.len() < need {
                return Err("vector payload truncated".into());
            }
            let (raw, r) = rest.split_at(need);
            rest = r;
            Value::Vector(
                raw.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect(),
            )
        }
    };
    Ok((val, rest))
}

fn split8<'a>(rest: &'a [u8], what: &str) -> Result<(&'a [u8], &'a [u8]), String> {
    if rest.len() < 8 {
        return Err(format!("{what} payload truncated"));
    }
    Ok(rest.split_at(8))
}

