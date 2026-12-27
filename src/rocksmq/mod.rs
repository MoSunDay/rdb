//! RocksMQ-style minimal HTTP API (P4+WP4): `/produce`, `/consume`
//! (long-poll capable), `/ack`, `/pending`, plus the P3 additions
//! `/produce_batch`, `/ack_batch` (`batch.rs`) and the read-only
//! `/range` replay (`range.rs`) -- all over a hand-rolled
//! HTTP/1.1 listener (the `rcache/http.rs` / `es/http.rs` school; no
//! hyper, no new crates). An independent front, not an rcache import:
//! it talks to the Lite engine through `command::dispatch` (see
//! `api.rs` for why).
//!
//! Transport contract:
//! - keep-alive is the default (HTTP/1.1); `Connection: close` or
//!   HTTP/1.0 closes after the reply. Pipelined bytes left in the
//!   buffer after a body feed the next request;
//! - head capped at 32 KiB (431), body at [`MAX_BODY_BYTES`] = 4 MiB
//!   (413); `Expect: 100-continue` is answered before the body read;
//! - chunked request bodies are refused (501): sized producers always
//!   send Content-Length;
//! - unknown paths 404; known paths with a non-POST method 405;
//!   malformed heads close with a 400;
//! - auth: `rocksmq_token` (empty = off, the default; non-empty =
//!   every route requires `Authorization: Bearer <token>`, 401
//!   otherwise -- the es/s3 token posture, see `auth.rs`);
//! - wiring: `rocksmq_bind` (empty = disabled; the backup listener
//!   never wires this front).
//!
//! Full interface contract + deviations from real RocksMQ:
//! `features/rocksmq-http.md`.

pub mod api;
pub mod auth;
pub mod batch;
pub mod batch_ack_fast;
pub mod batch_fast;
#[cfg(test)]
mod batch_fast_tests;
#[cfg(test)]
mod batch_perf_tests;
pub mod consume_wait;
pub mod guard;
pub mod pending;
pub mod query;
pub mod range;
pub mod respv;

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::state::Shared;

use api::HttpReply;
use query::Query;

/// Request body cap: a RocksMQ-style payload front has no use for
/// multi-megabyte messages; 4 MiB matches the ES front's per-doc
/// ceiling mindset. Over it: 413.
pub const MAX_BODY_BYTES: usize = 4 << 20;
/// `/consume` batch cap (`n` parameter ceiling).
pub const MAX_BATCH: usize = 100;

const MAX_HEAD_BYTES: usize = 32 << 10;
/// One read-step budget (head first byte included): an idle keep-alive
/// connection is dropped silently after it.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const SHRINK_THRESHOLD: usize = 64 * 1024;

