//! Strict HTTP/1.1 response parser + streaming Keep-Alive reader for
//! `rdb-sql-client` (`09-1` & `10-4` T13/T16): case-insensitive headers,
//! `Content-Length`, `Transfer-Encoding: chunked`, bounded `gzip` decompression,
//! and strongly-typed zero-`Value` JSON decoding.

use std::io::Read;
use std::time::Duration;

use flate2::read::GzDecoder;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::types::RdbError;

/// Maximum response body size after chunked/gzip decoding (16 MiB).
pub const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum HTTP response header block size (64 KiB).
pub const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepAliveHttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub keep_alive: bool,
}

struct ParsedHeaders {
    status: u16,
    content_length: Option<usize>,
    is_chunked: bool,
    content_encodings: Vec<String>,
    keep_alive: bool,
}

fn parse_headers_block(head_bytes: &[u8]) -> Result<ParsedHeaders, RdbError> {
    if head_bytes.len() > MAX_HTTP_HEADER_BYTES {
        return Err(RdbError::Protocol("HTTP response headers too large".into()));
    }
    let head = std::str::from_utf8(head_bytes)
        .map_err(|_| RdbError::Protocol("non-UTF-8 HTTP response headers".into()))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| RdbError::Protocol("empty HTTP response".into()))?;
    let (status, is_http10) = parse_status_line(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut content_encodings: Vec<String> = Vec::new();
    let mut conn_close = false;
    let mut conn_keep_alive = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((raw_name, raw_val)) = line.split_once(':') else {
            return Err(RdbError::Protocol(format!(
                "malformed HTTP header line: {line}"
            )));
        };
        let name = raw_name.trim();
        let val = raw_val.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = val
                .parse::<usize>()
                .map_err(|_| RdbError::Protocol(format!("invalid Content-Length: {val}")))?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(RdbError::Protocol(
                        "conflicting Content-Length headers".into(),
                    ));
                }
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            for token in val.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                if token == "chunked" {
                    is_chunked = true;
                } else if token.is_empty() || token == "identity" {
                    continue;
                } else {
                    return Err(RdbError::Protocol(format!(
                        "unsupported Transfer-Encoding: {token}"
                    )));
                }
            }
        } else if name.eq_ignore_ascii_case("content-encoding") {
            for token in val.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                if token.is_empty() || token == "identity" {
                    continue;
                }
                content_encodings.push(token);
            }
        } else if name.eq_ignore_ascii_case("connection") {
            for token in val.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                if token == "close" {
                    conn_close = true;
                } else if token == "keep-alive" {
                    conn_keep_alive = true;
                }
            }
        }
    }

    let keep_alive = if conn_close {
        false
    } else if is_http10 {
        conn_keep_alive
    } else {
        true
    };
    Ok(ParsedHeaders {
        status,
        content_length,
        is_chunked,
        content_encodings,
        keep_alive,
    })
}

/// Parse one complete raw HTTP/1.1 response buffer (used by tests & `Connection: close`).
pub fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, RdbError> {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| RdbError::Protocol("malformed HTTP response: missing header CRLF".into()))?;
    let hdr = parse_headers_block(&raw[..head_end])?;
    let raw_body = &raw[head_end + 4..];

    let framed = if hdr.is_chunked {
        decode_chunked(raw_body, MAX_HTTP_BODY_BYTES)?
    } else if let Some(len) = hdr.content_length {
        if len > MAX_HTTP_BODY_BYTES {
            return Err(RdbError::Protocol(format!(
                "HTTP response body exceeds {MAX_HTTP_BODY_BYTES} byte limit"
            )));
        }
        if raw_body.len() < len {
            return Err(RdbError::Protocol(format!(
                "truncated HTTP response body: expected {len} bytes, got {}",
                raw_body.len()
            )));
        }
        raw_body[..len].to_vec()
    } else {
        if raw_body.len() > MAX_HTTP_BODY_BYTES {
            return Err(RdbError::Protocol(format!(
                "HTTP response body exceeds {MAX_HTTP_BODY_BYTES} byte limit"
            )));
        }
        raw_body.to_vec()
    };

    let body = apply_content_encodings(framed, &hdr.content_encodings, MAX_HTTP_BODY_BYTES)?;
    Ok(HttpResponse {
        status: hdr.status,
        body,
    })
}

