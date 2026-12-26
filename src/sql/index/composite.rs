//! Multi-column order-preserving index key codec (03-1).
//!
//! Physical namespace isolation:
//! - Plain single-column ASC non-partial indexes keep `ns_id = col_pos as u32`
//!   (`< COMPOSITE_INDEX_NS_BIT`) for 100% backward compatibility.
//! - Multi-column, DESC, partial (`WHERE`), or sibling indexes use
//!   `ns_id = COMPOSITE_INDEX_NS_BIT | index_id`, guaranteeing zero collisions
//!   when multiple indexes share a leading column.

use crate::sql::storage::schema::{IndexColDef, IndexDef, SqlType, TableSchema, Value};

use super::IndexRef;

/// High bit distinguishing `index_id`-scoped namespaces from legacy `col_pos` ones.
pub const COMPOSITE_INDEX_NS_BIT: u32 = 1 << 31;

/// Physical `u32` namespace discriminator for an [`IndexDef`].
pub fn index_ns_id(schema: &TableSchema, def: &IndexDef) -> u32 {
    if def.uses_index_id_ns() {
        COMPOSITE_INDEX_NS_BIT | def.id
    } else {
        schema.column_index(&def.column).unwrap_or(0) as u32
    }
}

/// Physical `u32` namespace discriminator for an [`IndexRef`].
pub fn index_ns_id_ref(schema: &TableSchema, index: &IndexRef) -> Result<u32, String> {
    if index.uses_index_id_ns() {
        Ok(COMPOSITE_INDEX_NS_BIT | index.id)
    } else {
        Ok(super::column_pos(schema, index)? as u32)
    }
}

