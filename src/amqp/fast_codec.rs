//! Compact `AMQ1` binary codec for persisted AMQP `StoredMessage` with legacy JSON fallback (`17-3`).

use super::broker_store::StoredMessage;
use super::codec::BasicProperties;

const MAGIC_AMQ1: &[u8; 4] = b"AMQ1";
const FLAG_REDELIVERED: u8 = 1 << 0;
const FLAG_HAS_EXPIRES: u8 = 1 << 1;
const FLAG_HAS_EXTRA_PROPS: u8 = 1 << 2;
const FLAG_HAS_DELIVERY_MODE: u8 = 1 << 3;
const FLAG_HAS_PRIORITY: u8 = 1 << 4;

#[inline]
fn props_has_extra(p: &BasicProperties) -> bool {
    p.content_type.is_some()
        || p.content_encoding.is_some()
        || p.headers.is_some()
        || p.correlation_id.is_some()
        || p.reply_to.is_some()
        || p.expiration.is_some()
        || p.message_id.is_some()
        || p.timestamp.is_some()
        || p.kind.is_some()
        || p.user_id.is_some()
        || p.app_id.is_some()
        || p.cluster_id.is_some()
}

/// Encode `StoredMessage` into compact `AMQ1` binary framing (avoids 4x JSON body bloat).
pub fn encode_stored_message(msg: &StoredMessage) -> Result<Vec<u8>, String> {
    let extra = props_has_extra(&msg.props);
    let extra_json = if extra {
        serde_json::to_vec(&msg.props).map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };
    let ex = msg.exchange.as_bytes();
    let rk = msg.routing_key.as_bytes();
    let ex_len = u16::try_from(ex.len()).map_err(|_| "exchange too long".to_string())?;
    let rk_len = u16::try_from(rk.len()).map_err(|_| "routing_key too long".to_string())?;
    let body_len = u32::try_from(msg.body.len()).map_err(|_| "body too large".to_string())?;
    let mut flags = 0u8;
    if msg.redelivered {
        flags |= FLAG_REDELIVERED;
    }
    if msg.expires_ms.is_some() {
        flags |= FLAG_HAS_EXPIRES;
    }
    if extra {
        flags |= FLAG_HAS_EXTRA_PROPS;
    }
    if msg.props.delivery_mode.is_some() {
        flags |= FLAG_HAS_DELIVERY_MODE;
    }
    if msg.props.priority.is_some() {
        flags |= FLAG_HAS_PRIORITY;
    }
    let mut out = Vec::with_capacity(24 + ex.len() + rk.len() + msg.body.len() + extra_json.len());
    out.extend_from_slice(MAGIC_AMQ1);
    out.push(flags);
    if let Some(dm) = msg.props.delivery_mode {
        out.push(dm);
    }
    if let Some(pr) = msg.props.priority {
        out.push(pr);
    }
    out.extend_from_slice(&msg.enqueued_ms.to_le_bytes());
    if let Some(exp) = msg.expires_ms {
        out.extend_from_slice(&exp.to_le_bytes());
    }
    out.extend_from_slice(&ex_len.to_le_bytes());
    out.extend_from_slice(ex);
    out.extend_from_slice(&rk_len.to_le_bytes());
    out.extend_from_slice(rk);
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&msg.body);
    if extra {
        let jlen = u32::try_from(extra_json.len()).map_err(|_| "props too large".to_string())?;
        out.extend_from_slice(&jlen.to_le_bytes());
        out.extend_from_slice(&extra_json);
    }
    Ok(out)
}

