//! Pure AMQP 0-9-1 binary frame and Basic-properties codec (04-4).

use serde::{Deserialize, Serialize};

pub use super::field_table::{
    field_as_str, field_as_u64, put_field_value, put_table, read_field_value, read_table,
    FieldTable, FieldValue,
};
use super::{FRAME_BODY, FRAME_END, FRAME_HEADER, FRAME_HEARTBEAT, FRAME_METHOD};

/// Decoded AMQP 0-9-1 wire frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Method {
        channel: u16,
        class_id: u16,
        method_id: u16,
        args: Vec<u8>,
    },
    Header {
        channel: u16,
        class_id: u16,
        body_size: u64,
        props: Box<BasicProperties>,
    },
    Body {
        channel: u16,
        payload: Vec<u8>,
    },
    Heartbeat,
}

/// AMQP 0-9-1 Basic content header properties (all 14 standard property bits).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BasicProperties {
    pub content_type: Option<String>,
    pub content_encoding: Option<String>,
    pub headers: Option<FieldTable>,
    pub delivery_mode: Option<u8>,
    pub priority: Option<u8>,
    pub correlation_id: Option<String>,
    pub reply_to: Option<String>,
    pub expiration: Option<String>,
    pub message_id: Option<String>,
    pub timestamp: Option<u64>,
    pub kind: Option<String>,
    pub user_id: Option<String>,
    pub app_id: Option<String>,
    pub cluster_id: Option<String>,
}

/// Cursor over a byte slice for zero-copy AMQP decoding.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

pub fn reader(buf: &[u8]) -> Reader<'_> {
    Reader { buf, pos: 0 }
}

pub fn remaining(r: &Reader<'_>) -> usize {
    r.buf.len().saturating_sub(r.pos)
}

pub fn take<'a>(r: &mut Reader<'a>, n: usize) -> Result<&'a [u8], String> {
    let end = r.pos.checked_add(n).ok_or("amqp decode overflow")?;
    let slice = r.buf.get(r.pos..end).ok_or("truncated amqp frame")?;
    r.pos = end;
    Ok(slice)
}

pub fn read_u8(r: &mut Reader<'_>) -> Result<u8, String> {
    Ok(take(r, 1)?[0])
}
pub fn read_u16(r: &mut Reader<'_>) -> Result<u16, String> {
    take(r, 2)?
        .try_into()
        .map(u16::from_be_bytes)
        .map_err(|_| "truncated amqp u16".to_string())
}
pub fn read_u32(r: &mut Reader<'_>) -> Result<u32, String> {
    take(r, 4)?
        .try_into()
        .map(u32::from_be_bytes)
        .map_err(|_| "truncated amqp u32".to_string())
}
pub fn read_u64(r: &mut Reader<'_>) -> Result<u64, String> {
    take(r, 8)?
        .try_into()
        .map(u64::from_be_bytes)
        .map_err(|_| "truncated amqp u64".to_string())
}

pub fn read_shortstr(r: &mut Reader<'_>) -> Result<String, String> {
    let n = read_u8(r)? as usize;
    let bytes = take(r, n)?;
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

pub fn read_longstr(r: &mut Reader<'_>) -> Result<Vec<u8>, String> {
    let n = read_u32(r)? as usize;
    Ok(take(r, n)?.to_vec())
}

pub fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}
pub fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}
pub fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}
pub fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

pub fn put_shortstr(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let n = bytes.len().min(255);
    out.push(n as u8);
    out.extend_from_slice(&bytes[..n]);
}