/// Stream-read exactly ONE HTTP/1.1 response from `sock` preserving any carry
/// bytes for Keep-Alive reuse (`10-4` T13).
pub async fn read_http_response_stream<S: AsyncRead + Unpin>(
    sock: &mut S,
    carry: &mut Vec<u8>,
    io_timeout: Duration,
) -> Result<KeepAliveHttpResponse, RdbError> {
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(pos) = carry.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if carry.len() > MAX_HTTP_HEADER_BYTES {
            return Err(RdbError::Protocol("HTTP response headers too large".into()));
        }
        let n = tokio::time::timeout(io_timeout, sock.read(&mut tmp))
            .await
            .map_err(|_| RdbError::Io("hrana http header read timeout".into()))?
            .map_err(|e| RdbError::Io(e.to_string()))?;
        if n == 0 {
            return Err(RdbError::Io(
                "hrana peer closed before response headers".into(),
            ));
        }
        carry.extend_from_slice(&tmp[..n]);
    };

    let hdr = parse_headers_block(&carry[..head_end])?;
    let body_start = head_end + 4;
    let mut keep_alive = hdr.keep_alive;

    let framed = if hdr.is_chunked {
        let mut cursor = body_start;
        let mut out = Vec::new();
        loop {
            let line_end = loop {
                if let Some(rel) = carry[cursor..].windows(2).position(|w| w == b"\r\n") {
                    break cursor + rel;
                }
                if carry.len() - cursor > 1024 {
                    return Err(RdbError::Protocol("chunk size line too long".into()));
                }
                let n = tokio::time::timeout(io_timeout, sock.read(&mut tmp))
                    .await
                    .map_err(|_| RdbError::Io("hrana chunk header read timeout".into()))?
                    .map_err(|e| RdbError::Io(e.to_string()))?;
                if n == 0 {
                    return Err(RdbError::Io("truncated chunked size line".into()));
                }
                carry.extend_from_slice(&tmp[..n]);
            };
            let line = std::str::from_utf8(&carry[cursor..line_end])
                .map_err(|_| RdbError::Protocol("non-UTF-8 chunk size".into()))?;
            let size_hex = line.split(';').next().unwrap_or("").trim();
            if size_hex.is_empty() {
                return Err(RdbError::Protocol("empty chunk size".into()));
            }
            let chunk_len = usize::from_str_radix(size_hex, 16)
                .map_err(|_| RdbError::Protocol(format!("invalid hex chunk size: {size_hex}")))?;
            cursor = line_end + 2;

            if chunk_len == 0 {
                // Consume final `\r\n` or trailer block ending `\r\n\r\n`.
                let consumed = loop {
                    let rem = &carry[cursor..];
                    if rem.starts_with(b"\r\n") {
                        break cursor + 2;
                    }
                    if let Some(rel) = rem.windows(4).position(|w| w == b"\r\n\r\n") {
                        break cursor + rel + 4;
                    }
                    if rem.len() > MAX_HTTP_HEADER_BYTES {
                        return Err(RdbError::Protocol("chunked trailer too large".into()));
                    }
                    let n = tokio::time::timeout(io_timeout, sock.read(&mut tmp))
                        .await
                        .map_err(|_| RdbError::Io("hrana chunk trailer timeout".into()))?
                        .map_err(|e| RdbError::Io(e.to_string()))?;
                    if n == 0 {
                        return Err(RdbError::Io("missing chunked terminator CRLF".into()));
                    }
                    carry.extend_from_slice(&tmp[..n]);
                };
                carry.drain(..consumed);
                break out;
            }

            if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
                return Err(RdbError::Protocol(format!(
                    "chunked HTTP body exceeds {MAX_HTTP_BODY_BYTES} byte limit"
                )));
            }
            let needed = cursor + chunk_len + 2;
            while carry.len() < needed {
                let n = tokio::time::timeout(io_timeout, sock.read(&mut tmp))
                    .await
                    .map_err(|_| RdbError::Io("hrana chunk payload timeout".into()))?
                    .map_err(|e| RdbError::Io(e.to_string()))?;
                if n == 0 {
                    return Err(RdbError::Io("truncated HTTP chunk payload".into()));
                }
                carry.extend_from_slice(&tmp[..n]);
            }
            out.extend_from_slice(&carry[cursor..cursor + chunk_len]);
            if &carry[cursor + chunk_len..cursor + chunk_len + 2] != b"\r\n" {
                return Err(RdbError::Protocol(
                    "missing CRLF after HTTP chunk payload".into(),
                ));
            }
            cursor = needed;
        }
    } else if let Some(len) = hdr.content_length {
        if len > MAX_HTTP_BODY_BYTES {
            return Err(RdbError::Protocol(format!(
                "HTTP response body exceeds {MAX_HTTP_BODY_BYTES} byte limit"
            )));
        }
        let needed = body_start + len;
        if carry.len() < needed {
            carry.reserve(needed - carry.len());
            while carry.len() < needed {
                let n = tokio::time::timeout(io_timeout, sock.read(&mut tmp))
                    .await
                    .map_err(|_| RdbError::Io("hrana http body read timeout".into()))?
                    .map_err(|e| RdbError::Io(e.to_string()))?;
                if n == 0 {
                    return Err(RdbError::Io(format!(
                        "truncated HTTP body: expected {len}, got {}",
                        carry.len().saturating_sub(body_start)
                    )));
                }
                carry.extend_from_slice(&tmp[..n]);
            }
        }
        let out = carry[body_start..needed].to_vec();
        carry.drain(..needed);
        out
    } else {
        keep_alive = false;
        loop {
            let n = tokio::time::timeout(io_timeout, sock.read(&mut tmp))
                .await
                .map_err(|_| RdbError::Io("hrana http eof read timeout".into()))?
                .map_err(|e| RdbError::Io(e.to_string()))?;
            if n == 0 {
                break;
            }
            carry.extend_from_slice(&tmp[..n]);
            if carry.len() - body_start > MAX_HTTP_BODY_BYTES {
                return Err(RdbError::Protocol(format!(
                    "HTTP response body exceeds {MAX_HTTP_BODY_BYTES} byte limit"
                )));
            }
        }
        let out = carry[body_start..].to_vec();
        carry.clear();
        out
    };

    let body = apply_content_encodings(framed, &hdr.content_encodings, MAX_HTTP_BODY_BYTES)?;
    Ok(KeepAliveHttpResponse {
        status: hdr.status,
        body,
        keep_alive,
    })
}