/// Self-delimiting, byte-order-preserving encoding of ONE column value with direction.
///
/// Prefix-free ASC layout (so bitwise inversion strictly preserves DESC order):
/// - `Null` -> `[0x00]`
/// - `Bool` -> `[0x01, 0|1]`
/// - `Int`/`Date`/`DateTime` -> `[0x01] ++ (v ^ SIGN_BIT).to_be_bytes()`
/// - `Double` -> `[0x01] ++ total_order_f64_bits(v).to_be_bytes()`
/// - `Decimal(m, _)` -> `[0x01] ++ (m ^ SIGN_BIT_128).to_be_bytes()`
/// - `Str`/`Bytes` -> `[0x01] ++ escape_00(bytes) ++ [0x00, 0x00]`
///
/// Append the ASC order-preserving encoding of one column value directly into `out`.
pub fn append_col_part_asc(value: &Value, out: &mut Vec<u8>) -> Result<(), String> {
    match value {
        Value::Null => out.push(0x00),
        Value::Bool(b) => {
            out.push(0x01);
            out.push(u8::from(*b));
        }
        Value::Int(i) | Value::Date(i) | Value::DateTime(i) => {
            out.push(0x01);
            let ordered = (*i as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Double(d) => {
            out.push(0x01);
            let norm = if *d == 0.0 { 0.0 } else { *d };
            let bits = norm.to_bits();
            let ordered = if (bits >> 63) != 0 { !bits } else { bits ^ (1u64 << 63) };
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Decimal(m, _) => {
            out.push(0x01);
            let ordered = (*m as u128) ^ (1u128 << 127);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Str(s) => {
            out.push(0x01);
            escape_bytes_into(s.as_bytes(), out);
            out.extend_from_slice(&[0x00, 0x00]);
        }
        Value::Bytes(b) => {
            out.push(0x01);
            escape_bytes_into(b, out);
            out.extend_from_slice(&[0x00, 0x00]);
        }
        Value::Vector(_) => {
            return Err("VECTOR columns cannot be encoded into B-tree index keys".into())
        }
    }
    Ok(())
}

pub fn encode_col_part(value: &Value, asc: bool) -> Result<Vec<u8>, String> {
    let mut raw = Vec::with_capacity(16);
    append_col_part_asc(value, &mut raw)?;
    if !asc {
        invert_bytes(&mut raw);
    }
    Ok(raw)
}

/// Encode a `LIKE 'prefix%'` byte range `[lower, upper)` for one string/bytes column.
pub fn encode_like_prefix_bounds(prefix: &[u8], asc: bool) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut raw = Vec::with_capacity(prefix.len() * 2 + 2);
    raw.push(0x01);
    escape_bytes_into(prefix, &mut raw);
    if !asc {
        invert_bytes(&mut raw);
    }
    let upper = crate::storage_port::keyspace::prefix_upper_bound(&raw);
    (raw, upper)
}

fn escape_bytes_into(src: &[u8], out: &mut Vec<u8>) {
    for &b in src {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
}

fn invert_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = !*b;
    }
}

/// Decode ONE column value encoded by [`encode_col_part`], returning `(value, rest)`.
pub fn decode_col_part(
    bytes: &[u8],
    sql_type: SqlType,
    asc: bool,
) -> Result<(Value, &[u8]), String> {
    let byte = |b: u8| if asc { b } else { !b };
    let (&tag_raw, rest) = bytes.split_first().ok_or("empty composite key part")?;
    let tag = byte(tag_raw);
    if tag == 0x00 {
        return Ok((Value::Null, rest));
    }
    if tag != 0x01 {
        return Err(format!("invalid composite key tag 0x{tag:02x}"));
    }
    match sql_type {
        SqlType::Bool => {
            let (&b, tail) = rest.split_first().ok_or("truncated bool part")?;
            Ok((Value::Bool(byte(b) != 0), tail))
        }
        SqlType::Int | SqlType::Date | SqlType::DateTime => {
            if rest.len() < 8 {
                return Err("truncated int part".into());
            }
            let mut arr = [0u8; 8];
            for (i, &b) in rest[..8].iter().enumerate() {
                arr[i] = byte(b);
            }
            let v = (u64::from_be_bytes(arr) ^ (1u64 << 63)) as i64;
            let val = match sql_type {
                SqlType::Date => Value::Date(v),
                SqlType::DateTime => Value::DateTime(v),
                _ => Value::Int(v),
            };
            Ok((val, &rest[8..]))
        }
        SqlType::Double => {
            if rest.len() < 8 {
                return Err("truncated double part".into());
            }
            let mut arr = [0u8; 8];
            for (i, &b) in rest[..8].iter().enumerate() {
                arr[i] = byte(b);
            }
            let ordered = u64::from_be_bytes(arr);
            let bits = if (ordered >> 63) != 0 {
                ordered ^ (1u64 << 63)
            } else {
                !ordered
            };
            Ok((Value::Double(f64::from_bits(bits)), &rest[8..]))
        }
        SqlType::Decimal { scale, .. } => {
            if rest.len() < 16 {
                return Err("truncated decimal part".into());
            }
            let mut arr = [0u8; 16];
            for (i, &b) in rest[..16].iter().enumerate() {
                arr[i] = byte(b);
            }
            let v = (u128::from_be_bytes(arr) ^ (1u128 << 127)) as i128;
            Ok((Value::Decimal(v, scale), &rest[16..]))
        }
        SqlType::VarChar | SqlType::Blob => {
            let mut decoded = Vec::new();
            let mut i = 0usize;
            while i < rest.len() {
                let b = byte(rest[i]);
                if b == 0x00 {
                    if i + 1 >= rest.len() {
                        return Err("truncated escaped string terminator".into());
                    }
                    let next = byte(rest[i + 1]);
                    if next == 0x00 {
                        let tail = &rest[i + 2..];
                        let val = if sql_type == SqlType::VarChar {
                            Value::Str(String::from_utf8(decoded).map_err(|e| e.to_string())?)
                        } else {
                            Value::Bytes(decoded)
                        };
                        return Ok((val, tail));
                    } else if next == 0xFF {
                        decoded.push(0x00);
                        i += 2;
                        continue;
                    } else {
                        return Err(format!("invalid escape byte 0x{next:02x}"));
                    }
                }
                decoded.push(b);
                i += 1;
            }
            Err("unterminated composite string/blob key".into())
        }
        SqlType::Vector { .. } => Err("VECTOR cannot be decoded from index key".into()),
    }
}

/// Evaluate one index column (plain column or SQL expression) on `values`.
pub fn eval_index_col(
    schema: &TableSchema,
    col: &IndexColDef,
    values: &[Value],
) -> Result<Value, String> {
    if let Some(expr_sql) = &col.expr_sql {
        return super::partial::eval_index_expr(schema, expr_sql, values);
    }
    let pos = schema
        .column_index(&col.name)
        .ok_or_else(|| format!("index column '{}' missing from table", col.name))?;
    Ok(values[pos].clone())
}

/// Self-delimiting, type-tagged encoding for an expression-index key part so
/// decoding/skipping needs no fixed column `SqlType`.
pub fn encode_col_part_for(col: &IndexColDef, value: &Value) -> Result<Vec<u8>, String> {
    if col.expr_sql.is_none() {
        return encode_col_part(value, col.asc);
    }
    let mut raw = Vec::with_capacity(16);
    match value {
        Value::Null => raw.push(0x00),
        Value::Bool(b) => {
            raw.push(0x02);
            raw.push(u8::from(*b));
        }
        Value::Int(i) | Value::Date(i) | Value::DateTime(i) => {
            raw.push(0x03);
            let ordered = (*i as u64) ^ (1u64 << 63);
            raw.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Double(d) => {
            raw.push(0x04);
            let norm = if *d == 0.0 { 0.0 } else { *d };
            let bits = norm.to_bits();
            let ordered = if (bits >> 63) != 0 {
                !bits
            } else {
                bits ^ (1u64 << 63)
            };
            raw.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Decimal(m, scale) => {
            raw.push(0x05);
            raw.push(*scale);
            let ordered = (*m as u128) ^ (1u128 << 127);
            raw.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Str(s) => {
            raw.push(0x06);
            escape_bytes_into(s.as_bytes(), &mut raw);
            raw.extend_from_slice(&[0x00, 0x00]);
        }
        Value::Bytes(b) => {
            raw.push(0x07);
            escape_bytes_into(b, &mut raw);
            raw.extend_from_slice(&[0x00, 0x00]);
        }
        Value::Vector(_) => {
            return Err("VECTOR values cannot be encoded into B-tree index keys".into())
        }
    }
    if !col.asc {
        invert_bytes(&mut raw);
    }
    Ok(raw)
}

fn decode_expr_col_part(bytes: &[u8], asc: bool) -> Result<(Value, &[u8]), String> {
    let byte = |b: u8| if asc { b } else { !b };
    let (&tag_raw, rest) = bytes.split_first().ok_or("empty expr key part")?;
    let tag = byte(tag_raw);
    match tag {
        0x00 => Ok((Value::Null, rest)),
        0x02 => {
            let (&b, tail) = rest.split_first().ok_or("truncated expr bool")?;
            Ok((Value::Bool(byte(b) != 0), tail))
        }
        0x03 => {
            if rest.len() < 8 {
                return Err("truncated expr int".into());
            }
            let mut arr = [0u8; 8];
            for (i, &b) in rest[..8].iter().enumerate() {
                arr[i] = byte(b);
            }
            let v = (u64::from_be_bytes(arr) ^ (1u64 << 63)) as i64;
            Ok((Value::Int(v), &rest[8..]))
        }
        0x04 => {
            if rest.len() < 8 {
                return Err("truncated expr double".into());
            }
            let mut arr = [0u8; 8];
            for (i, &b) in rest[..8].iter().enumerate() {
                arr[i] = byte(b);
            }
            let ordered = u64::from_be_bytes(arr);
            let bits = if (ordered >> 63) != 0 {
                ordered ^ (1u64 << 63)
            } else {
                !ordered
            };
            Ok((Value::Double(f64::from_bits(bits)), &rest[8..]))
        }
        0x05 => {
            if rest.len() < 17 {
                return Err("truncated expr decimal".into());
            }
            let scale = byte(rest[0]);
            let mut arr = [0u8; 16];
            for (i, &b) in rest[1..17].iter().enumerate() {
                arr[i] = byte(b);
            }
            let v = (u128::from_be_bytes(arr) ^ (1u128 << 127)) as i128;
            Ok((Value::Decimal(v, scale), &rest[17..]))
        }
        0x06 | 0x07 => {
            let mut decoded = Vec::new();
            let mut i = 0usize;
            while i < rest.len() {
                let b = byte(rest[i]);
                if b == 0x00 {
                    if i + 1 >= rest.len() {
                        return Err("truncated expr string".into());
                    }
                    let next = byte(rest[i + 1]);
                    if next == 0x00 {
                        let tail = &rest[i + 2..];
                        let val = if tag == 0x06 {
                            Value::Str(String::from_utf8(decoded).map_err(|e| e.to_string())?)
                        } else {
                            Value::Bytes(decoded)
                        };
                        return Ok((val, tail));
                    } else if next == 0xFF {
                        decoded.push(0x00);
                        i += 2;
                        continue;
                    }
                    return Err(format!("invalid expr escape 0x{next:02x}"));
                }
                decoded.push(b);
                i += 1;
            }
            Err("unterminated expr string key".into())
        }
        other => Err(format!("invalid expr key tag 0x{other:02x}")),
    }
}

/// Encode all columns of an index for `values`.
pub fn encode_composite_values(
    schema: &TableSchema,
    cols: &[IndexColDef],
    values: &[Value],
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for col in cols {
        let val = eval_index_col(schema, col, values)?;
        out.extend_from_slice(&encode_col_part_for(col, &val)?);
    }
    Ok(out)
}

/// Decode all columns of a composite index from `tail`, returning `(values, remaining_pk_bytes)`.
pub fn decode_composite_values<'a>(
    schema: &TableSchema,
    cols: &[IndexColDef],
    mut tail: &'a [u8],
) -> Result<(Vec<Value>, &'a [u8]), String> {
    let mut out = Vec::with_capacity(cols.len());
    for col in cols {
        if col.expr_sql.is_some() {
            let (val, rest) = decode_expr_col_part(tail, col.asc)?;
            out.push(val);
            tail = rest;
            continue;
        }
        let pos = schema
            .column_index(&col.name)
            .ok_or_else(|| format!("index column '{}' missing from table", col.name))?;
        let ty = schema.columns[pos].sql_type;
        let (val, rest) = decode_col_part(tail, ty, col.asc)?;
        out.push(val);
        tail = rest;
    }
    Ok((out, tail))
}
