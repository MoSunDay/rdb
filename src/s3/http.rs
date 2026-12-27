//! S3 HTTP/1.1 transport, hand-rolled like `es/http.rs` (no hyper):
//! ONE request per connection, always `Connection: close` -- aws
//! cli/boto3/curl all cope, and framing stays trivial. Head capped at
//! 64 KiB (431), body at 1 GiB (413); `Expect: 100-continue` is
//! answered before the body read; chunked bodies are refused (501).
//! Auth is a configured Bearer token (NOT SigV4; same posture as
//! `es_token` -- bind to a trusted network). Routing itself lives in
//! `router.rs`; this file owns the wire: framing, auth, request
//! parsing and response serialization (large bodies stream from disk
//! in 64 KiB chunks; PUT bodies stream into the staged tmp file).

use std::fmt::Write as _;
use std::io::IoSlice;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::state::Shared;

use super::object::{self, ObjectStore};
use super::{http_date_cached, now_ms, request_id, xml};

const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Request-body ceiling: 1 GiB (the S3 single-PUT class).
pub(crate) const MAX_BODY_BYTES: u64 = 1 << 30;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE_IDLE: Duration = Duration::from_secs(30);
const MAX_KEEP_ALIVE_REQS: usize = 10_000;
pub(crate) const BODY_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_S3_CONNS: usize = 4096;
/// GET streaming chunk; also the PUT staging buffer.
pub(crate) const CHUNK: usize = 64 * 1024;

/// Bind `addr` ("listen <addr> failed: <err>", like every front).
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Accept loop: one task per connection, 10ms backoff on accept
/// errors. Config snapshot happens once up front (same defaults as
/// `checkpoint::spawn_publisher`).
pub async fn serve(listener: TcpListener, shared: Arc<Shared>) {
    let conf = &shared.conf;
    let bucket = if conf.s3_bucket.is_empty() {
        "rdb".to_string()
    } else {
        conf.s3_bucket.clone()
    };
    let root = if conf.s3_store_path.is_empty() {
        PathBuf::from(&conf.store_path).join("s3")
    } else {
        PathBuf::from(&conf.s3_store_path)
    };
    let ctx = match object::open(&root) {
        Ok(store) => Arc::new(Ctx {
            store,
            token: conf.s3_token.clone(),
            cluster: None,
        }),
        Err(e) => {
            eprintln!("s3: open object store at {} failed: {e}", root.display());
            return;
        }
    };
    eprintln!(
        "s3: front bound for bucket \"{bucket}\" under {}",
        root.display()
    );
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_S3_CONNS));
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let _ = sock.set_nodelay(true);
                let Ok(permit) = sem.clone().try_acquire_owned() else {
                    continue;
                };
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(sock, ctx).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

/// Per-listener snapshot: store handle + bearer token.
pub(crate) struct Ctx {
    pub(crate) store: ObjectStore,
    pub(crate) token: String,
    pub(crate) cluster: Option<Arc<super::cluster_backend::S3ClusterBackend>>,
}

/// One parsed request: routing info + lowercased headers + query.
pub(crate) struct Req {
    pub(crate) method: String,
    pub(crate) bucket: String,
    /// `None` = `/<bucket>` (bucket level); `Some(k)` = object level
    /// (possibly `""` for `/<bucket>/` bucket queries).
    pub(crate) key: Option<String>,
    pub(crate) query: Vec<(String, String)>,
    pub(crate) headers: Vec<(String, String)>,
}

impl Req {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
    pub(crate) fn q(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Reply carrier; the body may stream from a file (path, offset, len).
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) content_type: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Body,
}

pub(crate) enum Body {
    Empty,
    Bytes(Vec<u8>),
    File(PathBuf, u64, u64),
    ExtentStream {
        cluster: Arc<crate::extent::ReplicatedExtentCluster>,
        meta: Arc<crate::extent::meta_plane::ExtentMetaPlane>,
        chunks: Vec<crate::extent::meta_schema::ChunkRef>,
        start_offset: u64,
        total_len: u64,
    },
}

impl Response {
    fn len(&self) -> u64 {
        match &self.body {
            Body::Empty => 0,
            Body::Bytes(b) => b.len() as u64,
            Body::File(_, _, n) => *n,
            Body::ExtentStream { total_len, .. } => *total_len,
        }
    }
}

pub(crate) fn xml_reply(status: u16, doc: String) -> Response {
    Response {
        status,
        content_type: "application/xml".to_string(),
        headers: Vec::new(),
        body: Body::Bytes(doc.into_bytes()),
    }
}

pub(crate) fn error_reply(status: u16, code: &str, msg: &str, resource: &str) -> Response {
    xml_reply(status, xml::error(code, msg, resource))
}

pub(crate) fn method_not_allowed(resource: &str) -> Response {
    error_reply(
        405,
        "MethodNotAllowed",
        "method not allowed against this resource",
        resource,
    )
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Error",
    }
}