/// Bind `addr` ("listen <addr> failed: <err>" on failure, like every
/// other front) synchronously so the caller can inspect `local_addr`.
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Accept loop (the `resp::serve` pattern): one task per connection,
/// 10ms backoff on accept errors so an error storm cannot busy-spin.
pub async fn serve(listener: TcpListener, shared: Arc<Shared>) -> ! {
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let _ = sock.set_nodelay(true);
                let shared = shared.clone();
                tokio::spawn(handle_conn(sock, shared));
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

/// Keep-alive requests until the peer closes, times out or asks for
/// `Connection: close`. One live-connection slot (`guard.rs`, the
/// kafka `ConnGuard` posture) is held for the connection's lifetime.
async fn handle_conn(sock: TcpStream, shared: Arc<Shared>) {
    let cap = guard::cap_of(shared.conf.rocksmq_max_connections);
    let Some(_guard) = guard::ConnGuard::enter(cap) else {
        eprintln!("[rocksmq] connection refused: at cap {cap}");
        return;
    };
    let (mut rd, mut wr) = sock.into_split();
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    loop {
        // ---- head: buffer until CRLFCRLF (cumulative deadline once bytes arrive) ----
        let mut head_deadline: Option<tokio::time::Instant> =
            (!buf.is_empty()).then(|| tokio::time::Instant::now() + READ_TIMEOUT);
        let head_end = loop {
            if let Some(i) = find_head_end(&buf) {
                break i;
            }
            if buf.len() > MAX_HEAD_BYTES {
                let _ = write_reply(
                    &mut wr,
                    &HttpReply::text(431, "request head too large"),
                    false,
                )
                .await;
                return;
            }
            let dl = head_deadline.unwrap_or_else(|| tokio::time::Instant::now() + READ_TIMEOUT);
            match read_some_until(&mut rd, &mut buf, dl).await {
                Some(()) => {
                    if head_deadline.is_none() {
                        head_deadline = Some(tokio::time::Instant::now() + READ_TIMEOUT);
                    }
                }
                None => return, // EOF / error / idle timeout: just close
            }
        };
        let head = match parse_head(&buf[..head_end]) {
            Ok(h) => h,
            Err(e) => {
                let _ = write_reply(&mut wr, &HttpReply::text(400, &e), false).await;
                return;
            }
        };
        buf.drain(..head_end + 4);
        // ---- auth BEFORE 100-continue and body read ----
        let (path, _) = split_target(&head.target);
        if !auth::is_public(path) && !auth::authorized(&head.headers, &shared.conf.rocksmq_token) {
            let _ = write_reply(&mut wr, &auth::deny(), false).await;
            return;
        }
        // ---- body ----
        if head.chunked() {
            let _ = write_reply(
                &mut wr,
                &HttpReply::text(501, "chunked bodies not supported"),
                false,
            )
            .await;
            return;
        }
        let len = head.content_length.unwrap_or(0) as usize;
        if len > MAX_BODY_BYTES {
            let _ = write_reply(
                &mut wr,
                &HttpReply::text(413, "body exceeds 4 MiB limit"),
                false,
            )
            .await;
            return;
        }
        if head.expects_continue() && len > 0 {
            let ok = tokio::time::timeout(
                WRITE_TIMEOUT,
                wr.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
            )
            .await
            .is_ok_and(|r| r.is_ok());
            if !ok {
                return;
            }
        }
        let body_deadline = tokio::time::Instant::now() + BODY_TIMEOUT;
        while buf.len() < len {
            match read_some_until(&mut rd, &mut buf, body_deadline).await {
                Some(()) => {}
                None => return, // truncated body: close without a reply
            }
        }
        let body: Vec<u8> = buf.drain(..len).collect();
        if buf.is_empty() && buf.capacity() > SHRINK_THRESHOLD {
            buf.shrink_to(4096);
        }
        // ---- route + reply ----
        let keep = head.keep_alive();
        let reply = route(&shared, &head, &body).await;
        if write_reply(&mut wr, &reply, keep).await.is_err() {
            return;
        }
        if !keep {
            return;
        }
    }
}

/// One bounded read step up to `deadline`; `None` = EOF, error or timeout.
async fn read_some_until(
    rd: &mut tokio::net::tcp::OwnedReadHalf,
    buf: &mut Vec<u8>,
    deadline: tokio::time::Instant,
) -> Option<()> {
    let mut chunk = [0u8; 4096];
    match tokio::time::timeout_at(deadline, rd.read(&mut chunk)).await {
        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => None,
        Ok(Ok(n)) => {
            buf.extend_from_slice(&chunk[..n]);
            Some(())
        }
    }
}

/// Path (known paths answer; anything else 404) then method (non-POST
/// on a known path 405) -- the order the interface doc promises. The
/// bearer gate (`rocksmq_token`) sits at the single point every route
/// passes through, BEFORE path/method classification (the es/s3
/// posture), so new routes are gated by default; only the constant
/// `auth::PUBLIC_PATHS` list (empty today) can exempt one.
async fn route(shared: &Shared, head: &Head, body: &[u8]) -> HttpReply {
    let (path, raw_query) = split_target(&head.target);
    if !auth::is_public(path) && !auth::authorized(&head.headers, &shared.conf.rocksmq_token) {
        return auth::deny();
    }
    if !matches!(
        path,
        "/produce" | "/consume" | "/ack" | "/pending" | "/produce_batch" | "/ack_batch" | "/range"
    ) {
        return HttpReply::text(404, "not found");
    }
    if head.method != "POST" {
        return HttpReply {
            status: 405,
            content_type: "text/plain",
            body: b"method not allowed".to_vec(),
            allow_post: true,
        };
    }
    let query = match Query::parse(raw_query) {
        Ok(q) => q,
        Err(e) => return HttpReply::text(400, &format!("bad query string: {e}")),
    };
    match path {
        "/produce" => api::produce(shared, &query, body).await,
        "/consume" => consume_wait::consume(shared, &query).await,
        "/pending" => pending::pending(shared, &query).await,
        "/produce_batch" => batch::produce_batch(shared, body).await,
        "/ack_batch" => batch::ack_batch(shared, body).await,
        "/range" => range::range(shared, &query).await,
        _ => api::ack(shared, &query).await,
    }
}

/// Parsed request head: method, target, headers (names lowercased),
/// pre-parsed content-length.
struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    content_length: Option<u64>,
    http11: bool,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn expects_continue(&self) -> bool {
        self.header("expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    }

    fn chunked(&self) -> bool {
        self.header("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    }

    /// HTTP/1.1 defaults to keep-alive; HTTP/1.0 defaults to close; an
    /// explicit `Connection` token overrides either way.
    fn keep_alive(&self) -> bool {
        match self.header("connection").map(|v| v.to_ascii_lowercase()) {
            Some(v) if v.split(',').any(|t| t.trim() == "close") => false,
            Some(v) if v.split(',').any(|t| t.trim() == "keep-alive") => true,
            _ => self.http11,
        }
    }
}

/// Parse the head section (everything before `\r\n\r\n`). Pure.
fn parse_head(bytes: &[u8]) -> Result<Head, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| "request head must be ASCII/UTF-8".to_string())?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or("empty request head")?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or("malformed request line")?;
    let target = parts.next().ok_or("malformed request line")?;
    let version = parts.next().ok_or("malformed request line")?;
    if parts.next().is_some()
        || method.is_empty()
        || !target.starts_with('/')
        || !method
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b'_' || b == b'-')
    {
        return Err("malformed request line".to_string());
    }
    let http11 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        v if v.starts_with("HTTP/1.") => true, // HTTP/1.2-ish: treat as 1.1
        _ => return Err("unsupported HTTP version".to_string()),
    };
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or("malformed header line")?;
        if name.is_empty() || name.contains(' ') {
            return Err("malformed header line".to_string());
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let mut content_length: Option<u64> = None;
    for (n, v) in &headers {
        if n == "content-length" {
            let parsed = v
                .parse::<u64>()
                .map_err(|_| "malformed content-length".to_string())?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err("conflicting content-length".to_string());
                }
            }
            content_length = Some(parsed);
        }
    }
    Ok(Head {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        content_length,
        http11,
    })
}