pub fn put_longstr(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

pub fn decode_properties(r: &mut Reader<'_>) -> Result<BasicProperties, String> {
    let flags = read_u16(r)?;
    let mut p = BasicProperties::default();
    if flags & 0x8000 != 0 {
        p.content_type = Some(read_shortstr(r)?);
    }
    if flags & 0x4000 != 0 {
        p.content_encoding = Some(read_shortstr(r)?);
    }
    if flags & 0x2000 != 0 {
        p.headers = Some(read_table(r)?);
    }
    if flags & 0x1000 != 0 {
        p.delivery_mode = Some(read_u8(r)?);
    }
    if flags & 0x0800 != 0 {
        p.priority = Some(read_u8(r)?);
    }
    if flags & 0x0400 != 0 {
        p.correlation_id = Some(read_shortstr(r)?);
    }
    if flags & 0x0200 != 0 {
        p.reply_to = Some(read_shortstr(r)?);
    }
    if flags & 0x0100 != 0 {
        p.expiration = Some(read_shortstr(r)?);
    }
    if flags & 0x0080 != 0 {
        p.message_id = Some(read_shortstr(r)?);
    }
    if flags & 0x0040 != 0 {
        p.timestamp = Some(read_u64(r)?);
    }
    if flags & 0x0020 != 0 {
        p.kind = Some(read_shortstr(r)?);
    }
    if flags & 0x0010 != 0 {
        p.user_id = Some(read_shortstr(r)?);
    }
    if flags & 0x0008 != 0 {
        p.app_id = Some(read_shortstr(r)?);
    }
    if flags & 0x0004 != 0 {
        p.cluster_id = Some(read_shortstr(r)?);
    }
    Ok(p)
}

pub fn encode_properties(out: &mut Vec<u8>, p: &BasicProperties) {
    let mut flags = 0u16;
    if p.content_type.is_some() {
        flags |= 0x8000;
    }
    if p.content_encoding.is_some() {
        flags |= 0x4000;
    }
    if p.headers.is_some() {
        flags |= 0x2000;
    }
    if p.delivery_mode.is_some() {
        flags |= 0x1000;
    }
    if p.priority.is_some() {
        flags |= 0x0800;
    }
    if p.correlation_id.is_some() {
        flags |= 0x0400;
    }
    if p.reply_to.is_some() {
        flags |= 0x0200;
    }
    if p.expiration.is_some() {
        flags |= 0x0100;
    }
    if p.message_id.is_some() {
        flags |= 0x0080;
    }
    if p.timestamp.is_some() {
        flags |= 0x0040;
    }
    if p.kind.is_some() {
        flags |= 0x0020;
    }
    if p.user_id.is_some() {
        flags |= 0x0010;
    }
    if p.app_id.is_some() {
        flags |= 0x0008;
    }
    if p.cluster_id.is_some() {
        flags |= 0x0004;
    }
    put_u16(out, flags);
    if let Some(ref s) = p.content_type {
        put_shortstr(out, s);
    }
    if let Some(ref s) = p.content_encoding {
        put_shortstr(out, s);
    }
    if let Some(ref t) = p.headers {
        put_table(out, t);
    }
    if let Some(v) = p.delivery_mode {
        put_u8(out, v);
    }
    if let Some(v) = p.priority {
        put_u8(out, v);
    }
    if let Some(ref s) = p.correlation_id {
        put_shortstr(out, s);
    }
    if let Some(ref s) = p.reply_to {
        put_shortstr(out, s);
    }
    if let Some(ref s) = p.expiration {
        put_shortstr(out, s);
    }
    if let Some(ref s) = p.message_id {
        put_shortstr(out, s);
    }
    if let Some(v) = p.timestamp {
        put_u64(out, v);
    }
    if let Some(ref s) = p.kind {
        put_shortstr(out, s);
    }
    if let Some(ref s) = p.user_id {
        put_shortstr(out, s);
    }
    if let Some(ref s) = p.app_id {
        put_shortstr(out, s);
    }
    if let Some(ref s) = p.cluster_id {
        put_shortstr(out, s);
    }
}

pub fn encode_raw_frame(kind: u8, channel: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(kind);
    put_u16(&mut out, channel);
    put_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out.push(FRAME_END);
    out
}

pub fn encode_method_frame(channel: u16, class_id: u16, method_id: u16, args: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + args.len());
    put_u16(&mut payload, class_id);
    put_u16(&mut payload, method_id);
    payload.extend_from_slice(args);
    encode_raw_frame(FRAME_METHOD, channel, &payload)
}

