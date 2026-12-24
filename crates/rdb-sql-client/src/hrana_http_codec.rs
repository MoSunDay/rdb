//! Standards-compliant HTTP/1.1 response parser for Hrana transport.
//!
//! Supports case-insensitive header parsing, `Content-Length`,
//! `Transfer-Encoding: chunked` (with optional chunk extensions & trailers),
//! and bounded `Content-Encoding: gzip` decompression (16 MiB cap).

use std::io::Read;

use flate2::read::GzDecoder;
use serde_json::Value as Json;

use crate::types::RdbError;

/// Hard upper bound (16 MiB) on both raw HTTP response bodies and
/// gzip-decompressed payloads to prevent memory exhaustion / gzip bombs.
pub const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum raw HTTP header block size (64 KiB).
pub const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

/// Parsed HTTP/1.1 response status and decoded body bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Parse a raw HTTP/1.1 response buffer into status code and decoded body.
pub fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, RdbError> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| RdbError::Protocol("incomplete HTTP response".into()))?;
    if sep > MAX_HTTP_HEADER_BYTES {
        return Err(RdbError::Protocol("HTTP response headers too large".into()));
    }
    let head_str = std::str::from_utf8(&raw[..sep])
        .map_err(|_| RdbError::Protocol("non-UTF-8 HTTP response head".into()))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| RdbError::Protocol("empty HTTP response".into()))?;
    let status = parse_status_code(status_line)?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    let mut content_encodings: Vec<String> = Vec::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(RdbError::Protocol(format!("malformed HTTP header: {line}")));
        };
        let key = name.trim().to_ascii_lowercase();
        let val = val.trim();
        match key.as_str() {
            "transfer-encoding" => {
                for tok in val.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                    if tok == "chunked" {
                        is_chunked = true;
                    } else if !tok.is_empty() && tok != "identity" {
                        return Err(RdbError::Protocol(format!(
                            "unsupported Transfer-Encoding: {tok}"
                        )));
                    }
                }
            }
            "content-length" => {
                let parsed: usize = val.parse().map_err(|_| {
                    RdbError::Protocol(format!("invalid Content-Length header: {val}"))
                })?;
                if parsed > MAX_HTTP_BODY_BYTES {
                    return Err(RdbError::Protocol(format!(
                        "HTTP Content-Length {parsed} exceeds {MAX_HTTP_BODY_BYTES} byte limit"
                    )));
                }
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err(RdbError::Protocol(
                            "conflicting Content-Length headers".into(),
                        ));
                    }
                }
                content_length = Some(parsed);
            }
            "content-encoding" => {
                for tok in val.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                    if !tok.is_empty() && tok != "identity" {
                        content_encodings.push(tok);
                    }
                }
            }
            _ => {}
        }
    }

    let raw_body = &raw[sep + 4..];
    let framed = if is_chunked {
        decode_chunked(raw_body, MAX_HTTP_BODY_BYTES)?
    } else if let Some(len) = content_length {
        if raw_body.len() < len {
            return Err(RdbError::Protocol(format!(
                "truncated HTTP body: expected {len} bytes, got {}",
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

    let body = apply_content_encodings(framed, &content_encodings, MAX_HTTP_BODY_BYTES)?;
    Ok(HttpResponse { status, body })
}

/// Parse an HTTP/1.1 Hrana response and decode its JSON payload.
pub fn decode_hrana_http_json(raw: &[u8]) -> Result<Json, RdbError> {
    let resp = parse_http_response(raw)?;
    if resp.status == 401 {
        return Err(RdbError::Auth(
            String::from_utf8_lossy(&resp.body).into_owned(),
        ));
    }
    if resp.status != 200 {
        return Err(RdbError::Protocol(format!(
            "HTTP {}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        )));
    }
    serde_json::from_slice(&resp.body).map_err(|e| RdbError::Protocol(format!("bad json: {e}")))
}

fn parse_status_code(status_line: &str) -> Result<u16, RdbError> {
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| RdbError::Protocol("malformed HTTP status line".into()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(RdbError::Protocol(format!(
            "unsupported HTTP version: {version}"
        )));
    }
    parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| RdbError::Protocol("malformed HTTP status line".into()))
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
            // Final 0-length chunk must terminate with `\r\n` or trailers + `\r\n\r\n`.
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
    // Decode in reverse order of application per RFC 9110 §8.4.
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