/// Validate status and decode a strongly-typed JSON payload directly without
/// building an intermediate `serde_json::Value` tree (`10-4` T16).
pub fn decode_hrana_http_typed<T: DeserializeOwned>(
    status: u16,
    body: &[u8],
) -> Result<T, RdbError> {
    if status == 401 {
        return Err(RdbError::Auth(String::from_utf8_lossy(body).into_owned()));
    }
    if status != 200 {
        return Err(RdbError::Protocol(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(body)
        )));
    }
    serde_json::from_slice(body).map_err(|e| RdbError::Protocol(format!("bad json: {e}")))
}

/// Parse an HTTP/1.1 Hrana response and decode its JSON payload (test helper).
pub fn decode_hrana_http_json(raw: &[u8]) -> Result<Json, RdbError> {
    let resp = parse_http_response(raw)?;
    decode_hrana_http_typed(resp.status, &resp.body)
}

fn parse_status_line(status_line: &str) -> Result<(u16, bool), RdbError> {
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| RdbError::Protocol("malformed HTTP status line".into()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(RdbError::Protocol(format!(
            "unsupported HTTP version: {version}"
        )));
    }
    let code = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| RdbError::Protocol("malformed HTTP status line".into()))?;
    Ok((code, version == "HTTP/1.0"))
}

/// Decode an RFC 9112 `Transfer-Encoding: chunked` payload with a strict cap.
pub fn decode_chunked(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, RdbError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let crlf = input[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| RdbError::Protocol("truncated chunked size line".into()))?;
        let line = std::str::from_utf8(&input[pos..pos + crlf])
            .map_err(|_| RdbError::Protocol("non-UTF-8 chunk size".into()))?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() {
            return Err(RdbError::Protocol("empty chunk size".into()));
        }
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| RdbError::Protocol(format!("invalid hex chunk size: {size_hex}")))?;
        pos += crlf + 2;

        if chunk_len == 0 {
            let rem = &input[pos..];
            if rem.starts_with(b"\r\n") || rem.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(out);
            }
            return Err(RdbError::Protocol("missing chunked terminator CRLF".into()));
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(RdbError::Protocol(format!(
                "chunked HTTP body exceeds {max_bytes} byte limit"
            )));
        }
        if input.len().saturating_sub(pos) < chunk_len + 2 {
            return Err(RdbError::Protocol("truncated HTTP chunk payload".into()));
        }
        out.extend_from_slice(&input[pos..pos + chunk_len]);
        pos += chunk_len;
        if &input[pos..pos + 2] != b"\r\n" {
            return Err(RdbError::Protocol(
                "missing CRLF after HTTP chunk payload".into(),
            ));
        }
        pos += 2;
    }
}

fn apply_content_encodings(
    mut body: Vec<u8>,
    encodings: &[String],
    max_bytes: usize,
) -> Result<Vec<u8>, RdbError> {
    for enc in encodings.iter().rev() {
        match enc.as_str() {
            "gzip" | "x-gzip" => {
                body = decode_gzip_bounded(&body, max_bytes)?;
            }
            other => {
                return Err(RdbError::Protocol(format!(
                    "unsupported Content-Encoding: {other}"
                )));
            }
        }
    }
    Ok(body)
}

/// Decompress gzip payload with a strict output cap to defeat gzip bombs.
pub fn decode_gzip_bounded(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, RdbError> {
    let decoder = GzDecoder::new(input);
    let mut limited = decoder.take((max_bytes as u64).saturating_add(1));
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| RdbError::Protocol(format!("invalid gzip HTTP body: {e}")))?;
    if out.len() > max_bytes {
        return Err(RdbError::Protocol(format!(
            "gzip HTTP response exceeds {max_bytes} byte limit"
        )));
    }
    Ok(out)
}
