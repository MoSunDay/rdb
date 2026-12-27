//! Value <-> bytes codecs for SQL rows and index entries.
//!
//! Two encodings exist:
//! - **key encoding**: order-preserving (signed ints flip the sign bit,
//!   doubles use the total-order bit trick) so byte order = value order.
//!   Used inside PK/index key bytes, never self-delimiting (schema drives
//!   the decode).
//! - **payload encoding**: fixed-width fields, lengths for var-length.
//!   Used for row values and index value payloads.
//!
//! Byte-level layouts follow the typed-codec style of `ds/codec.rs`
//! (tag byte + payload), but with SQL-specific kind bytes (0x20/0x21/0x22)
//! that do not collide with the RESP families recorded there.

use crate::sql::storage::schema::{SqlType, Value, MAX_DECIMAL_SCALE};

/// Physical record kinds of the SQL data plane (RESP kinds end at 0x12,
/// 0xFD is the expire index; SQL starts at 0x20).
pub const KIND_SQL_ROW: u8 = 0x20;
pub const KIND_SQL_INDEX: u8 = 0x21;
pub const KIND_SQL_UNIQUE_INDEX: u8 = 0x22;
/// Columnar segment meta — JSON `SegmentMeta` value.
pub const KIND_SQL_SEGMENT: u8 = 0x23;
/// SQL vector-index family (02 doc §4.1): meta record, centroid table,
/// per-centroid SQ8 postings. Derived state like 0x21/0x22 (no ts).
pub const KIND_SQL_VEC_META: u8 = 0x24;
pub const KIND_SQL_VEC_CENTROID: u8 = 0x25;
pub const KIND_SQL_VEC_POSTING: u8 = 0x26;

