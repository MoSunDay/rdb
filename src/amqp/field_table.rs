//! AMQP 0-9-1 + RabbitMQ errata FieldValue & FieldTable codec (04-4).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::codec::{
    put_longstr, put_shortstr, put_u16, put_u32, put_u64, read_longstr, read_shortstr, read_u16,
    read_u32, read_u64, read_u8, reader, remaining, take, Reader,
};

/// AMQP 0-9-1 + RabbitMQ errata field-table value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FieldValue {
    Bool(bool),
    I8(i8),
    U8(u8),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    F32(f32),
    F64(f64),
    Decimal(u8, u32),
    LongString(Vec<u8>),
    Array(Vec<FieldValue>),
    Timestamp(u64),
    Table(FieldTable),
    Void,
    ByteArray(Vec<u8>),
}

pub type FieldTable = BTreeMap<String, FieldValue>;

pub fn read_table(r: &mut Reader<'_>) -> Result<FieldTable, String> {
    let byte_len = read_u32(r)? as usize;
    let sub = take(r, byte_len)?;
    let mut sr = reader(sub);
    let mut map = FieldTable::new();
    while remaining(&sr) > 0 {
        let key = read_shortstr(&mut sr)?;
        let val = read_field_value(&mut sr)?;
        map.insert(key, val);
    }
    Ok(map)
}

pub fn put_table(out: &mut Vec<u8>, tbl: &FieldTable) {
    let mut body = Vec::new();
    for (k, v) in tbl {
        put_shortstr(&mut body, k);
        put_field_value(&mut body, v);
    }
    put_u32(out, body.len() as u32);
    out.extend_from_slice(&body);
}

pub fn read_field_value(r: &mut Reader<'_>) -> Result<FieldValue, String> {
    match read_u8(r)? {
        b't' => Ok(FieldValue::Bool(read_u8(r)? != 0)),
        b'b' => Ok(FieldValue::I8(read_u8(r)? as i8)),
        b'B' => Ok(FieldValue::U8(read_u8(r)?)),
        b's' => Ok(FieldValue::I16(read_u16(r)? as i16)),
        b'u' => Ok(FieldValue::U16(read_u16(r)?)),
        b'I' => Ok(FieldValue::I32(read_u32(r)? as i32)),
        b'i' => Ok(FieldValue::U32(read_u32(r)?)),
        b'l' => Ok(FieldValue::I64(read_u64(r)? as i64)),
        b'L' => Ok(FieldValue::U64(read_u64(r)?)),
        b'f' => Ok(FieldValue::F32(f32::from_bits(read_u32(r)?))),
        b'd' => Ok(FieldValue::F64(f64::from_bits(read_u64(r)?))),
        b'D' => Ok(FieldValue::Decimal(read_u8(r)?, read_u32(r)?)),
        b'S' => Ok(FieldValue::LongString(read_longstr(r)?)),
        b'x' => Ok(FieldValue::ByteArray(read_longstr(r)?)),
        b'T' => Ok(FieldValue::Timestamp(read_u64(r)?)),
        b'F' => Ok(FieldValue::Table(read_table(r)?)),
        b'V' => Ok(FieldValue::Void),
        b'A' => {
            let len = read_u32(r)? as usize;
            let mut sr = reader(take(r, len)?);
            let mut items = Vec::new();
            while remaining(&sr) > 0 {
                items.push(read_field_value(&mut sr)?);
            }
            Ok(FieldValue::Array(items))
        }
        tag => Err(format!("unsupported amqp field value tag 0x{tag:02x}")),
    }
}

pub fn put_field_value(out: &mut Vec<u8>, v: &FieldValue) {
    match v {
        FieldValue::Bool(b) => {
            out.push(b't');
            out.push(*b as u8);
        }
        FieldValue::I8(x) => {
            out.push(b'b');
            out.push(*x as u8);
        }
        FieldValue::U8(x) => {
            out.push(b'B');
            out.push(*x);
        }
        FieldValue::I16(x) => {
            out.push(b's');
            put_u16(out, *x as u16);
        }
        FieldValue::U16(x) => {
            out.push(b'u');
            put_u16(out, *x);
        }
        FieldValue::I32(x) => {
            out.push(b'I');
            put_u32(out, *x as u32);
        }
        FieldValue::U32(x) => {
            out.push(b'i');
            put_u32(out, *x);
        }
        FieldValue::I64(x) => {
            out.push(b'l');
            put_u64(out, *x as u64);
        }
        FieldValue::U64(x) => {
            out.push(b'L');
            put_u64(out, *x);
        }
        FieldValue::F32(x) => {
            out.push(b'f');
            put_u32(out, x.to_bits());
        }
        FieldValue::F64(x) => {
            out.push(b'd');
            put_u64(out, x.to_bits());
        }
        FieldValue::Decimal(s, val) => {
            out.push(b'D');
            out.push(*s);
            put_u32(out, *val);
        }
        FieldValue::LongString(b) => {
            out.push(b'S');
            put_longstr(out, b);
        }
        FieldValue::ByteArray(b) => {
            out.push(b'x');
            put_longstr(out, b);
        }
        FieldValue::Timestamp(ts) => {
            out.push(b'T');
            put_u64(out, *ts);
        }
        FieldValue::Table(t) => {
            out.push(b'F');
            put_table(out, t);
        }
        FieldValue::Void => out.push(b'V'),
        FieldValue::Array(items) => {
            out.push(b'A');
            let mut body = Vec::new();
            for item in items {
                put_field_value(&mut body, item);
            }
            put_u32(out, body.len() as u32);
            out.extend_from_slice(&body);
        }
    }
}

pub fn field_as_str(v: &FieldValue) -> Option<String> {
    match v {
        FieldValue::LongString(b) | FieldValue::ByteArray(b) => {
            Some(String::from_utf8_lossy(b).into_owned())
        }
        _ => None,
    }
}

pub fn field_as_u64(v: &FieldValue) -> Option<u64> {
    match *v {
        FieldValue::U8(x) => Some(x as u64),
        FieldValue::I8(x) if x >= 0 => Some(x as u64),
        FieldValue::U16(x) => Some(x as u64),
        FieldValue::I16(x) if x >= 0 => Some(x as u64),
        FieldValue::U32(x) => Some(x as u64),
        FieldValue::I32(x) if x >= 0 => Some(x as u64),
        FieldValue::U64(x) => Some(x),
        FieldValue::I64(x) if x >= 0 => Some(x as u64),
        _ => None,
    }
}