/// Bearer check; BOTH sides are lowercased (the scheme is
/// case-insensitive and a mixed-case configured token must still
/// match) -- same posture as `es/http.rs::authorized`.
pub(crate) fn authorized(headers: &[(String, String)], token: &str) -> bool {
    crate::utils::bearer_authorized(headers, token)
}

/// Header values we are willing to store and echo back: no control
/// bytes -- a bare CR/LF inside a stored Content-Type would split the
/// response head on GET (response-header injection).
pub(crate) fn valid_header_value(v: &str) -> bool {
    !v.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Strip CR/LF/NUL before a value enters the response head (defense
/// in depth behind `valid_header_value`).
fn sanitize_header_value(v: &str) -> String {
    v.chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .collect()
}

fn wants_keep_alive(headers: &[(String, String)], is_http10: bool) -> bool {
    let conn = headers
        .iter()
        .find(|(n, _)| n == "connection")
        .map(|(_, v)| v.to_ascii_lowercase());
    match conn.as_deref() {
        Some(v) if v.contains("close") => false,
        Some(v) if v.contains("keep-alive") => true,
        _ => !is_http10,
    }
}

async fn handle_conn(mut sock: TcpStream, ctx: Arc<Ctx>) {
    let mut leftover: Vec<u8> = Vec::with_capacity(4096);
    for req_idx in 0..MAX_KEEP_ALIVE_REQS {
        let timeout = if req_idx == 0 {
            HEAD_TIMEOUT
        } else {
            KEEP_ALIVE_IDLE
        };
        let (head, is_http10) = match read_head(&mut sock, &mut leftover, timeout).await {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(rep) => return reply_and_close(&mut sock, rep).await,
        };
        if !authorized(&head.headers, &ctx.token) {
            return reply_and_close(
                &mut sock,
                error_reply(
                    401,
                    "AccessDenied",
                    "missing or invalid bearer credentials",
                    "/",
                ),
            )
            .await;
        }
        let te = head
            .headers
            .iter()
            .find(|(n, _)| n == "transfer-encoding")
            .map(|(_, v)| v.trim().to_ascii_lowercase());
        let framing = match te.as_deref() {
            Some(v) if v == "chunked" || v.ends_with(", chunked") => {
                super::http_chunked::BodyFraming::Chunked
            }
            Some(_) => {
                return reply_and_close(
                    &mut sock,
                    error_reply(
                        501,
                        "NotImplemented",
                        "only chunked transfer encoding is supported",
                        "/",
                    ),
                )
                .await;
            }
            None => {
                let is_copy = head.method == "PUT"
                    && head.headers.iter().any(|(n, _)| n == "x-amz-copy-source");
                let len = if head.method == "PUT" {
                    match head.content_length {
                        Some(n) => n,
                        None if is_copy => 0,
                        None => {
                            return reply_and_close(
                                &mut sock,
                                error_reply(
                                    411,
                                    "MissingContentLength",
                                    "PUT requires a Content-Length header",
                                    "/",
                                ),
                            )
                            .await;
                        }
                    }
                } else if head.method == "POST" {
                    head.content_length.unwrap_or(0)
                } else {
                    0
                };
                if len > MAX_BODY_BYTES {
                    return reply_and_close(
                        &mut sock,
                        error_reply(
                            413,
                            "EntityTooLarge",
                            "request body exceeds the 1 GiB limit",
                            "/",
                        ),
                    )
                    .await;
                }
                super::http_chunked::BodyFraming::Fixed(len)
            }
        };
        let expects_continue = head
            .headers
            .iter()
            .any(|(n, v)| n == "expect" && v.eq_ignore_ascii_case("100-continue"));
        let has_body = matches!(framing, super::http_chunked::BodyFraming::Chunked)
            || matches!(framing, super::http_chunked::BodyFraming::Fixed(n) if n > 0);
        if expects_continue && has_body {
            let _ = tokio::time::timeout(
                WRITE_TIMEOUT,
                sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),
            )
            .await;
        }
        let mut keep_alive =
            req_idx + 1 < MAX_KEEP_ALIVE_REQS && wants_keep_alive(&head.headers, is_http10);
        let rep = match build_req(&head) {
            Ok(req) => super::router::route(&ctx, req, &mut sock, &mut leftover, framing).await,
            Err(e) => {
                keep_alive = false;
                error_reply(400, "BadRequest", &e, "/")
            }
        };
        if has_body && rep.status >= 400 {
            keep_alive = false;
        }
        if write_response(&mut sock, &rep, head.method == "HEAD", keep_alive)
            .await
            .is_err()
            || !keep_alive
        {
            let _ = sock.shutdown().await;
            return;
        }
    }
    let _ = sock.shutdown().await;
}

async fn reply_and_close(sock: &mut TcpStream, rep: Response) {
    let _ = write_response(sock, &rep, false, false).await;
    let _ = sock.shutdown().await;
}

/// Serialize + send. Combines headers and small `Body::Bytes` into a single
/// `write_all` syscall and supports HTTP/1.1 Keep-Alive (`15-3`).
async fn write_two_slices(sock: &mut TcpStream, a: &[u8], b: &[u8]) -> std::io::Result<()> {
    let mut off_a = 0usize;
    let mut off_b = 0usize;
    while off_a < a.len() || off_b < b.len() {
        let n = if off_a < a.len() && off_b < b.len() {
            let bufs = [IoSlice::new(&a[off_a..]), IoSlice::new(&b[off_b..])];
            sock.write_vectored(&bufs).await?
        } else if off_a < a.len() {
            sock.write(&a[off_a..]).await?
        } else {
            sock.write(&b[off_b..]).await?
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write response",
            ));
        }
        let take_a = n.min(a.len() - off_a);
        off_a += take_a;
        off_b += n - take_a;
    }
    Ok(())
}

