//! AMQP 0-9-1 connection handshake, SASL PLAIN/AMQPLAIN auth, tuning, and vhost (04-4).

use super::codec::{field_as_str, read_table, reader, FieldTable, FieldValue};
use super::methods::{encode_connection_open_ok, encode_connection_start, encode_connection_tune};
use super::{conn_err, AmqpError, REPLY_ACCESS_REFUSED};

pub const SERVER_CHANNEL_MAX: u16 = 2047;
pub const SERVER_FRAME_MAX: u32 = 131_072;
pub const SERVER_HEARTBEAT_SECS: u16 = 60;

/// Negotiated connection parameters after `Connection.Start -> Tune -> Open`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnParams {
    pub channel_max: u16,
    pub frame_max: u32,
    pub heartbeat_secs: u16,
    pub vhost: String,
    pub user: String,
}

impl Default for ConnParams {
    fn default() -> Self {
        Self {
            channel_max: SERVER_CHANNEL_MAX,
            frame_max: SERVER_FRAME_MAX,
            heartbeat_secs: SERVER_HEARTBEAT_SECS,
            vhost: "/".to_string(),
            user: "guest".to_string(),
        }
    }
}

/// Build standard RabbitMQ-compatible `Connection.Start` server properties.
pub fn server_properties() -> FieldTable {
    let mut caps = FieldTable::new();
    caps.insert("publisher_confirms".into(), FieldValue::Bool(true));
    caps.insert("basic.nack".into(), FieldValue::Bool(true));
    caps.insert("consumer_cancel_notify".into(), FieldValue::Bool(true));
    caps.insert("exchange_exchange_bindings".into(), FieldValue::Bool(false));
    caps.insert("connection.blocked".into(), FieldValue::Bool(false));
    caps.insert(
        "authentication_failure_close".into(),
        FieldValue::Bool(true),
    );
    let mut props = FieldTable::new();
    props.insert(
        "product".into(),
        FieldValue::LongString(b"rdb-amqp".to_vec()),
    );
    props.insert("version".into(), FieldValue::LongString(b"1.0.0".to_vec()));
    props.insert("platform".into(), FieldValue::LongString(b"Rust".to_vec()));
    props.insert("capabilities".into(), FieldValue::Table(caps));
    props
}

pub fn build_start_frame() -> Vec<u8> {
    encode_connection_start(&server_properties())
}

pub fn build_tune_frame() -> Vec<u8> {
    encode_connection_tune(SERVER_CHANNEL_MAX, SERVER_FRAME_MAX, SERVER_HEARTBEAT_SECS)
}

pub fn build_open_ok_frame() -> Vec<u8> {
    encode_connection_open_ok()
}

/// Parse SASL `PLAIN` or `AMQPLAIN` credentials and verify against `expected_token`.
/// Empty `expected_token` allows any credentials (default open mode).
pub fn verify_auth(
    mechanism: &str,
    response: &[u8],
    expected_token: &str,
) -> Result<String, AmqpError> {
    let (user, pass) = match mechanism.to_ascii_uppercase().as_str() {
        "PLAIN" => parse_plain(response),
        "AMQPLAIN" => parse_amqplain(response),
        other => {
            return Err(conn_err(
                REPLY_ACCESS_REFUSED,
                format!("unsupported auth mechanism {other}"),
                10,
                11,
            ));
        }
    }
    .ok_or_else(|| conn_err(REPLY_ACCESS_REFUSED, "malformed SASL credentials", 10, 11))?;

    if !expected_token.is_empty() && !ct_eq(pass.as_bytes(), expected_token.as_bytes()) {
        return Err(conn_err(
            REPLY_ACCESS_REFUSED,
            "ACCESS_REFUSED - Login was refused using authentication mechanism",
            10,
            11,
        ));
    }
    Ok(if user.is_empty() {
        "guest".to_string()
    } else {
        user
    })
}

fn parse_plain(raw: &[u8]) -> Option<(String, String)> {
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    match parts.as_slice() {
        [_, user, pass] => Some((
            String::from_utf8_lossy(user).into_owned(),
            String::from_utf8_lossy(pass).into_owned(),
        )),
        [user, pass] => Some((
            String::from_utf8_lossy(user).into_owned(),
            String::from_utf8_lossy(pass).into_owned(),
        )),
        _ => None,
    }
}

fn parse_amqplain(raw: &[u8]) -> Option<(String, String)> {
    // AMQPLAIN payload is table entries WITHOUT the leading 4-byte length prefix.
    let mut framed = Vec::with_capacity(4 + raw.len());
    framed.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    framed.extend_from_slice(raw);
    let mut r = reader(&framed);
    let tbl = read_table(&mut r).ok()?;
    let user = tbl.get("LOGIN").and_then(field_as_str)?;
    let pass = tbl.get("PASSWORD").and_then(field_as_str)?;
    Some((user, pass))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Negotiate `channel_max`, `frame_max`, and `heartbeat` per AMQP 0-9-1 §2.2.4.
pub fn negotiate_tune(client_ch: u16, client_frame: u32, client_hb: u16) -> (u16, u32, u16) {
    let ch = if client_ch == 0 {
        SERVER_CHANNEL_MAX
    } else {
        client_ch.min(SERVER_CHANNEL_MAX)
    };
    let fm = if client_frame == 0 {
        SERVER_FRAME_MAX
    } else {
        client_frame.clamp(4096, SERVER_FRAME_MAX)
    };
    let hb = if client_hb == 0 {
        0
    } else {
        client_hb.min(SERVER_HEARTBEAT_SECS)
    };
    (ch, fm, hb)
}

pub fn normalize_vhost(raw: &str) -> String {
    if raw.is_empty() {
        "/".to_string()
    } else {
        raw.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amqp::codec::put_table;

    #[test]
    fn plain_and_amqplain_auth_matrix() {
        assert_eq!(
            verify_auth("PLAIN", b"\0guest\0guest", "").unwrap(),
            "guest"
        );
        assert_eq!(
            verify_auth("PLAIN", b"\0alice\0secret", "secret").unwrap(),
            "alice"
        );
        assert_eq!(
            verify_auth("PLAIN", b"\0alice\0wrong", "secret")
                .unwrap_err()
                .code,
            REPLY_ACCESS_REFUSED
        );
        let mut tbl = FieldTable::new();
        tbl.insert("LOGIN".into(), FieldValue::LongString(b"bob".to_vec()));
        tbl.insert(
            "PASSWORD".into(),
            FieldValue::LongString(b"tok123".to_vec()),
        );
        let mut enc = Vec::new();
        put_table(&mut enc, &tbl);
        assert_eq!(verify_auth("AMQPLAIN", &enc[4..], "tok123").unwrap(), "bob");
        assert_eq!(
            verify_auth("AMQPLAIN", &enc[4..], "other")
                .unwrap_err()
                .code,
            REPLY_ACCESS_REFUSED
        );
    }

    #[test]
    fn tune_negotiation_bounds() {
        assert_eq!(
            negotiate_tune(0, 0, 0),
            (SERVER_CHANNEL_MAX, SERVER_FRAME_MAX, 0)
        );
        assert_eq!(negotiate_tune(16, 65_536, 30), (16, 65_536, 30));
        assert_eq!(
            negotiate_tune(9999, 999_999, 300),
            (SERVER_CHANNEL_MAX, SERVER_FRAME_MAX, 60)
        );
    }
}
