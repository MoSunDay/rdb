//! HTTP/1.1 keep-alive, RFC 9112 chunked transfer decoding, and bounded
//! `Content-Encoding: gzip` decompression for the ES frontend (04-2).

use std::io::Read;

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::time::Instant;

use super::reply::{self, Reply};

/// Whether the connection should stay open after replying (RFC 9112 §9.3).
/// HTTP/1.1 defaults to keep-alive unless `Connection: close`; HTTP/1.0
/// defaults to close unless `Connection: keep-alive`.
pub fn keep_alive_for(version: &str, headers: &[(String, String)]) -> bool {
    let mut saw_close = false;
    let mut saw_keep_alive = false;
    for (n, v) in headers {
        if n == "connection" {
            for tok in v.split(',') {
                let t = tok.trim();
                if t.eq_ignore_ascii_case("close") {
                    saw_close = true;
                } else if t.eq_ignore_ascii_case("keep-alive") {
                    saw_keep_alive = true;
                }
            }
        }
    }
    if saw_close {
        return false;
    }
    if version == "HTTP/1.1" {
        true
    } else {
        saw_keep_alive
    }
}

/// Inspect `Transfer-Encoding` header: returns `Ok(true)` for chunked,
/// `Ok(false)` when absent, or `Err(501)` for unsupported transfer codings.
pub fn parse_transfer_encoding(headers: &[(String, String)]) -> Result<bool, Reply> {
    let mut chunked = false;
    for (n, v) in headers {
        if n == "transfer-encoding" {
            for tok in v.split(',') {
                let t = tok.trim();
                if t.eq_ignore_ascii_case("chunked") {
                    chunked = true;
                } else if !t.is_empty() {
                    return Err(reply::error(
                        501,
                        "not_implemented",
                        &format!("unsupported transfer-encoding [{t}]"),
                    ));
                }
            }
        }
    }
    Ok(chunked)
}

/// Stream-read a chunked HTTP/1.1 body from `buf` + `sock`, preserving any
/// trailing bytes of the next keep-alive request inside `buf`.
pub async fn read_chunked_body(
    sock: &mut TcpStream,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Option<Vec<u8>>, Reply> {
    let mut out = Vec::new();
    let mut tmp = vec![0u8; 32 * 1024];
    loop {
        let line_end = loop {
            if let Some(pos) = find_crlf(buf) {
                break pos;
            }
            if buf.len() > 8192 {
                return Err(reply::error(400, "bad_request", "chunk size line too long"));
            }
            if !read_more(sock, buf, &mut tmp, deadline).await {
                return Ok(None);
            }
        };
        let line = std::str::from_utf8(&buf[..line_end])
            .map_err(|_| reply::error(400, "bad_request", "malformed chunk size"))?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| reply::error(400, "bad_request", "malformed chunk size"))?;
        buf.drain(..line_end + 2);

        if size == 0 {
            // Drain optional trailer headers terminated by an empty CRLF line.
            loop {
                if buf.starts_with(b"\r\n") {
                    buf.drain(..2);
                    return Ok(Some(out));
                }
                if let Some(pos) = find_crlf(buf) {
                    buf.drain(..pos + 2);
                    continue;
                }
                if buf.len() > 16 * 1024 {
                    return Err(reply::error(400, "bad_request", "chunk trailer too long"));
                }
                if !read_more(sock, buf, &mut tmp, deadline).await {
                    return Ok(None);
                }
            }
        }

        if out.len().saturating_add(size) > max_bytes {
            return Err(reply::error(
                413,
                "i_o_exception",
                "chunked request body exceeds the maximum allowed content length",
            ));
        }

        while buf.len() < size + 2 {
            if !read_more(sock, buf, &mut tmp, deadline).await {
                return Ok(None);
            }
        }
        if &buf[size..size + 2] != b"\r\n" {
            return Err(reply::error(
                400,
                "bad_request",
                "missing CRLF after chunk payload",
            ));
        }
        out.extend_from_slice(&buf[..size]);
        buf.drain(..size + 2);
    }
}

/// Decompress `body` when `Content-Encoding: gzip` is present, enforcing a
/// strict output cap (`max_bytes`) against gzip bombs.
pub fn maybe_decompress_gzip(
    headers: &[(String, String)],
    body: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, Reply> {
    let enc = headers
        .iter()
        .find(|(n, _)| n == "content-encoding")
        .map(|(_, v)| v.trim());
    let Some(enc) = enc else {
        return Ok(body);
    };
    if enc.is_empty() || enc.eq_ignore_ascii_case("identity") {
        return Ok(body);
    }
    if !enc.eq_ignore_ascii_case("gzip") {
        return Err(reply::error(
            415,
            "unsupported_media_type",
            &format!("unsupported content-encoding [{enc}]"),
        ));
    }
    if body.is_empty() {
        return Ok(body);
    }
    decompress_gzip_bounded(&body, max_bytes)
}

fn decompress_gzip_bounded(body: &[u8], max_bytes: usize) -> Result<Vec<u8>, Reply> {
    let dec = flate2::read::GzDecoder::new(body);
    let mut limited = dec.take((max_bytes as u64).saturating_add(1));
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| reply::error(400, "bad_request", &format!("invalid gzip body: {e}")))?;
    if out.len() > max_bytes {
        return Err(reply::error(
            413,
            "i_o_exception",
            "decompressed request body exceeds the maximum allowed content length",
        ));
    }
    Ok(out)
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

async fn read_more(
    sock: &mut TcpStream,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_alive_rules_match_http_1_1_and_1_0() {
        assert!(keep_alive_for("HTTP/1.1", &[]));
        assert!(!keep_alive_for(
            "HTTP/1.1",
            &[("connection".into(), "close".into())]
        ));
        assert!(!keep_alive_for("HTTP/1.0", &[]));
        assert!(keep_alive_for(
            "HTTP/1.0",
            &[("connection".into(), "Keep-Alive".into())]
        ));
    }

    #[test]
    fn gzip_decompression_roundtrip_and_cap() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"{\"query\":{\"match_all\":{}}}").unwrap();
        let gz = enc.finish().unwrap();
        let hdrs = vec![("content-encoding".into(), "gzip".into())];
        let out = maybe_decompress_gzip(&hdrs, gz.clone(), 1024).unwrap();
        assert_eq!(out, b"{\"query\":{\"match_all\":{}}}");
        let err = maybe_decompress_gzip(&hdrs, gz, 8).unwrap_err();
        assert_eq!(err.status, 413);
    }
}
