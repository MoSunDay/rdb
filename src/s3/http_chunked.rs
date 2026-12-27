//! Pure-Rust streaming RFC 7230 `Transfer-Encoding: chunked` decoder for S3 (`14-2`).
//! Supports streaming directly to a staged file with incremental MD5 hashing
//! (for `PUT` objects & `UploadPart`) as well as bounded in-memory reads
//! (for `CompleteMultipartUpload` XML).

use std::io;
use std::path::Path;

use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::http::{BODY_TIMEOUT, CHUNK};

/// Request body framing negotiated by `s3/http.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyFraming {
    Fixed(u64),
    Chunked,
}

fn bad_chunk(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn eof_err(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, msg)
}

async fn fill_until(
    sock: &mut TcpStream,
    buf: &mut Vec<u8>,
    need: usize,
) -> io::Result<()> {
    let mut tmp = [0u8; 8192];
    while buf.len() < need {
        let n = tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut tmp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "chunked body timeout"))??;
        if n == 0 {
            return Err(eof_err("peer closed mid-chunk"));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(())
}

pub(crate) async fn read_crlf_line(sock: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<Vec<u8>> {
    const MAX_LINE: usize = 8192;
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = buf[..pos].to_vec();
            buf.drain(..pos + 2);
            return Ok(line);
        }
        if buf.len() > MAX_LINE {
            return Err(bad_chunk("chunk header line exceeds 8 KiB"));
        }
        let n = tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut tmp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "chunk header timeout"))??;
        if n == 0 {
            return Err(eof_err("peer closed before chunk header"));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

pub(crate) fn parse_chunk_size(line: &[u8]) -> io::Result<u64> {
    let text = std::str::from_utf8(line).map_err(|_| bad_chunk("non-UTF8 chunk size"))?;
    let hex_part = text.split(';').next().unwrap_or("").trim();
    if hex_part.is_empty() || hex_part.len() > 16 {
        return Err(bad_chunk("malformed chunk size"));
    }
    u64::from_str_radix(hex_part, 16).map_err(|_| bad_chunk("invalid hex chunk size"))
}

pub(crate) async fn consume_crlf(sock: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<()> {
    fill_until(sock, buf, 2).await?;
    if &buf[..2] != b"\r\n" {
        return Err(bad_chunk("missing CRLF after chunk payload"));
    }
    buf.drain(..2);
    Ok(())
}

pub(crate) async fn drain_trailers(sock: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<()> {
    for _ in 0..64 {
        let line = read_crlf_line(sock, buf).await?;
        if line.is_empty() {
            return Ok(());
        }
    }
    Err(bad_chunk("too many chunked trailer lines"))
}

/// Stream a `Transfer-Encoding: chunked` body directly into `tmp` while hashing MD5.
/// Returns `(quoted_etag, raw_md5, total_bytes)`.
pub(crate) async fn read_chunked_to_file(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    tmp: &Path,
    max_bytes: u64,
) -> io::Result<(String, [u8; 16], u64)> {
    let mut file = tokio::fs::File::create(tmp).await?;
    let mut hasher = Md5::new();
    let mut total = 0u64;
    let mut io_buf = vec![0u8; CHUNK];
    loop {
        let line = read_crlf_line(sock, leftover).await?;
        let chunk_len = parse_chunk_size(&line)?;
        if chunk_len == 0 {
            drain_trailers(sock, leftover).await?;
            break;
        }
        total = total
            .checked_add(chunk_len)
            .ok_or_else(|| bad_chunk("chunk size overflow"))?;
        if total > max_bytes {
            return Err(bad_chunk("chunked body exceeds max limit"));
        }
        let mut rem = chunk_len;
        while rem > 0 {
            if !leftover.is_empty() {
                let take = (rem as usize).min(leftover.len());
                hasher.update(&leftover[..take]);
                file.write_all(&leftover[..take]).await?;
                leftover.drain(..take);
                rem -= take as u64;
                continue;
            }
            let want = (rem as usize).min(io_buf.len());
            let n = tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut io_buf[..want]))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "chunk payload timeout"))??;
            if n == 0 {
                return Err(eof_err("peer closed mid-chunk payload"));
            }
            hasher.update(&io_buf[..n]);
            file.write_all(&io_buf[..n]).await?;
            rem -= n as u64;
        }
        consume_crlf(sock, leftover).await?;
    }
    file.sync_all().await?;
    let digest: [u8; 16] = hasher.finalize().into();
    Ok((format!("\"{}\"", hex::encode(digest)), digest, total))
}

/// Decode a bounded `Transfer-Encoding: chunked` body into memory (e.g. XML manifest).
pub(crate) async fn read_chunked_bytes(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = read_crlf_line(sock, leftover).await?;
        let chunk_len = parse_chunk_size(&line)?;
        if chunk_len == 0 {
            drain_trailers(sock, leftover).await?;
            break;
        }
        let next_total = (out.len() as u64)
            .checked_add(chunk_len)
            .ok_or_else(|| bad_chunk("chunk size overflow"))?;
        if next_total > max_bytes {
            return Err(bad_chunk("chunked XML body exceeds max limit"));
        }
        let want = chunk_len as usize;
        fill_until(sock, leftover, want).await?;
        out.extend_from_slice(&leftover[..want]);
        leftover.drain(..want);
        consume_crlf(sock, leftover).await?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_sizes_with_extensions() {
        assert_eq!(parse_chunk_size(b"a").unwrap(), 10);
        assert_eq!(parse_chunk_size(b"1F;chunk-signature=abc").unwrap(), 31);
        assert_eq!(parse_chunk_size(b"0").unwrap(), 0);
        assert!(parse_chunk_size(b"").is_err());
        assert!(parse_chunk_size(b"zz").is_err());
    }
}
