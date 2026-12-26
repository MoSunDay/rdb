//! Zero-`openraft` framing, HTTP control-plane query, and `KvMap` utilities
//! shared by SQL distributed RPC, standalone HTTP control, and ORkv cluster
//! admin without pulling legacy `rcache` / `openraft` into the default build.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// Shared replicated KV map handle (`Arc<RwLock<HashMap<String, String>>>`).
pub type KvMap = Arc<RwLock<HashMap<String, String>>>;

/// Maximum framing payload (64 MiB), matching legacy `rcache::transport`.
pub const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_HEAD_BYTES: usize = 64 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Write one length-prefixed frame (`u32` big-endian length + payload).
pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds u32"))?;
    if payload.len() <= 64 * 1024 {
        let mut buf = Vec::with_capacity(4 + payload.len());
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(payload);
        return w.write_all(&buf).await;
    }
    w.write_all(&len.to_be_bytes()).await?;
    w.write_all(payload).await?;
    w.flush().await
}

/// Read one length-prefixed frame (`u32` big-endian length + payload) in
/// bounded chunks so a corrupt length header never triggers a giant allocation.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes exceeds the {MAX_FRAME_BYTES} byte limit"),
        ));
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut remaining = len as usize;
    let mut chunk = vec![0u8; remaining.min(READ_CHUNK_BYTES)];
    while remaining > 0 {
        let want = remaining.min(chunk.len());
        let n = r.read(&mut chunk[..want]).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "frame body truncated: {} of {len} bytes",
                    len as usize - remaining
                ),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        remaining -= n;
    }
    Ok(buf)
}

/// Percent-encode one RFC 3986 query value (`ALPHA / DIGIT / -._~` pass through).
pub fn percent_encode(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Parse URL query parameters (`&`-delimited, `+` -> space, `%XX` hex decode).
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (name, value) = match part.find('=') {
            Some(i) => (&part[..i], &part[i + 1..]),
            None => (part, ""),
        };
        let (Ok(key), Ok(val)) = (query_unescape(name), query_unescape(value)) else {
            continue;
        };
        pairs.push((key, val));
    }
    pairs
}

/// First value matching `key` in a parsed query pair list, or `""` when absent.
pub fn first_param<'a>(params: &'a [(String, String)], key: &str) -> &'a str {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

fn query_unescape(s: &str) -> Result<String, ()> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(());
                }
                let hi = hex_digit(bytes[i + 1]).ok_or(())?;
                let lo = hex_digit(bytes[i + 2]).ok_or(())?;
                out.push(hi * 16 + lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(drop)
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Read an HTTP/1.1 header block up to `\r\n\r\n` with bounded size and timeout.
pub async fn read_head_with_timeout(
    stream: &mut TcpStream,
    budget: Duration,
) -> io::Result<(String, Vec<u8>)> {
    let deadline = tokio::time::Instant::now() + budget;
    let mut buf: Vec<u8> = Vec::new();
    let mut scanned = 0usize;
    loop {
        let mut tmp = [0u8; 512];
        let read = tokio::time::timeout_at(deadline, stream.read(&mut tmp)).await;
        let n = read.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "head timeout"))??;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "head closed early",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        let start = scanned.saturating_sub(3);
        if let Some(off) = buf[start..].windows(4).position(|w| w == b"\r\n\r\n") {
            let head_end = start + off + 4;
            let rest = buf.split_off(head_end);
            return String::from_utf8(buf)
                .map(|h| (h, rest))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "head not UTF-8"));
        }
        scanned = buf.len();
        if buf.len() > MAX_HEAD_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "head too large"));
        }
    }
}

/// Bounded HTTP/1.1 `GET` returning `(status_code, utf8_body)`.
pub async fn http_get_status(url: &str) -> Result<(u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported url: {url}"))?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let io_err = |e: io::Error| e.to_string();

    let connect = tokio::time::timeout(HTTP_CONNECT_TIMEOUT, TcpStream::connect(host)).await;
    let mut stream = connect
        .map_err(|_| format!("connect {host} timed out"))?
        .map_err(io_err)?;

    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.map_err(io_err)?;

    let (head, mut body) = read_head_with_timeout(&mut stream, HTTP_READ_TIMEOUT)
        .await
        .map_err(io_err)?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            format!(
                "malformed status line: {}",
                head.lines().next().unwrap_or("")
            )
        })?;
    let content_length = head.split("\r\n").skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim().eq_ignore_ascii_case("content-length")).then(|| value.trim())
    });

    match content_length.and_then(|v| v.parse::<usize>().ok()) {
        Some(n) => {
            if n > MAX_BODY_BYTES {
                return Err("response body too large".to_string());
            }
            while body.len() < n {
                let mut tmp = vec![0u8; 4096];
                let read = tokio::time::timeout(HTTP_CONNECT_TIMEOUT, stream.read(&mut tmp)).await;
                let got = read
                    .map_err(|_| "read body timed out".to_string())?
                    .map_err(io_err)?;
                if got == 0 {
                    return Err("early eof".to_string());
                }
                body.extend_from_slice(&tmp[..got]);
            }
            body.truncate(n);
        }
        None => loop {
            let mut tmp = vec![0u8; 4096];
            let read = tokio::time::timeout(HTTP_CONNECT_TIMEOUT, stream.read(&mut tmp)).await;
            let got = read
                .map_err(|_| "read body timed out".to_string())?
                .map_err(io_err)?;
            if got == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..got]);
            if body.len() > MAX_BODY_BYTES {
                return Err("response body too large".to_string());
            }
        },
    }
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}
