//! HTTP/1.1 Keep-Alive request reader and response writer for the Hrana
//! frontend: enforces strict 16 MiB body cap (Content-Length, chunked, and
//! gzip bomb protection) and bounded header/body timeouts.

use std::io::Read;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

/// Maximum allowed HTTP request header section (32 KiB).
pub const MAX_HEAD_BYTES: usize = 32 * 1024;
/// Hard request body size cap (16 MiB) preventing OOM on oversized pipelines.
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Decoded HTTP/1.1 request.
#[derive(Debug, Clone)]
pub struct HttpReq {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Serialized HTTP/1.1 JSON reply.
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

/// Construct a JSON error reply with HTTP `status`.
#[derive(serde::Serialize)]
struct WireErr<'a> {
    message: &'a str,
    code: &'a str,
}

pub fn json_err(status: u16, code: &str, message: &str) -> HttpReply {
    HttpReply {
        status,
        content_type: "application/json",
        body: serde_json::to_vec(&WireErr { message, code }).unwrap_or_default(),
    }
}

/// Construct a `200 OK` JSON reply from a `Serialize` value.
pub fn json_ok<T: serde::Serialize>(val: &T) -> HttpReply {
    HttpReply {
        status: 200,
        content_type: "application/json",
        body: serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec()),
    }
}

/// Construct a `200 OK` binary (`application/x-rdb-bin`) reply (`17-5`).
pub fn bin_ok(body: Vec<u8>) -> HttpReply {
    HttpReply {
        status: 200,
        content_type: super::bin_codec::CONTENT_TYPE_RDB_BIN,
        body,
    }
}

/// Read one HTTP/1.1 request from `sock`, leaving any pipelined/keep-alive
/// trailing bytes intact in `buf`. Returns `Ok(None)` on clean EOF/idle timeout.
pub async fn read_request<S: AsyncRead + Unpin>(
    sock: &mut S,
    buf: &mut Vec<u8>,
    head_timeout: Duration,
    body_timeout: Duration,
) -> Result<Option<(HttpReq, bool)>, HttpReply> {
    let head_deadline = Instant::now() + head_timeout;
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_seq(buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(json_err(431, "HEADER_TOO_LARGE", "headers exceed 32 KiB"));
        }
        if !read_more(sock, buf, &mut tmp, head_deadline).await {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err(json_err(400, "BAD_REQUEST", "incomplete HTTP request head"))
            };
        }
    };

    let head_str = std::str::from_utf8(&buf[..head_end])
        .map_err(|_| json_err(400, "BAD_REQUEST", "non-UTF-8 HTTP request head"))?;
    let ParsedHead {
        method,
        path,
        version,
        headers,
    } = parse_head(head_str)?;
    buf.drain(..head_end + 4);

    let keep_alive = keep_alive_for(&version, &headers);
    let body_deadline = Instant::now() + body_timeout;
    let raw_body = if is_chunked(&headers) {
        read_chunked(sock, buf, MAX_BODY_BYTES, body_deadline)
            .await?
            .ok_or_else(|| json_err(400, "BAD_REQUEST", "truncated chunked body"))?
    } else if let Some(cl) = parse_content_length(&headers)? {
        if cl > MAX_BODY_BYTES {
            return Err(json_err(413, "PAYLOAD_TOO_LARGE", "body exceeds 16 MiB"));
        }
        while buf.len() < cl {
            if !read_more(sock, buf, &mut tmp, body_deadline).await {
                return Err(json_err(400, "BAD_REQUEST", "truncated request body"));
            }
        }
        buf.drain(..cl).collect()
    } else {
        Vec::new()
    };

    let body = maybe_decompress_gzip(&headers, raw_body, MAX_BODY_BYTES)?;
    Ok(Some((
        HttpReq {
            method,
            path,
            headers,
            body,
        },
        keep_alive,
    )))
}

/// Write one HTTP/1.1 JSON response frame onto `sock`.
pub async fn write_reply<S: AsyncWrite + Unpin>(
    sock: &mut S,
    rep: &HttpReply,
    keep_alive: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let reason = status_reason(rep.status);
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut frame = Vec::with_capacity(128 + rep.body.len());
    let _ = write!(
        frame,
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        rep.status,
        rep.content_type,
        rep.body.len()
    );
    frame.extend_from_slice(&rep.body);
    sock.write_all(&frame).await?;
    sock.flush().await
}

/// Decompress `body` when `Content-Encoding: gzip` is present with a hard cap.
pub fn maybe_decompress_gzip(
    headers: &[(String, String)],
    body: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpReply> {
    let Some(enc) = headers
        .iter()
        .find(|(k, _)| k == "content-encoding")
        .map(|(_, v)| v.trim())
    else {
        return Ok(body);
    };
    if enc.is_empty() || enc.eq_ignore_ascii_case("identity") {
        return Ok(body);
    }
    if !enc.eq_ignore_ascii_case("gzip") {
        return Err(json_err(
            415,
            "UNSUPPORTED_MEDIA_TYPE",
            &format!("unsupported content-encoding '{enc}'"),
        ));
    }
    if body.is_empty() {
        return Ok(body);
    }
    let dec = flate2::read::GzDecoder::new(body.as_slice());
    let mut limited = dec.take((max_bytes as u64).saturating_add(1));
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| json_err(400, "BAD_REQUEST", &format!("invalid gzip body: {e}")))?;
    if out.len() > max_bytes {
        return Err(json_err(
            413,
            "PAYLOAD_TOO_LARGE",
            "decompressed body exceeds 16 MiB",
        ));
    }
    Ok(out)
}