/// `/path?query` -> (`/path`, `query`); `#fragments` are cut off.
fn split_target(target: &str) -> (&str, &str) {
    let no_frag = target.split('#').next().unwrap_or(target);
    match no_frag.split_once('?') {
        Some((p, q)) => (p, q),
        None => (no_frag, ""),
    }
}

/// Offset of the `\r\n\r\n` head terminator, if fully buffered.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_reply(
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    reply: &HttpReply,
    keep: bool,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n{}\r\n",
        reply.status,
        reason(reply.status),
        reply.content_type,
        reply.body.len(),
        if keep { "keep-alive" } else { "close" },
        if reply.allow_post {
            "Allow: POST\r\n"
        } else {
            ""
        },
    );
    tokio::time::timeout(WRITE_TIMEOUT, async {
        wr.write_all(head.as_bytes()).await?;
        wr.write_all(&reply.body).await?;
        wr.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "OK",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_parsing_and_keep_alive() {
        let h = parse_head(b"POST /produce?channel=a HTTP/1.1\r\nContent-Length: 3").unwrap();
        assert_eq!(h.method, "POST");
        assert_eq!(h.target, "/produce?channel=a");
        assert_eq!(h.content_length, Some(3));
        assert!(h.keep_alive());
        assert!(!h.expects_continue());
        let h = parse_head(b"GET / HTTP/1.0").unwrap();
        assert!(!h.keep_alive());
        let h = parse_head(b"GET / HTTP/1.0\r\nConnection: keep-alive").unwrap();
        assert!(h.keep_alive());
        let h = parse_head(b"POST /produce HTTP/1.1\r\nConnection: close").unwrap();
        assert!(!h.keep_alive());
        let h = parse_head(b"POST /produce HTTP/1.1\r\nTransfer-Encoding: chunked").unwrap();
        assert!(h.chunked());
        assert!(parse_head(b"POST /produce FTP/1.1").is_err());
        assert!(parse_head(b"POST /produce HTTP/1.1\r\nContent-Length: x").is_err());
    }

    #[test]
    fn target_split() {
        assert_eq!(
            split_target("/produce?channel=a&n=2"),
            ("/produce", "channel=a&n=2")
        );
        assert_eq!(split_target("/ack"), ("/ack", ""));
        assert_eq!(split_target("/x?a#f"), ("/x", "a"));
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n\r\n"), Some(14));
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\nX: 1\r\n"), None);
    }
}
