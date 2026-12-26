//! Async HTTP/1.1 Keep-Alive connection pool bucketed by endpoint (TCP / TLS /
//! Unix Domain Socket) with idle TTL eviction, per-connection request cap, and
//! transparent one-shot stale-socket retry (`10-4` T13).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UnixStream};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::hrana_http_codec::{read_http_response_stream, KeepAliveHttpResponse};
use crate::hrana_wire::{default_tls_config, parse_http_endpoint, ParsedEndpoint, IO_TIMEOUT};
use crate::types::RdbError;

const MAX_IDLE_PER_KEY: usize = 32;
const IDLE_TTL: Duration = Duration::from_secs(25);
const MAX_REQS_PER_CONN: usize = 50_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PoolKey {
    Tcp {
        is_tls: bool,
        connect_addr: String,
        host: String,
    },
    Unix {
        path: PathBuf,
    },
}

enum PooledStream {
    Tcp(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    Unix(UnixStream),
}

struct PooledConn {
    stream: PooledStream,
    carry: Vec<u8>,
    last_used: Instant,
    reqs: usize,
}

#[derive(Default)]
struct PoolState {
    buckets: Mutex<HashMap<PoolKey, Vec<PooledConn>>>,
    reused: AtomicU64,
    dialed: AtomicU64,
}

static GLOBAL_POOL: OnceLock<PoolState> = OnceLock::new();

fn pool() -> &'static PoolState {
    GLOBAL_POOL.get_or_init(PoolState::default)
}

/// Return cumulative `(pool_reused_hits, fresh_dials)` counters for observability/tests.
pub fn pool_stats() -> (u64, u64) {
    let p = pool();
    (
        p.reused.load(Ordering::Relaxed),
        p.dialed.load(Ordering::Relaxed),
    )
}

fn checkout_idle(key: &PoolKey) -> Option<PooledConn> {
    let mut map = pool()
        .buckets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let list = map.get_mut(key)?;
    while let Some(conn) = list.pop() {
        if conn.last_used.elapsed() < IDLE_TTL && conn.reqs < MAX_REQS_PER_CONN {
            return Some(conn);
        }
    }
    None
}

fn checkin_idle(key: PoolKey, mut conn: PooledConn) {
    if conn.reqs >= MAX_REQS_PER_CONN {
        return;
    }
    conn.last_used = Instant::now();
    let mut map = pool()
        .buckets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let list = map.entry(key).or_default();
    list.retain(|c| c.last_used.elapsed() < IDLE_TTL);
    if list.len() < MAX_IDLE_PER_KEY {
        list.push(conn);
    }
}

fn build_http_request(
    path: &str,
    host: &str,
    token: &str,
    database: Option<&str>,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> Vec<u8> {
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let mut buf = Vec::with_capacity(256 + token.len() + host.len() + body.len());
    use std::io::Write;
    let _ = write!(buf, "POST {path} HTTP/1.1\r\nHost: {host}\r\n");
    if !token.is_empty() {
        let _ = write!(buf, "Authorization: Bearer {token}\r\n");
    }
    if let Some(db) = database.filter(|d| !d.is_empty()) {
        let _ = write!(buf, "X-Rdb-Database: {db}\r\n");
    }
    let _ = write!(
        buf,
        "Content-Type: {content_type}\r\nAccept: {content_type}\r\nAccept-Encoding: gzip, identity\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n",
        body.len()
    );
    buf.extend_from_slice(body);
    buf
}

async fn exchange_on_conn(
    conn: &mut PooledConn,
    req_bytes: &[u8],
) -> Result<KeepAliveHttpResponse, RdbError> {
    match &mut conn.stream {
        PooledStream::Tcp(s) => {
            s.write_all(req_bytes)
                .await
                .map_err(|e| RdbError::Io(e.to_string()))?;
            read_http_response_stream(s, &mut conn.carry, IO_TIMEOUT).await
        }
        PooledStream::Tls(s) => {
            s.write_all(req_bytes)
                .await
                .map_err(|e| RdbError::Io(e.to_string()))?;
            s.flush().await.map_err(|e| RdbError::Io(e.to_string()))?;
            read_http_response_stream(s.as_mut(), &mut conn.carry, IO_TIMEOUT).await
        }
        PooledStream::Unix(s) => {
            s.write_all(req_bytes)
                .await
                .map_err(|e| RdbError::Io(e.to_string()))?;
            read_http_response_stream(s, &mut conn.carry, IO_TIMEOUT).await
        }
    }
}

async fn dial_tcp(
    ep: &ParsedEndpoint,
    custom_tls: Option<Arc<ClientConfig>>,
) -> Result<PooledConn, RdbError> {
    let sock = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(&ep.connect_addr))
        .await
        .map_err(|_| RdbError::Io(format!("tcp connect timeout: {}", ep.connect_addr)))?
        .map_err(|e| RdbError::Io(format!("tcp connect {}: {e}", ep.connect_addr)))?;
    let _ = sock.set_nodelay(true);
    let stream = if ep.is_tls {
        let tls_cfg = match custom_tls {
            Some(cfg) => cfg,
            None => default_tls_config()?,
        };
        let server_name = ServerName::try_from(ep.host.clone()).map_err(|_| {
            RdbError::InvalidArgument(format!("invalid TLS SNI server name: {}", ep.host))
        })?;
        let connector = TlsConnector::from(tls_cfg);
        let tls = tokio::time::timeout(IO_TIMEOUT, connector.connect(server_name, sock))
            .await
            .map_err(|_| RdbError::Io(format!("tls handshake timeout: {}", ep.connect_addr)))?
            .map_err(|e| RdbError::Io(format!("tls handshake {}: {e}", ep.connect_addr)))?;
        PooledStream::Tls(Box::new(tls))
    } else {
        PooledStream::Tcp(sock)
    };
    pool().dialed.fetch_add(1, Ordering::Relaxed);
    Ok(PooledConn {
        stream,
        carry: Vec::with_capacity(4096),
        last_used: Instant::now(),
        reqs: 0,
    })
}

