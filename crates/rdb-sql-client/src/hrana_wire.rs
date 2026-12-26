//! Low-level HTTP/1.1 over pooled TCP/TLS/UDS exchange and strongly-typed
//! Hrana value/error codec for `rdb-sql-client` (`09-1` & `10-4` T13/T16).

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rdb::sql::hrana::codec::{base64_decode, base64_encode};
use rdb::sql::hrana::proto::{HranaError, HranaValue, PipelineResp};
use rustls::{ClientConfig, RootCertStore};
use serde_json::{json, Value as Json};

use crate::hrana_http_codec::decode_hrana_http_typed;
use crate::hrana_bin_codec::{decode_pipeline_resp_auto, RDB_BIN_CONTENT_TYPE};
use crate::hrana_pool::{
    post_pooled_tcp, post_pooled_tcp_path, post_pooled_unix, post_pooled_unix_path,
    post_pooled_unix_with_ct,
};
use crate::types::{RdbError, RdbValue};

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(15);

static DEFAULT_TLS_CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedEndpoint {
    pub is_tls: bool,
    pub host: String,
    pub port: u16,
    pub connect_addr: String,
    pub host_header: String,
}

/// Send one typed `POST /v2/pipeline` over a pooled Keep-Alive Unix socket (`10-4` T13/T16).
pub async fn post_pipeline_over_unix(
    path: &Path,
    token: &str,
    body: &[u8],
) -> Result<PipelineResp, RdbError> {
    post_pipeline_over_unix_db(path, token, None, body).await
}

pub async fn post_pipeline_over_unix_db(
    path: &Path,
    token: &str,
    database: Option<&str>,
    body: &[u8],
) -> Result<PipelineResp, RdbError> {
    let resp = post_pooled_unix_path(path, "/v2/pipeline", token, database, body).await?;
    decode_hrana_http_typed(resp.status, &resp.body)
}

/// Send a compact `RDBB` v1 binary pipeline frame over a pooled Keep-Alive UDS socket (`17-5`).
pub async fn post_pipeline_bin_over_unix_db(
    path: &Path,
    token: &str,
    database: Option<&str>,
    body: &[u8],
) -> Result<PipelineResp, RdbError> {
    let resp = post_pooled_unix_with_ct(
        path,
        "/v2/pipeline",
        token,
        database,
        RDB_BIN_CONTENT_TYPE,
        body,
    )
    .await?;
    decode_pipeline_resp_auto(resp.status, &resp.body)
}

/// Send one typed `POST /v2/pipeline` over a pooled Keep-Alive TCP/TLS socket (`10-4` T13/T16).
pub async fn post_pipeline_over_tcp(
    url: &str,
    token: &str,
    body: &[u8],
) -> Result<PipelineResp, RdbError> {
    post_pipeline_over_tcp_db(url, token, None, body).await
}

pub async fn post_pipeline_over_tcp_db(
    url: &str,
    token: &str,
    database: Option<&str>,
    body: &[u8],
) -> Result<PipelineResp, RdbError> {
    let resp = post_pooled_tcp_path(url, "/v2/pipeline", token, database, body, None).await?;
    decode_hrana_http_typed(resp.status, &resp.body)
}

/// Send `POST /v2/db/<database>/drop` to clean up an isolated logical database namespace (`11-4`).
pub async fn post_drop_db_over_tcp(
    url: &str,
    token: &str,
    database: &str,
) -> Result<Json, RdbError> {
    let http_path = format!("/v2/db/{database}/drop");
    let resp = post_pooled_tcp_path(url, &http_path, token, Some(database), b"{}", None).await?;
    decode_hrana_http_typed(resp.status, &resp.body)
}

pub async fn post_drop_db_over_unix(
    path: &Path,
    token: &str,
    database: &str,
) -> Result<Json, RdbError> {
    let http_path = format!("/v2/db/{database}/drop");
    let resp = post_pooled_unix_path(path, &http_path, token, Some(database), b"{}").await?;
    decode_hrana_http_typed(resp.status, &resp.body)
}