pub fn encode_header_frame(
    channel: u16,
    class_id: u16,
    body_size: u64,
    props: &BasicProperties,
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(32);
    put_u16(&mut payload, class_id);
    put_u16(&mut payload, 0);
    put_u64(&mut payload, body_size);
    encode_properties(&mut payload, props);
    encode_raw_frame(FRAME_HEADER, channel, &payload)
}

pub fn encode_body_frames(channel: u16, body: &[u8], frame_max: u32) -> Vec<Vec<u8>> {
    if body.is_empty() {
        return Vec::new();
    }
    let chunk_cap = (frame_max as usize).saturating_sub(8).max(4096);
    body.chunks(chunk_cap)
        .map(|chunk| encode_raw_frame(FRAME_BODY, channel, chunk))
        .collect()
}

pub fn encode_heartbeat_frame() -> Vec<u8> {
    encode_raw_frame(FRAME_HEARTBEAT, 0, &[])
}

pub fn decode_frame(kind: u8, channel: u16, payload: &[u8]) -> Result<Frame, String> {
    match kind {
        FRAME_METHOD => {
            let mut r = reader(payload);
            let class_id = read_u16(&mut r)?;
            let method_id = read_u16(&mut r)?;
            Ok(Frame::Method {
                channel,
                class_id,
                method_id,
                args: payload[4..].to_vec(),
            })
        }
        FRAME_HEADER => {
            let mut r = reader(payload);
            let class_id = read_u16(&mut r)?;
            let _weight = read_u16(&mut r)?;
            let body_size = read_u64(&mut r)?;
            let props = decode_properties(&mut r)?;
            Ok(Frame::Header {
                channel,
                class_id,
                body_size,
                props: Box::new(props),
            })
        }
        FRAME_BODY => Ok(Frame::Body {
            channel,
            payload: payload.to_vec(),
        }),
        FRAME_HEARTBEAT => Ok(Frame::Heartbeat),
        other => Err(format!("unknown amqp frame type {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_table_and_basic_properties_roundtrip() {
        let mut tbl = FieldTable::new();
        tbl.insert("s".into(), FieldValue::LongString(b"hello".to_vec()));
        tbl.insert("i".into(), FieldValue::I32(-42));
        tbl.insert("l".into(), FieldValue::I64(9_999_999_999));
        tbl.insert("b".into(), FieldValue::Bool(true));
        tbl.insert("v".into(), FieldValue::Void);
        tbl.insert(
            "arr".into(),
            FieldValue::Array(vec![
                FieldValue::U16(7),
                FieldValue::LongString(b"x".to_vec()),
            ]),
        );
        let props = BasicProperties {
            content_type: Some("application/json".into()),
            headers: Some(tbl),
            delivery_mode: Some(2),
            correlation_id: Some("cid-1".into()),
            reply_to: Some("amq.rabbitmq.reply-to".into()),
            expiration: Some("5000".into()),
            message_id: Some("mid-9".into()),
            ..Default::default()
        };
        let frame = encode_header_frame(3, 60, 128, &props);
        assert_eq!(*frame.last().unwrap(), FRAME_END);
        let size = u32::from_be_bytes(frame[3..7].try_into().unwrap()) as usize;
        let dec = decode_frame(
            frame[0],
            u16::from_be_bytes([frame[1], frame[2]]),
            &frame[7..7 + size],
        )
        .unwrap();
        assert_eq!(
            dec,
            Frame::Header {
                channel: 3,
                class_id: 60,
                body_size: 128,
                props: Box::new(props),
            }
        );
    }

    #[test]
    fn truncated_numeric_frames_return_err_without_panic() {
        let mut r1 = reader(&[0x01]);
        assert!(read_u16(&mut r1).is_err());
        let mut r3 = reader(&[0x01, 0x02, 0x03]);
        assert!(read_u32(&mut r3).is_err());
        let mut r7 = reader(&[1, 2, 3, 4, 5, 6, 7]);
        assert!(read_u64(&mut r7).is_err());
    }
}
