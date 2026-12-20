//! Low-level HTTP/1.1 over TCP/UDS exchange and Hrana JSON value/error codec
//! for `rdb-sql-client`.

use std::path::Path;
use std::time::Duration;

use rdb::sql::hrana::codec::{base64_decode, base64_encode};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

use crate::types::{RdbError, RdbValue};

const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Send one `POST /v2/pipeline` request over a local Unix Domain Socket.
pub async fn post_over_unix(path: &Path, token: &str, body: &[u8]) -> Result<Json, RdbError> {
    let mut sock = tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(path))
        .await
        .map_err(|_| RdbError::Io(format!("unix connect timeout: {}", path.display())))?
        .map_err(|e| RdbError::Io(format!("unix connect {}: {e}", path.display())))?;
    exchange_http(&mut sock, "localhost", token, body).await
}

/// Send one `POST /v2/pipeline` request over TCP (`http://host:port`).
pub async fn post_over_tcp(url: &str, token: &str, body: &[u8]) -> Result<Json, RdbError> {
    let host_port = strip_http_scheme(url);
    let mut sock = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(host_port))
        .await
        .map_err(|_| RdbError::Io(format!("tcp connect timeout: {host_port}")))?
        .map_err(|e| RdbError::Io(format!("tcp connect {host_port}: {e}")))?;
    let _ = sock.set_nodelay(true);
    exchange_http(&mut sock, host_port, token, body).await
}

async fn exchange_http<S: AsyncRead + AsyncWrite + Unpin>(
    sock: &mut S,
    host: &str,
    token: &str,
    body: &[u8],
) -> Result<Json, RdbError> {
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    let head = format!(
        "POST /v2/pipeline HTTP/1.1\r\nHost: {host}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes())
        .await
        .map_err(|e| RdbError::Io(e.to_string()))?;
    sock.write_all(body)
        .await
        .map_err(|e| RdbError::Io(e.to_string()))?;
    sock.flush()
        .await
        .map_err(|e| RdbError::Io(e.to_string()))?;

    let mut raw = Vec::new();
    tokio::time::timeout(IO_TIMEOUT, sock.read_to_end(&mut raw))
        .await
        .map_err(|_| RdbError::Io("hrana http read timeout".into()))?
        .map_err(|e| RdbError::Io(e.to_string()))?;
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| RdbError::Protocol("incomplete HTTP response".into()))?;
    let head_str = std::str::from_utf8(&raw[..sep])
        .map_err(|_| RdbError::Protocol("non-UTF-8 HTTP response head".into()))?;
    let status: u16 = head_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| RdbError::Protocol("malformed HTTP status line".into()))?;
    let payload = &raw[sep + 4..];
    if status == 401 {
        return Err(RdbError::Auth(
            String::from_utf8_lossy(payload).into_owned(),
        ));
    }
    if status != 200 {
        return Err(RdbError::Protocol(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(payload)
        )));
    }
    serde_json::from_slice(payload).map_err(|e| RdbError::Protocol(format!("bad json: {e}")))
}

fn strip_http_scheme(url: &str) -> &str {
    let no_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .or_else(|| url.strip_prefix("libsql://"))
        .unwrap_or(url);
    no_scheme.split('/').next().unwrap_or(no_scheme)
}

/// Map a Hrana JSON error object onto [`RdbError`].
pub fn hrana_error_to_rdb(err: &Json) -> RdbError {
    let code = err["code"].as_str().unwrap_or("SQL_ERROR");
    let msg = err["message"]
        .as_str()
        .unwrap_or("unknown error")
        .to_string();
    match code {
        "SQLITE_BUSY" => RdbError::Busy(msg),
        "SQLITE_CONSTRAINT_UNIQUE"
        | "SQLITE_CONSTRAINT_NOTNULL"
        | "SQLITE_CONSTRAINT_FOREIGNKEY"
        | "SQLITE_CONSTRAINT_CHECK" => RdbError::Constraint(msg),
        "SQLITE_READONLY" => RdbError::ReadOnly(msg),
        "AUTH_ERROR" | "UNAUTHORIZED" => RdbError::Auth(msg),
        _ => RdbError::Sql(msg),
    }
}

/// Encode [`RdbValue`] as Hrana v2/v3 typed JSON.
pub fn rdb_val_to_hrana_json(v: &RdbValue) -> Json {
    match v {
        RdbValue::Null => json!({ "type": "null" }),
        RdbValue::Integer(i) => json!({ "type": "integer", "value": i.to_string() }),
        RdbValue::Real(f) => json!({ "type": "float", "value": f }),
        RdbValue::Text(s) => json!({ "type": "text", "value": s }),
        RdbValue::Blob(b) => json!({ "type": "blob", "base64": base64_encode(b) }),
    }
}

/// Decode Hrana v2/v3 typed JSON into [`RdbValue`].
pub fn hrana_json_to_rdb_val(v: &Json) -> Result<RdbValue, RdbError> {
    match v["type"].as_str().unwrap_or("null") {
        "null" => Ok(RdbValue::Null),
        "integer" => {
            let n = v["value"]
                .as_i64()
                .or_else(|| v["value"].as_str().and_then(|s| s.parse().ok()))
                .ok_or_else(|| RdbError::Protocol(format!("invalid hrana integer: {v}")))?;
            Ok(RdbValue::Integer(n))
        }
        "float" => Ok(RdbValue::Real(v["value"].as_f64().unwrap_or(0.0))),
        "text" => Ok(RdbValue::Text(
            v["value"].as_str().unwrap_or("").to_string(),
        )),
        "blob" => {
            let raw = v["base64"].as_str().unwrap_or("");
            base64_decode(raw)
                .map(RdbValue::Blob)
                .map_err(RdbError::Protocol)
        }
        other => Err(RdbError::Protocol(format!(
            "unknown hrana value type: {other}"
        ))),
    }
}
