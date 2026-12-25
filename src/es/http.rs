//! ES HTTP/1.1 transport: hand-rolled like `rcache/http.rs` and
//! `monitor.rs` (no hyper). v1 contract: ONE request per connection,
//! always `Connection: close`; head capped at 32 KiB, body at 64 MiB;
//! `Expect: 100-continue` is answered before the body read (curl
//! sends it for >1 KiB bodies). Chunked bodies are refused (501) --
//! clients that size their payloads (every ES client) always send
//! Content-Length. Transport hardening (P1/P2): live connections are
//! capped by `es_max_connections` (`guard.rs`, the kafka/rocksmq
//! `ConnGuard` posture) and handler execution is bounded by
//! [`QUERY_TIMEOUT`], so a huge query can no longer pin a task
//! forever (the head/body read timeouts only bound the socket).
//! Auth: a non-empty configured token requires
//! `Authorization: Bearer <token>` (simple compare; not
//! timing-hardened, same as the RESP AUTH path). Handler failures are
//! `Reply`s already; the transport never panics a connection task.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::state::Shared;

use super::guard;
use super::reply::{self, Reply};
use super::router;

/// Bind `addr`. Same contract and error text as `resp::bind` /
/// `sql::front::bind` ("listen <addr> failed: <err>") so startup
/// output stays uniform. Synchronous so the caller can grab
/// `local_addr()` before handing the listener to [`serve`].
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Accept loop: one task per connection, 10ms backoff on accept
/// errors (same policy as `resp::serve`).
pub async fn serve(listener: TcpListener, shared: Arc<Shared>, token: String) {
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let _ = sock.set_nodelay(true);
                let shared = shared.clone();
                let token = token.clone();
                tokio::spawn(handle_conn(sock, shared, token));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

/// One decoded request. `path` = percent-decoded '/'-segments (empty
/// segments dropped); `query` = raw text after '?'.
pub struct Request {
    pub method: String,
    pub raw_path: String,
    pub path: Vec<String>,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

const MAX_HEAD_BYTES: usize = 32 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounds handler execution (full-materialization queries); the
/// head/body read timeouts above only bound the socket.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_KEEPALIVE_REQS: usize = 1_000;

async fn handle_conn(mut sock: TcpStream, shared: Arc<Shared>, token: String) {
    let cap = guard::cap_of(shared.conf.es_max_connections);
    let Some(_guard) = guard::ConnGuard::enter(cap) else {
        eprintln!("[es] connection refused: at cap {cap}");
        return;
    };
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    for req_idx in 0..MAX_KEEPALIVE_REQS {
        let head_timeout = if req_idx == 0 {
            HEAD_TIMEOUT
        } else {
            KEEPALIVE_IDLE_TIMEOUT
        };
        let (rep, keep_alive) = match read_request(&mut sock, &mut buf, &token, head_timeout).await
        {
            Ok(Some((req, ka))) => {
                let rep = if !authorized(&req, &token) {
                    reply::error(
                        401,
                        "security_exception",
                        "missing or invalid bearer credentials",
                    )
                } else {
                    match tokio::time::timeout(QUERY_TIMEOUT, router::route(&shared, &req)).await {
                        Ok(rep) => rep,
                        Err(_) => reply::error(
                            408,
                            "timeout_exception",
                            "request processing exceeded the query timeout",
                        ),
                    }
                };
                (rep, ka && req_idx + 1 < MAX_KEEPALIVE_REQS)
            }
            Ok(None) => break,
            Err(rep) => (rep, false),
        };
        if tokio::time::timeout(WRITE_TIMEOUT, write_reply(&mut sock, &rep, keep_alive))
            .await
            .map_err(|_| ())
            .and_then(|r| r.map_err(|_| ()))
            .is_err()
        {
            break;
        }
        if !keep_alive {
            break;
        }
    }
    let _ = sock.shutdown().await;
}

/// Read one HTTP/1.1 request (head + Content-Length or chunked body + optional
/// gzip decompression), leaving any pipelined/keep-alive tail intact in `buf`.
async fn read_request(
    sock: &mut TcpStream,
    buf: &mut Vec<u8>,
    token: &str,
    head_timeout: Duration,
) -> Result<Option<(Request, bool)>, Reply> {
    let mut chunk = [0u8; 8192];
    let head_deadline = tokio::time::Instant::now() + head_timeout;
    let head_end = loop {
        if let Some(pos) = find_head_end(buf) {
            break pos;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(reply::error(
                413,
                "i_o_exception",
                "request head exceeds the maximum allowed length",
            ));
        }
        let n = match tokio::time::timeout_at(head_deadline, sock.read(&mut chunk)).await {
            Ok(Ok(0)) => return Ok(None),
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => return Ok(None),
        };
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = parse_head(&buf[..head_end]).map_err(|e| reply::error(400, "bad_request", e))?;
    buf.drain(..head_end + 4);
    if !crate::utils::bearer_authorized(&head.headers, token) {
        return Err(reply::error(
            401,
            "security_exception",
            "missing or invalid bearer credentials",
        ));
    }
    let is_chunked = super::http_chunked::parse_transfer_encoding(&head.headers)?;
    if !head.body_semantics() && (head.content_length.unwrap_or(0) > 0 || is_chunked) {
        return Err(reply::error(
            400,
            "illegal_argument_exception",
            "request body is not allowed for this method; resend as POST or PUT",
        ));
    }
    let keep_alive = super::http_chunked::keep_alive_for(&head.version, &head.headers);
    let body_deadline = tokio::time::Instant::now() + BODY_TIMEOUT;
    let raw_body = if is_chunked {
        if head.expects_continue() {
            let _ = tokio::time::timeout(
                WRITE_TIMEOUT,
                sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
            )
            .await;
        }
        match super::http_chunked::read_chunked_body(sock, buf, MAX_BODY_BYTES, body_deadline)
            .await?
        {
            Some(b) => b,
            None => return Ok(None),
        }
    } else {
        let want: u64 = if head.body_semantics() {
            head.content_length.unwrap_or(0)
        } else {
            0
        };
        if want > MAX_BODY_BYTES as u64 {
            return Err(reply::error(
                413,
                "i_o_exception",
                "request body exceeds the maximum allowed content length",
            ));
        }
        if head.expects_continue() && want > 0 {
            let _ = tokio::time::timeout(
                WRITE_TIMEOUT,
                sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
            )
            .await;
        }
        let want_usize = want as usize;
        let mut bchunk = vec![0u8; 64 * 1024];
        while buf.len() < want_usize {
            let need = (want_usize - buf.len()).min(bchunk.len());
            match tokio::time::timeout_at(body_deadline, sock.read(&mut bchunk[..need])).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return Ok(None),
                Ok(Ok(n)) => buf.extend_from_slice(&bchunk[..n]),
            }
        }
        buf.drain(..want_usize).collect()
    };
    let body = super::http_chunked::maybe_decompress_gzip(&head.headers, raw_body, MAX_BODY_BYTES)?;
    build_request(head, body)
        .map(|req| Some((req, keep_alive)))
        .map_err(|e| reply::error(400, "bad_request", e))
}

/// Bearer check: case-insensitive scheme, constant-time exact token compare.
fn authorized(req: &Request, token: &str) -> bool {
    crate::utils::bearer_authorized(&req.headers, token)
}

async fn write_reply(sock: &mut TcpStream, rep: &Reply, keep_alive: bool) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let head = format!(
        "HTTP/1.1 {} {}\r\nX-Elastic-Product: Elasticsearch\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        rep.status,
        reply::reason(rep.status),
        rep.content_type,
        rep.body.len(),
        conn
    );
    if rep.body.len() <= 256 * 1024 {
        let mut buf = Vec::with_capacity(head.len() + rep.body.len());
        buf.extend_from_slice(head.as_bytes());
        buf.extend_from_slice(&rep.body);
        sock.write_all(&buf).await?;
    } else {
        sock.write_all(head.as_bytes()).await?;
        sock.write_all(&rep.body).await?;
    }
    Ok(())
}

/// Offset of the `\r\n\r\n` head terminator, if fully buffered.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Parsed head: method, request target and headers (names
/// lowercased). `content_length` is pre-parsed (malformed values are
/// request errors, like the Go http server).
struct Head {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
    content_length: Option<u64>,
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

    /// Only POST/PUT carry bodies in this frontend.
    fn body_semantics(&self) -> bool {
        self.method == "POST" || self.method == "PUT"
    }
}

/// Parse the head section (everything before `\r\n\r\n`). Pure.
fn parse_head(bytes: &[u8]) -> Result<Head, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "request head must be ASCII/UTF-8")?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or("empty request head")?;
    // request line: `METHOD SP TARGET SP HTTP/1.x`
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or("malformed request line")?;
    let target = parts.next().ok_or("malformed request line")?;
    let version = parts.next().ok_or("malformed request line")?;
    if parts.next().is_some()
        || method.is_empty()
        || !target.starts_with('/')
        || !version.starts_with("HTTP/1.")
        || !method
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b'_' || b == b'-')
    {
        return Err("malformed request line");
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or("malformed header line")?;
        if name.is_empty() || name.contains(' ') {
            return Err("malformed header line");
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let mut content_length: Option<u64> = None;
    for (n, v) in &headers {
        if n == "content-length" {
            let parsed = v.parse::<u64>().map_err(|_| "malformed content-length")?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err("conflicting content-length");
                }
            }
            content_length = Some(parsed);
        }
    }
    Ok(Head {
        method: method.to_string(),
        target: target.to_string(),
        version: version.to_string(),
        headers,
        content_length,
    })
}