async fn dial_unix(path: &Path) -> Result<PooledConn, RdbError> {
    let sock = tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(path))
        .await
        .map_err(|_| RdbError::Io(format!("unix connect timeout: {}", path.display())))?
        .map_err(|e| RdbError::Io(format!("unix connect {}: {e}", path.display())))?;
    pool().dialed.fetch_add(1, Ordering::Relaxed);
    Ok(PooledConn {
        stream: PooledStream::Unix(sock),
        carry: Vec::with_capacity(4096),
        last_used: Instant::now(),
        reqs: 0,
    })
}

/// Execute one HTTP/1.1 Keep-Alive `POST /v2/pipeline` over pooled TCP/TLS.
pub(crate) async fn post_pooled_tcp(
    url: &str,
    token: &str,
    body: &[u8],
    custom_tls: Option<Arc<ClientConfig>>,
) -> Result<KeepAliveHttpResponse, RdbError> {
    post_pooled_tcp_path(url, "/v2/pipeline", token, None, body, custom_tls).await
}

pub(crate) async fn post_pooled_tcp_path(
    url: &str,
    http_path: &str,
    token: &str,
    database: Option<&str>,
    body: &[u8],
    custom_tls: Option<Arc<ClientConfig>>,
) -> Result<KeepAliveHttpResponse, RdbError> {
    let ep = parse_http_endpoint(url)?;
    let use_pool = custom_tls.is_none();
    let req_bytes = build_http_request(http_path, &ep.host_header, token, database, "application/json", body, use_pool);
    let key = PoolKey::Tcp {
        is_tls: ep.is_tls,
        connect_addr: ep.connect_addr.clone(),
        host: ep.host.clone(),
    };

    if use_pool {
        if let Some(mut conn) = checkout_idle(&key) {
            if let Ok(resp) = exchange_on_conn(&mut conn, &req_bytes).await {
                pool().reused.fetch_add(1, Ordering::Relaxed);
                conn.reqs += 1;
                if resp.keep_alive {
                    checkin_idle(key, conn);
                }
                return Ok(resp);
            }
            // Stale idle connection closed by peer: drop and retry once on a fresh socket.
        }
    }

    let mut conn = dial_tcp(&ep, custom_tls).await?;
    let resp = exchange_on_conn(&mut conn, &req_bytes).await?;
    conn.reqs += 1;
    if use_pool && resp.keep_alive {
        checkin_idle(key, conn);
    }
    Ok(resp)
}

/// Execute one HTTP/1.1 Keep-Alive `POST /v2/pipeline` over a pooled Unix socket.
pub(crate) async fn post_pooled_unix(
    path: &Path,
    token: &str,
    body: &[u8],
) -> Result<KeepAliveHttpResponse, RdbError> {
    post_pooled_unix_path(path, "/v2/pipeline", token, None, body).await
}

pub(crate) async fn post_pooled_unix_path(
    path: &Path,
    http_path: &str,
    token: &str,
    database: Option<&str>,
    body: &[u8],
) -> Result<KeepAliveHttpResponse, RdbError> {
    post_pooled_unix_with_ct(path, http_path, token, database, "application/json", body).await
}

pub(crate) async fn post_pooled_unix_with_ct(
    path: &Path,
    http_path: &str,
    token: &str,
    database: Option<&str>,
    content_type: &str,
    body: &[u8],
) -> Result<KeepAliveHttpResponse, RdbError> {
    let req_bytes = build_http_request(http_path, "localhost", token, database, content_type, body, true);
    let key = PoolKey::Unix {
        path: path.to_path_buf(),
    };

    if let Some(mut conn) = checkout_idle(&key) {
        if let Ok(resp) = exchange_on_conn(&mut conn, &req_bytes).await {
            pool().reused.fetch_add(1, Ordering::Relaxed);
            conn.reqs += 1;
            if resp.keep_alive {
                checkin_idle(key, conn);
            }
            return Ok(resp);
        }
    }

    let mut conn = dial_unix(path).await?;
    let resp = exchange_on_conn(&mut conn, &req_bytes).await?;
    conn.reqs += 1;
    if resp.keep_alive {
        checkin_idle(key, conn);
    }
    Ok(resp)
}