/// Decode `AMQ1` binary or fall back to legacy JSON `StoredMessage` (100% compat).
pub fn decode_stored_message(raw: &[u8]) -> Result<StoredMessage, String> {
    if raw.len() < 5 || &raw[..4] != MAGIC_AMQ1 {
        return serde_json::from_slice::<StoredMessage>(raw).map_err(|e| e.to_string());
    }
    let mut pos = 4usize;
    let take = |pos: &mut usize, n: usize| -> Result<&[u8], String> {
        let end = pos.checked_add(n).ok_or("amq1 overflow")?;
        let s = raw.get(*pos..end).ok_or("amq1 truncated")?;
        *pos = end;
        Ok(s)
    };
    let flags = take(&mut pos, 1)?[0];
    let delivery_mode = (flags & FLAG_HAS_DELIVERY_MODE != 0)
        .then(|| take(&mut pos, 1).map(|b| b[0]))
        .transpose()?;
    let priority = (flags & FLAG_HAS_PRIORITY != 0)
        .then(|| take(&mut pos, 1).map(|b| b[0]))
        .transpose()?;
    let take_u16 = |pos: &mut usize| -> Result<u16, String> {
        let b: [u8; 2] = take(pos, 2)?.try_into().map_err(|_| "amq1 u16 truncated")?;
        Ok(u16::from_le_bytes(b))
    };
    let take_u32 = |pos: &mut usize| -> Result<u32, String> {
        let b: [u8; 4] = take(pos, 4)?.try_into().map_err(|_| "amq1 u32 truncated")?;
        Ok(u32::from_le_bytes(b))
    };
    let take_u64 = |pos: &mut usize| -> Result<u64, String> {
        let b: [u8; 8] = take(pos, 8)?.try_into().map_err(|_| "amq1 u64 truncated")?;
        Ok(u64::from_le_bytes(b))
    };
    let enqueued_ms = take_u64(&mut pos)?;
    let expires_ms = (flags & FLAG_HAS_EXPIRES != 0)
        .then(|| take_u64(&mut pos))
        .transpose()?;
    let ex_len = take_u16(&mut pos)? as usize;
    let exchange = String::from_utf8_lossy(take(&mut pos, ex_len)?).into_owned();
    let rk_len = take_u16(&mut pos)? as usize;
    let routing_key = String::from_utf8_lossy(take(&mut pos, rk_len)?).into_owned();
    let body_len = take_u32(&mut pos)? as usize;
    let body = take(&mut pos, body_len)?.to_vec();
    let props = if flags & FLAG_HAS_EXTRA_PROPS != 0 {
        let jlen = take_u32(&mut pos)? as usize;
        serde_json::from_slice::<BasicProperties>(take(&mut pos, jlen)?)
            .map_err(|e| e.to_string())?
    } else {
        BasicProperties {
            delivery_mode,
            priority,
            ..Default::default()
        }
    };
    Ok(StoredMessage {
        log_offset: None,
        exchange,
        routing_key,
        props,
        body,
        redelivered: flags & FLAG_REDELIVERED != 0,
        enqueued_ms,
        expires_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amqp::codec::{FieldTable, FieldValue};

    #[test]
    fn amq1_codec_roundtrip_and_legacy_json_fallback() {
        let fast_msg = StoredMessage {
            log_offset: None,
            exchange: "ex.persist".into(),
            routing_key: "rk.p".into(),
            props: BasicProperties {
                delivery_mode: Some(2),
                priority: Some(5),
                ..Default::default()
            },
            body: vec![0xAB; 256],
            redelivered: false,
            enqueued_ms: 1_700_000_000_000,
            expires_ms: Some(1_700_000_060_000),
        };
        let bin = encode_stored_message(&fast_msg).unwrap();
        assert_eq!(&bin[..4], b"AMQ1");
        assert!(bin.len() < 320, "compact binary avoids JSON bloat: {}", bin.len());
        assert_eq!(decode_stored_message(&bin).unwrap(), fast_msg);

        let mut hdrs = FieldTable::new();
        hdrs.insert("x-trace".into(), FieldValue::LongString(b"abc".to_vec()));
        let rich = StoredMessage {
            props: BasicProperties {
                content_type: Some("application/octet-stream".into()),
                headers: Some(hdrs),
                delivery_mode: Some(2),
                ..Default::default()
            },
            redelivered: true,
            ..fast_msg.clone()
        };
        let rich_bin = encode_stored_message(&rich).unwrap();
        assert_eq!(decode_stored_message(&rich_bin).unwrap(), rich);

        let legacy_json = serde_json::to_vec(&fast_msg).unwrap();
        assert_eq!(decode_stored_message(&legacy_json).unwrap(), fast_msg);
    }

    #[test]
    fn truncated_amq1_frames_return_err_never_panic() {
        let msg = StoredMessage {
            log_offset: None,
            exchange: "ex".into(),
            routing_key: "rk".into(),
            props: BasicProperties {
                delivery_mode: Some(2),
                priority: Some(3),
                content_type: Some("text/plain".into()),
                ..Default::default()
            },
            body: b"hello".to_vec(),
            redelivered: true,
            enqueued_ms: 1234,
            expires_ms: Some(9999),
        };
        let encoded = encode_stored_message(&msg).unwrap();
        for len in 0..encoded.len() {
            assert!(decode_stored_message(&encoded[..len]).is_err(), "len={len} must err");
        }
    }
}