/// Target -> (path, query), dropping any `#fragment`.
fn split_target(target: &str) -> (&str, &str) {
    let target = target.split('#').next().unwrap_or(target);
    match target.find('?') {
        Some(i) => (&target[..i], &target[i + 1..]),
        None => (target, ""),
    }
}

/// `%XX` decoding for path segments (`+` stays a literal plus).
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = hex_digit(bytes.get(i + 1).copied()?)?;
                let lo = hex_digit(bytes.get(i + 2).copied()?)?;
                out.push(hi * 16 + lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
#[cfg(test)]
#[path = "http_tests.rs"]
mod http_tests;

/// `/{index}/_doc/{id}` -> `["index", "_doc", "id"]`; empty segments
/// drop, each segment percent-decoded (so `%2F` yields a '/'
/// *inside* a segment -- name validators reject it later).
fn path_segments(path: &str) -> Option<Vec<String>> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect()
}

/// Pure end-to-end parse of one head+body buffer (the incremental
/// socket path runs the same helpers).
fn build_request(head: Head, body: Vec<u8>) -> Result<Request, &'static str> {
    let (raw_path, query) = split_target(&head.target);
    let path = path_segments(raw_path).ok_or("bad percent-escape in path")?;
    Ok(Request {
        method: head.method,
        raw_path: raw_path.to_string(),
        path,
        query: query.to_string(),
        headers: head.headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head_of(req: &str) -> Head {
        let end = find_head_end(req.as_bytes()).expect("head end");
        parse_head(&req.as_bytes()[..end]).expect("head")
    }

    #[test]
    fn request_line_and_headers() {
        let h = head_of("PUT /i%20x/_doc/a%2Fb?op_type=create HTTP/1.1\r\nHost: h\r\nContent-Length: 7\r\n\r\n{\"a\":1}");
        assert_eq!(h.method, "PUT");
        assert_eq!(h.target, "/i%20x/_doc/a%2Fb?op_type=create");
        assert_eq!(h.content_length, Some(7));
        // names lowercased, values trimmed
        assert_eq!(h.header("host"), Some("h"));
        assert_eq!(h.header("CONTENT-LENGTH"), None);
        for bad in [
            "GET / HTTP/1.1 extra\r\n\r\n",
            "G ET / HTTP/1.1\r\n\r\n",
            "GET no-slash HTTP/1.1\r\n\r\n",
            "GET / HTTP/2.0\r\n\r\n",
            "GET\r\n\r\n",
        ] {
            let end = find_head_end(bad.as_bytes()).expect("head end");
            assert!(parse_head(&bad.as_bytes()[..end]).is_err(), "{bad}");
        }
        // malformed content-length is a request error
        let end = find_head_end(b"GET / HTTP/1.1\r\nContent-Length: x\r\n\r\n").unwrap();
        assert!(parse_head(&b"GET / HTTP/1.1\r\nContent-Length: x\r\n\r\n"[..end]).is_err());
    }

    #[test]
    fn target_split_and_percent_decoding() {
        assert_eq!(split_target("/a/b?x=1&y=2"), ("/a/b", "x=1&y=2"));
        assert_eq!(split_target("/a?z#frag"), ("/a", "z"));
        let req = build_request(head_of("GET /i%20x//_doc/a%2Fb?q HTTP/1.1\r\n\r\n"), vec![])
            .expect("request");
        assert_eq!(
            req.path,
            vec!["i x".to_string(), "_doc".to_string(), "a/b".to_string()]
        );
        assert_eq!(req.query, "q");
        assert!(build_request(head_of("GET /a%zz HTTP/1.1\r\n\r\n"), vec![]).is_err());
        assert!(build_request(head_of("GET /a%2 HTTP/1.1\r\n\r\n"), vec![]).is_err());
    }

    #[test]
    fn body_framing_rules() {
        let head = head_of("POST /_bulk HTTP/1.1\r\nContent-Length: 5\r\n\r\n");
        assert_eq!(head.content_length, Some(5));
        assert!(head.body_semantics());
        // GET-style: no body semantics even with a content-length
        let head = head_of("GET / HTTP/1.1\r\nContent-Length: 5\r\n\r\n");
        assert!(!head.body_semantics());
        // 100-continue is detected case-insensitively
        let head = head_of("POST / HTTP/1.1\r\nExpect: 100-Continue\r\nContent-Length: 9\r\n\r\n");
        assert!(head.expects_continue());
    }

    #[test]
    fn bearer_authorization() {
        let req = |v: &str| {
            build_request(
                head_of(&format!("GET / HTTP/1.1\r\nAuthorization: {v}\r\n\r\n")),
                vec![],
            )
            .unwrap()
        };
        assert!(authorized(&req("Bearer tok"), "tok"));
        assert!(authorized(&req("  bearer tok "), "tok"));
        assert!(!authorized(&req("  bearer TOK "), "tok"));
        assert!(!authorized(&req("Bearer nope"), "tok"));
        assert!(!authorized(&req("Basic dXNlcg=="), "tok"));
        assert!(authorized(&req("Bearer anything"), "")); // no token configured
    }
}
