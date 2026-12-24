//! Low-level HTTP/1.1 over TCP/TLS/UDS exchange and Hrana JSON value/error
//! codec for `rdb-sql-client`.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rdb::sql::hrana::codec::{base64_decode, base64_encode};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio_rustls::TlsConnector;

use crate::hrana_http_codec::{decode_hrana_http_json, MAX_HTTP_BODY_BYTES, MAX_HTTP_HEADER_BYTES};
use crate::types::{RdbError, RdbValue};

const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RAW_HTTP_BYTES: usize = MAX_HTTP_BODY_BYTES + MAX_HTTP_HEADER_BYTES + 1;

static DEFAULT_TLS_CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedEndpoint {
    pub is_tls: bool,
    pub host: String,
    pub port: u16,
    pub connect_addr: String,
    pub host_header: String,
}

/// Send one `POST /v2/pipeline` request over a local Unix Domain Socket.
pub async fn post_over_unix(path: &Path, token: &str, body: &[u8]) -> Result<Json, RdbError> {
    let mut sock = tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(path))
        .await
        .map_err(|_| RdbError::Io(format!("unix connect timeout: {}", path.display())))?
        .map_err(|e| RdbError::Io(format!("unix connect {}: {e}", path.display())))?;
    exchange_http(&mut sock, "localhost", token, body).await
}

/// Send one `POST /v2/pipeline` request over TCP (`http://` plaintext or
/// `https://` / `rdbs://` via strict `tokio-rustls` TLS with SNI and
/// certificate verification — never silently downgrades to plaintext).
pub async fn post_over_tcp(url: &str, token: &str, body: &[u8]) -> Result<Json, RdbError> {
    post_over_tcp_with_tls(url, token, body, None).await
}

pub(crate) async fn post_over_tcp_with_tls(
    url: &str,
    token: &str,
    body: &[u8],
    custom_tls: Option<Arc<ClientConfig>>,
) -> Result<Json, RdbError> {
    let ep = parse_http_endpoint(url)?;
    let mut sock = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(&ep.connect_addr))
        .await
        .map_err(|_| RdbError::Io(format!("tcp connect timeout: {}", ep.connect_addr)))?
        .map_err(|e| RdbError::Io(format!("tcp connect {}: {e}", ep.connect_addr)))?;
    let _ = sock.set_nodelay(true);

    if ep.is_tls {
        let tls_cfg = match custom_tls {
            Some(cfg) => cfg,
            None => default_tls_config()?,
        };
        let server_name = ServerName::try_from(ep.host.clone()).map_err(|_| {
            RdbError::InvalidArgument(format!("invalid TLS SNI server name: {}", ep.host))
        })?;
        let connector = TlsConnector::from(tls_cfg);
        let mut tls_stream = tokio::time::timeout(IO_TIMEOUT, connector.connect(server_name, sock))
            .await
            .map_err(|_| RdbError::Io(format!("tls handshake timeout: {}", ep.connect_addr)))?
            .map_err(|e| RdbError::Io(format!("tls handshake {}: {e}", ep.connect_addr)))?;
        exchange_http(&mut tls_stream, &ep.host_header, token, body).await
    } else {
        exchange_http(&mut sock, &ep.host_header, token, body).await
    }
}

fn default_tls_config() -> Result<Arc<ClientConfig>, RdbError> {
    let cached = DEFAULT_TLS_CONFIG.get_or_init(build_default_tls_config);
    cached.clone().map_err(RdbError::Io)
}

fn build_default_tls_config() -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if roots.is_empty() {
        return Err("no TLS root certificates available".into());
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol version init failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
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
        "POST /v2/pipeline HTTP/1.1\r\nHost: {host}\r\n{auth}Content-Type: application/json\r\nAccept-Encoding: gzip, identity\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
    let mut limited = sock.take(MAX_RAW_HTTP_BYTES as u64);
    tokio::time::timeout(IO_TIMEOUT, limited.read_to_end(&mut raw))
        .await
        .map_err(|_| RdbError::Io("hrana http read timeout".into()))?
        .map_err(|e| RdbError::Io(e.to_string()))?;
    if raw.len() >= MAX_RAW_HTTP_BYTES {
        return Err(RdbError::Protocol(format!(
            "HTTP response exceeds {MAX_HTTP_BODY_BYTES} byte limit"
        )));
    }
    decode_hrana_http_json(&raw)
}

pub(crate) fn parse_http_endpoint(url: &str) -> Result<ParsedEndpoint, RdbError> {
    let trimmed = url.trim();
    let (is_tls, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("rdbs://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else if let Some(r) = trimmed.strip_prefix("rdb://") {
        (false, r)
    } else if let Some(r) = trimmed.strip_prefix("libsql://") {
        (false, r)
    } else {
        (false, trimmed)
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    if authority.is_empty() {
        return Err(RdbError::InvalidArgument(format!(
            "missing host in Hrana URL: {url}"
        )));
    }

    let default_port = if is_tls { 443 } else { 80 };
    let (host, port, connect_addr) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(RdbError::InvalidArgument(format!(
                "malformed IPv6 host in URL: {url}"
            )));
        };
        let port = if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| RdbError::InvalidArgument(format!("invalid port in URL: {url}")))?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err(RdbError::InvalidArgument(format!(
                "malformed IPv6 authority in URL: {url}"
            )));
        };
        (ipv6.to_string(), port, format!("[{ipv6}]:{port}"))
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let port = p_str
            .parse::<u16>()
            .map_err(|_| RdbError::InvalidArgument(format!("invalid port in URL: {url}")))?;
        (h.to_string(), port, format!("{h}:{port}"))
    } else {
        (
            authority.to_string(),
            default_port,
            format!("{authority}:{default_port}"),
        )
    };

    if host.is_empty() {
        return Err(RdbError::InvalidArgument(format!(
            "empty host in Hrana URL: {url}"
        )));
    }

    Ok(ParsedEndpoint {
        is_tls,
        host,
        port,
        connect_addr,
        host_header: authority.to_string(),
    })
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
        RdbValue::Real(f) => json!({ "type": "float", "value": *f }),
        RdbValue::Text(s) => json!({ "type": "text", "value": s }),
        RdbValue::Blob(b) => json!({ "type": "blob", "base64": base64_encode(b) }),
    }
}

/// Decode a Hrana v2/v3 typed JSON cell into [`RdbValue`].
pub fn hrana_json_to_rdb_val(v: &Json) -> Result<RdbValue, RdbError> {
    match v["type"].as_str().unwrap_or("null") {
        "null" => Ok(RdbValue::Null),
        "integer" => {
            if let Some(s) = v["value"].as_str() {
                s.parse::<i64>()
                    .map(RdbValue::Integer)
                    .map_err(|e| RdbError::Protocol(format!("bad integer: {e}")))
            } else if let Some(i) = v["value"].as_i64() {
                Ok(RdbValue::Integer(i))
            } else {
                Err(RdbError::Protocol("missing integer value".into()))
            }
        }
        "float" => v["value"]
            .as_f64()
            .map(RdbValue::Real)
            .ok_or_else(|| RdbError::Protocol("missing float value".into())),
        "text" => Ok(RdbValue::Text(
            v["value"].as_str().unwrap_or("").to_string(),
        )),
        "blob" => {
            let b64 = v["base64"].as_str().unwrap_or("");
            base64_decode(b64)
                .map(RdbValue::Blob)
                .map_err(|e| RdbError::Protocol(format!("bad blob base64: {e}")))
        }
        other => Err(RdbError::Protocol(format!(
            "unsupported hrana type: {other}"
        ))),
    }
}