/// Send one `POST /v2/pipeline` over Unix socket returning raw JSON (compat helper).
pub async fn post_over_unix(path: &Path, token: &str, body: &[u8]) -> Result<Json, RdbError> {
    let resp = post_pooled_unix(path, token, body).await?;
    decode_hrana_http_typed(resp.status, &resp.body)
}

/// Send one `POST /v2/pipeline` over TCP/TLS returning raw JSON (compat/TLS test helper).
pub async fn post_over_tcp(url: &str, token: &str, body: &[u8]) -> Result<Json, RdbError> {
    post_over_tcp_with_tls(url, token, body, None).await
}

pub(crate) async fn post_over_tcp_with_tls(
    url: &str,
    token: &str,
    body: &[u8],
    custom_tls: Option<Arc<ClientConfig>>,
) -> Result<Json, RdbError> {
    let resp = post_pooled_tcp(url, token, body, custom_tls).await?;
    decode_hrana_http_typed(resp.status, &resp.body)
}

pub(crate) fn default_tls_config() -> Result<Arc<ClientConfig>, RdbError> {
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

/// Map a strongly-typed wire [`HranaError`] onto [`RdbError`] (`10-4` T16).
pub fn hrana_wire_error_to_rdb(err: &HranaError) -> RdbError {
    let code = if err.code.is_empty() {
        "SQL_ERROR"
    } else {
        err.code.as_str()
    };
    let msg = if err.message.is_empty() {
        "unknown error".to_string()
    } else {
        err.message.clone()
    };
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

/// Convert [`RdbValue`] to strongly-typed [`HranaValue`] (`10-4` T16).
#[inline]
pub fn rdb_val_to_hrana(v: &RdbValue) -> HranaValue {
    match v {
        RdbValue::Null => HranaValue::Null,
        RdbValue::Integer(i) => HranaValue::Integer { value: *i },
        RdbValue::Real(f) => HranaValue::Float { value: *f },
        RdbValue::Text(s) => HranaValue::Text { value: s.clone() },
        RdbValue::Blob(b) => HranaValue::Blob { base64: b.clone() },
    }
}

/// Move strongly-typed [`HranaValue`] into [`RdbValue`] without cloning (`10-4` T16).
#[inline]
pub fn hrana_val_to_rdb(v: HranaValue) -> RdbValue {
    match v {
        HranaValue::Null => RdbValue::Null,
        HranaValue::Integer { value } => RdbValue::Integer(value),
        HranaValue::Float { value } => RdbValue::Real(value),
        HranaValue::Text { value } => RdbValue::Text(value),
        HranaValue::Blob { base64 } => RdbValue::Blob(base64),
    }
}

/// Map a Hrana JSON error object onto [`RdbError`] (compat helper).
pub fn hrana_error_to_rdb(err: &Json) -> RdbError {
    let parsed = HranaError {
        code: err["code"].as_str().unwrap_or("SQL_ERROR").to_string(),
        message: err["message"]
            .as_str()
            .unwrap_or("unknown error")
            .to_string(),
    };
    hrana_wire_error_to_rdb(&parsed)
}

/// Encode [`RdbValue`] as Hrana v2/v3 typed JSON (compat helper).
pub fn rdb_val_to_hrana_json(v: &RdbValue) -> Json {
    match v {
        RdbValue::Null => json!({ "type": "null" }),
        RdbValue::Integer(i) => json!({ "type": "integer", "value": i.to_string() }),
        RdbValue::Real(f) => json!({ "type": "float", "value": *f }),
        RdbValue::Text(s) => json!({ "type": "text", "value": s }),
        RdbValue::Blob(b) => json!({ "type": "blob", "base64": base64_encode(b) }),
    }
}

/// Decode a Hrana v2/v3 typed JSON cell into [`RdbValue`] (compat helper).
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