struct ParsedHead {
    method: String,
    path: String,
    version: String,
    headers: Vec<(String, String)>,
}

fn parse_head(head: &str) -> Result<ParsedHead, HttpReply> {
    let mut lines = head.split("\r\n");
    let first = lines
        .next()
        .ok_or_else(|| json_err(400, "BAD_REQUEST", "empty HTTP request line"))?;
    let mut parts = first.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| json_err(400, "BAD_REQUEST", "missing HTTP method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| json_err(400, "BAD_REQUEST", "missing HTTP path"))?;
    let version = parts
        .next()
        .ok_or_else(|| json_err(400, "BAD_REQUEST", "missing HTTP version"))?
        .to_string();
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(json_err(505, "HTTP_VERSION", "unsupported HTTP version"));
    }
    let path = target.split('?').next().unwrap_or(target).to_string();
    let mut headers = Vec::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let (name, val) = line
            .split_once(':')
            .ok_or_else(|| json_err(400, "BAD_REQUEST", "malformed HTTP header line"))?;
        headers.push((name.trim().to_ascii_lowercase(), val.trim().to_string()));
    }
    Ok(ParsedHead {
        method,
        path,
        version,
        headers,
    })
}

fn keep_alive_for(version: &str, headers: &[(String, String)]) -> bool {
    let conn = headers
        .iter()
        .find(|(k, _)| k == "connection")
        .map(|(_, v)| v.to_ascii_lowercase());
    match conn.as_deref() {
        Some(v) if v.split(',').any(|t| t.trim() == "close") => false,
        Some(v) if v.split(',').any(|t| t.trim() == "keep-alive") => true,
        _ => version == "HTTP/1.1",
    }
}

fn is_chunked(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k == "transfer-encoding"
            && v.split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
    })
}

fn parse_content_length(headers: &[(String, String)]) -> Result<Option<usize>, HttpReply> {
    let mut found: Option<usize> = None;
    for (_, v) in headers.iter().filter(|(k, _)| k == "content-length") {
        let n = v
            .trim()
            .parse::<usize>()
            .map_err(|_| json_err(400, "BAD_REQUEST", "invalid Content-Length header"))?;
        if found.is_some_and(|prev| prev != n) {
            return Err(json_err(400, "BAD_REQUEST", "conflicting Content-Length"));
        }
        found = Some(n);
    }
    Ok(found)
}

async fn read_chunked<S: AsyncRead + Unpin>(
    sock: &mut S,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Option<Vec<u8>>, HttpReply> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let line_end = loop {
            if let Some(pos) = find_seq(buf, b"\r\n") {
                break pos;
            }
            if buf.len() > 8192 {
                return Err(json_err(400, "BAD_REQUEST", "chunk size line too long"));
            }
            if !read_more(sock, buf, &mut tmp, deadline).await {
                return Ok(None);
            }
        };
        let line = std::str::from_utf8(&buf[..line_end])
            .map_err(|_| json_err(400, "BAD_REQUEST", "malformed chunk size"))?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| json_err(400, "BAD_REQUEST", "malformed chunk size"))?;
        buf.drain(..line_end + 2);
        if size == 0 {
            while !buf.starts_with(b"\r\n") {
                if let Some(pos) = find_seq(buf, b"\r\n") {
                    buf.drain(..pos + 2);
                } else if buf.len() > 16 * 1024 {
                    return Err(json_err(400, "BAD_REQUEST", "chunk trailer too long"));
                } else if !read_more(sock, buf, &mut tmp, deadline).await {
                    return Ok(None);
                }
            }
            buf.drain(..2);
            return Ok(Some(out));
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err(json_err(413, "PAYLOAD_TOO_LARGE", "chunked body > 16 MiB"));
        }
        while buf.len() < size + 2 {
            if !read_more(sock, buf, &mut tmp, deadline).await {
                return Ok(None);
            }
        }
        if &buf[size..size + 2] != b"\r\n" {
            return Err(json_err(400, "BAD_REQUEST", "missing CRLF after chunk"));
        }
        out.extend_from_slice(&buf[..size]);
        buf.drain(..size + 2);
    }
}

fn find_seq(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

async fn read_more<S: AsyncRead + Unpin>(
    sock: &mut S,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
    deadline: Instant,
) -> bool {
    match tokio::time::timeout_at(deadline, sock.read(tmp)).await {
        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => false,
        Ok(Ok(n)) => {
            buf.extend_from_slice(&tmp[..n]);
            true
        }
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Internal Server Error",
    }
}