/// Encode a value with its type tag (self-describing; used for index
/// payloads where the reader may only know the index column type later).
pub fn encode_typed(value: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    match value {
        Value::Null => out.push(0x00),
        Value::Bool(b) => {
            out.push(0x01);
            out.push(*b as u8);
        }
        Value::Int(i) => {
            out.push(0x02);
            out.extend_from_slice(&i.to_be_bytes());
        }
        Value::Double(d) => {
            out.push(0x03);
            out.extend_from_slice(&d.to_bits().to_be_bytes());
        }
        // Fixed-point decimal: scale byte + 16B BE mantissa.
        Value::Decimal(m, s) => {
            out.push(0x08);
            out.push(*s);
            out.extend_from_slice(&m.to_be_bytes());
        }
        Value::Date(i) => {
            out.push(0x06);
            out.extend_from_slice(&i.to_be_bytes());
        }
        Value::DateTime(i) => {
            out.push(0x07);
            out.extend_from_slice(&i.to_be_bytes());
        }
        Value::Str(s) => {
            out.push(0x04);
            out.extend_from_slice(&(s.len() as u32).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        Value::Bytes(b) => {
            out.push(0x05);
            out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            out.extend_from_slice(b);
        }
        // Vector: little-endian f32 array, no length prefix (the tag
        // ends the value; dim is schema metadata elsewhere).
        Value::Vector(v) => {
            out.push(0x09);
            for f in v {
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
    }
    out
}

/// Decode a [`encode_typed`] payload.
#[inline]
fn bytes_array<const N: usize>(raw: &[u8], msg: &str) -> Result<[u8; N], String> {
    raw.try_into().map_err(|_| msg.to_string())
}

pub fn decode_typed(bytes: &[u8]) -> Result<(Value, &[u8]), String> {
    let (tag, rest) = bytes.split_first().ok_or("empty typed value")?;
    match *tag {
        0x00 => Ok((Value::Null, rest)),
        0x01 => {
            let (b, rest) = rest.split_first().ok_or("bool payload truncated")?;
            Ok((Value::Bool(*b != 0), rest))
        }
        0x02 => {
            if rest.len() < 8 {
                return Err("int payload truncated".into());
            }
            let (raw, rest) = rest.split_at(8);
            Ok((
                Value::Int(i64::from_be_bytes(bytes_array::<8>(raw, "int payload truncated")?)),
                rest,
            ))
        }
        0x03 => {
            if rest.len() < 8 {
                return Err("double payload truncated".into());
            }
            let (raw, rest) = rest.split_at(8);
            Ok((
                Value::Double(f64::from_bits(u64::from_be_bytes(bytes_array::<8>(raw, "double payload truncated")?))),
                rest,
            ))
        }
        // Temporal payloads are 8B BE integers (days / micros).
        0x06 => {
            let (raw, rest) = rest.split_at_checked(8).ok_or("date payload truncated")?;
            Ok((
                Value::Date(i64::from_be_bytes(bytes_array::<8>(raw, "date payload truncated")?)),
                rest,
            ))
        }
        // Fixed-point decimal: scale byte + 16B BE mantissa.
        0x08 => {
            let (scale, rest) = rest.split_first().ok_or("decimal scale truncated")?;
            if *scale > MAX_DECIMAL_SCALE {
                return Err(format!("decimal scale {scale} exceeds maximum"));
            }
            let (raw, rest) = rest
                .split_at_checked(16)
                .ok_or("decimal payload truncated")?;
            Ok((
                Value::Decimal(i128::from_be_bytes(bytes_array::<16>(raw, "decimal payload truncated")?), *scale),
                rest,
            ))
        }
        0x07 => {
            let (raw, rest) = rest
                .split_at_checked(8)
                .ok_or("datetime payload truncated")?;
            Ok((
                Value::DateTime(i64::from_be_bytes(bytes_array::<8>(raw, "datetime payload truncated")?)),
                rest,
            ))
        }
        0x04 | 0x05 => {
            if rest.len() < 4 {
                return Err("varlen payload truncated".into());
            }
            let (len_raw, rest) = rest.split_at(4);
            let len = u32::from_be_bytes(bytes_array::<4>(len_raw, "varlen payload truncated")?) as usize;
            if rest.len() < len {
                return Err("varlen payload shorter than length".into());
            }
            let (raw, rest) = rest.split_at(len);
            Ok((
                if *tag == 0x04 {
                    Value::Str(String::from_utf8_lossy(raw).into_owned())
                } else {
                    Value::Bytes(raw.to_vec())
                },
                rest,
            ))
        }
        // Vector: little-endian f32 array with no length prefix, so
        // the value consumes the REST of the input (terminal); empty
        // or non-multiple-of-4 payloads are malformed. The dim is
        // schema metadata, never in the bytes.
        0x09 => {
            if rest.is_empty() || rest.len() % 4 != 0 {
                return Err("vector payload must be a non-empty f32 array".into());
            }
            let vals = rest
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            Ok((Value::Vector(vals), &[]))
        }
        other => Err(format!("unknown typed value tag 0x{other:02x}")),
    }
}

/// Order-preserving key encoding: byte order equals value order (NULL
/// first, then bool/int/double by magnitude, strings bytewise).
pub fn encode_key(value: &Value) -> Result<Vec<u8>, String> {
    Ok(match value {
        Value::Null => vec![0x00],
        Value::Bool(b) => vec![0x01, *b as u8],
        Value::Int(i) => key_int(0x02, *i),
        Value::Date(i) => key_int(0x06, *i),
        Value::DateTime(i) => key_int(0x07, *i),
        // Fixed-width decimal: tag + 16B sign-flipped mantissa. The
        // scale is NOT in the bytes -- key decode is schema-driven
        // (`SqlType::Decimal.scale`), and fixed width means index tails
        // split deterministically without a terminator.
        Value::Decimal(m, _) => key_decimal(*m),
        Value::Double(d) => {
            let bits = d.to_bits();
            // Positive doubles keep the sign bit set (sorts after
            // negatives), negatives invert the rest.
            let ordered = if bits & 0x8000_0000_0000_0000 != 0 {
                !bits
            } else {
                bits | 0x8000_0000_0000_0000
            };
            let mut v = vec![0x03];
            v.extend_from_slice(&ordered.to_be_bytes());
            v
        }
        Value::Str(s) => key_bytes(0x04, s.as_bytes())?,
        Value::Bytes(b) => key_bytes(0x05, b)?,
        // Vectors have no order-preserving encoding (equality-only
        // domain); DDL rejects vector pk/index columns before any
        // key can reach here, so this is a loud invariant, not a
        // silent wrong order.
        Value::Vector(_) => return Err("vector values cannot be key components".into()),
    })
}

/// Var-length key component: tag + escaped bytes + 0x00 terminator.
/// Embedded NULs are ESCAPED order-preservingly (0x00 -> 0x00 0xFF, the
/// FoundationDB tuple trick): every 0x00 in the stream is then either an
/// escape-pair head or the terminator, so concatenated key components
/// (multi-column pks, index value+pk tails) split without ambiguity.
/// Terminators sort below every continuation, so byte order still
/// equals value order across the escape.
fn key_bytes(tag: u8, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut v = Vec::with_capacity(bytes.len() + 2);
    v.push(tag);
    for &b in bytes {
        if b == 0x00 {
            v.push(0x00);
            v.push(0xFF);
        } else {
            v.push(b);
        }
    }
    v.push(0x00);
    Ok(v)
}

/// Fixed-width integer key component (Int/Date/DateTime): tag + 8B BE
/// sign-flipped payload, so byte order equals value order.
fn key_int(tag: u8, i: i64) -> Vec<u8> {
    let mut v = Vec::with_capacity(9);
    v.push(tag);
    v.extend_from_slice(&(i ^ i64::MIN).to_be_bytes());
    v
}

/// Fixed-width decimal key component: tag + 16B BE mantissa with the
/// sign bit flipped, so byte order equals numeric order.
fn key_decimal(m: i128) -> Vec<u8> {
    let mut v = Vec::with_capacity(17);
    v.push(0x08);
    v.extend_from_slice(&(m ^ i128::MIN).to_be_bytes());
    v
}

/// Decode one order-preserving key value of a known type. Returns the value
/// and the remaining bytes (callers chaining fixed-type keys).
pub fn decode_key(bytes: &[u8], ty: SqlType) -> Result<(Value, &[u8]), String> {
    let (tag, rest) = bytes.split_first().ok_or("empty key value")?;
    let (val, rest) = match (*tag, ty) {
        (0x01, SqlType::Bool) => {
            let (b, r) = rest.split_first().ok_or("bool key truncated")?;
            (Value::Bool(*b != 0), r)
        }
        (0x02, SqlType::Int) => {
            let (raw, r) = rest.split_at_checked(8).ok_or("int key truncated")?;
            (
                Value::Int(i64::from_be_bytes(bytes_array::<8>(raw, "int key truncated")?) ^ i64::MIN),
                r,
            )
        }
        // Scale comes from the schema, never the bytes (see
        // `encode_key`): the mantissa alone decides the ordering.
        (0x08, SqlType::Decimal { scale, .. }) => {
            if scale > MAX_DECIMAL_SCALE {
                return Err(format!("decimal scale {scale} exceeds maximum"));
            }
            let (raw, r) = rest.split_at_checked(16).ok_or("decimal key truncated")?;
            (
                Value::Decimal(
                    i128::from_be_bytes(bytes_array::<16>(raw, "decimal key truncated")?) ^ i128::MIN,
                    scale,
                ),
                r,
            )
        }
        (0x06, SqlType::Date) => {
            let (raw, r) = rest.split_at_checked(8).ok_or("date key truncated")?;
            (
                Value::Date(i64::from_be_bytes(bytes_array::<8>(raw, "date key truncated")?) ^ i64::MIN),
                r,
            )
        }
        (0x07, SqlType::DateTime) => {
            let (raw, r) = rest.split_at_checked(8).ok_or("datetime key truncated")?;
            (
                Value::DateTime(i64::from_be_bytes(bytes_array::<8>(raw, "datetime key truncated")?) ^ i64::MIN),
                r,
            )
        }
        (0x03, SqlType::Double) => {
            let (raw, r) = rest.split_at_checked(8).ok_or("double key truncated")?;
            let ordered = u64::from_be_bytes(bytes_array::<8>(raw, "double key truncated")?);
            let bits = if ordered & 0x8000_0000_0000_0000 != 0 {
                ordered & 0x7fff_ffff_ffff_ffff
            } else {
                !ordered
            };
            (Value::Double(f64::from_bits(bits)), r)
        }
        (0x04, SqlType::VarChar) | (0x05, SqlType::Blob) => {
            // Scan for the terminator: a 0x00 followed by 0xFF opens an
            // escaped literal NUL, any other successor ends the value
            // (see `key_bytes`). A missing terminator is malformed for
            // a chained key.
            let mut raw: Vec<u8> = Vec::with_capacity(rest.len());
            let mut i = 0;
            while i < rest.len() {
                if rest[i] != 0x00 {
                    raw.push(rest[i]);
                    i += 1;
                    continue;
                }
                let next = rest.get(i + 1).copied();
                if next == Some(0xFF) {
                    raw.push(0x00); // escaped literal NUL
                    i += 2;
                } else {
                    break; // terminator (or end of input)
                }
            }
            let (_, r) = rest
                .split_at_checked(i)
                .ok_or("varlen key missing terminator")?;
            let (_, r) = r.split_first().ok_or("varlen key missing terminator")?;
            (
                if *tag == 0x04 {
                    Value::Str(String::from_utf8(raw).map_err(|_| "invalid utf8 key")?)
                } else {
                    Value::Bytes(raw)
                },
                r,
            )
        }
        (t, _) => return Err(format!("key tag 0x{t:02x} does not match type {ty:?}")),
    };
    Ok((val, rest))
}

#[cfg(test)]
#[path = "codec_tests.rs"]
mod tests;