async fn write_response(
    sock: &mut TcpStream,
    rep: &Response,
    is_head: bool,
    keep_alive: bool,
) -> std::io::Result<()> {
    let mut head = String::with_capacity(320);
    let _ = write!(
        head,
        "HTTP/1.1 {} {}\r\nDate: {}\r\nServer: rdb-s3\r\nx-amz-request-id: {}\r\n",
        rep.status,
        reason(rep.status),
        http_date_cached(now_ms() / 1000),
        request_id()
    );
    if rep.status != 204 && rep.status != 304 {
        let _ = write!(
            head,
            "Content-Type: {}\r\nContent-Length: {}\r\n",
            sanitize_header_value(&rep.content_type),
            rep.len()
        );
    }
    for (n, v) in &rep.headers {
        let _ = write!(
            head,
            "{}: {}\r\n",
            sanitize_header_value(n),
            sanitize_header_value(v)
        );
    }
    if keep_alive {
        head.push_str("Connection: keep-alive\r\nKeep-Alive: timeout=30\r\n\r\n");
    } else {
        head.push_str("Connection: close\r\n\r\n");
    }
    if is_head {
        return tokio::time::timeout(WRITE_TIMEOUT, sock.write_all(head.as_bytes()))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?;
    }
    match &rep.body {
        Body::Empty => {
            tokio::time::timeout(WRITE_TIMEOUT, sock.write_all(head.as_bytes()))
                .await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))??;
        }
        Body::Bytes(b) => {
            tokio::time::timeout(WRITE_TIMEOUT, write_two_slices(sock, head.as_bytes(), b))
                .await
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out")
                })??;
        }
        Body::File(path, offset, len) => {
            super::stream_io::stream_file_to_sock(
                sock,
                head.as_bytes(),
                path,
                *offset,
                *len,
                WRITE_TIMEOUT,
            )
            .await?;
        }
        Body::ExtentStream { cluster, meta, chunks, start_offset, total_len } => {
            super::cluster_read::stream_extent_body_to_sock(
                sock,
                head.as_bytes(),
                cluster,
                meta,
                chunks,
                *start_offset,
                *total_len,
                WRITE_TIMEOUT,
            )
            .await?;
        }
    }
    Ok(())
}

/// Read until `\r\n\r\n` reusing `leftover` across Keep-Alive requests (`15-3`).
async fn read_head(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    timeout: Duration,
) -> Result<Option<(Head, bool)>, Response> {
    let mut chunk = [0u8; 8192];
    let deadline = tokio::time::Instant::now() + timeout;
    let end = loop {
        if let Some(pos) = leftover.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if leftover.len() > MAX_HEAD_BYTES {
            return Err(error_reply(
                431,
                "BadRequest",
                "request head exceeds the maximum allowed length",
                "/",
            ));
        }
        let n = match tokio::time::timeout_at(deadline, sock.read(&mut chunk)).await {
            Ok(Ok(0)) => return Ok(None),
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => return Ok(None),
        };
        leftover.extend_from_slice(&chunk[..n]);
    };
    let is_http10 = leftover[..end]
        .split(|&b| b == b'\n')
        .next()
        .is_some_and(|line| line.windows(8).any(|w| w == b"HTTP/1.0"));
    let head = parse_head(&leftover[..end])
        .map_err(|e| error_reply(400, "BadRequest", &e, "/"))?;
    leftover.drain(..end + 4);
    Ok(Some((head, is_http10)))
}

#[path = "http_parse.rs"]
mod parse;
use self::parse::{build_req, parse_head, Head};

/// Serve S3 HTTP/1.1 backed by ORkv Meta Plane + Multi-Node Extent Store (`22-3`).
pub async fn serve_with_cluster(
    listener: TcpListener,
    store: ObjectStore,
    token: String,
    cluster: Arc<super::cluster_backend::S3ClusterBackend>,
) {
    let ctx = Arc::new(Ctx { store, token, cluster: Some(cluster) });
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_S3_CONNS));
    loop {
        match listener.accept().await {
            Ok((sock, _)) => {
                let _ = sock.set_nodelay(true);
                let Ok(permit) = sem.clone().try_acquire_owned() else { continue; };
                let ctx_c = Arc::clone(&ctx);
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(sock, ctx_c).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}
