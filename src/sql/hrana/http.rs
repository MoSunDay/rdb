//! Hrana HTTP v2/v3 listener, `allow_ip_list` + constant-time Bearer auth, and
//! route dispatch (`GET /health`, `GET /v2`, `GET /v3`, `POST /v2/pipeline`,
//! `POST /v3/pipeline`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::conf::Config;
use crate::state::Shared;

use super::baton::{
    create_runtime, spawn_reaper, HranaRuntime, DEFAULT_IDLE_TTL, DEFAULT_MAX_SESSIONS,
};
use super::exec::{run_pipeline_in_db, PipelineOutcome};
use super::http_io::{json_err, json_ok, read_request, write_reply, HttpReply, HttpReq};
use super::namespace::{drop_namespace_tables, parse_route_db};
use super::proto::PipelineReq;

const MAX_CONNS: usize = 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(60);
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_KEEPALIVE_REQS: usize = 100_000;

static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);

/// RAII connection-slot guard bounding concurrent HTTP tasks.
struct ConnGuard;

impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_enter_conn(cap: usize) -> Option<ConnGuard> {
    let mut cur = ACTIVE_CONNS.load(Ordering::Relaxed);
    while cur < cap {
        match ACTIVE_CONNS.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return Some(ConnGuard),
            Err(observed) => cur = observed,
        }
    }
    None
}

/// Bind a non-blocking Tokio [`TcpListener`] for the Hrana HTTP frontend.
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Serve Hrana HTTP v2/v3 connections forever on `listener`, spawning the
/// background idle-`baton` MVCC reaper alongside the accept loop.
pub async fn serve(listener: TcpListener, shared: Arc<Shared>) {
    let rt = create_runtime(DEFAULT_MAX_SESSIONS, DEFAULT_IDLE_TTL);
    spawn_reaper(Arc::clone(&shared), Arc::clone(&rt));
    serve_with_runtime(listener, shared, rt).await;
}

/// Accept loop parameterized by an explicit [`HranaRuntime`] (used by tests
/// that need a short idle TTL).
pub async fn serve_with_runtime(listener: TcpListener, shared: Arc<Shared>, rt: Arc<HranaRuntime>) {
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let _ = sock.set_nodelay(true);
                let shared = Arc::clone(&shared);
                let rt = Arc::clone(&rt);
                let peer_host = peer.ip().to_string();
                tokio::spawn(handle_stream(sock, shared, rt, peer_host));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

/// Resolve the active Hrana Bearer credential (`hrana_token` if configured,
/// falling back to unified `raft_token`).
pub fn effective_token(conf: &Config) -> &str {
    if !conf.hrana_token.is_empty() {
        &conf.hrana_token
    } else {
        &conf.raft_token
    }
}

/// Fail-closed constant-time Bearer token check: empty configured token or
/// missing/malformed/mismatched `Authorization: Bearer <token>` is rejected.
pub fn hrana_authorized(headers: &[(String, String)], expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    headers.iter().any(|(name, value)| {
        if !name.eq_ignore_ascii_case("authorization") {
            return false;
        }
        let trimmed = value.trim();
        let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace) else {
            return false;
        };
        let cred = rest.trim_start();
        scheme.eq_ignore_ascii_case("bearer")
            && !cred.is_empty()
            && crate::utils::ct_eq(cred.as_bytes(), expected.as_bytes())
    })
}

/// Serve HTTP/1.1 Keep-Alive Hrana requests over any async stream (TCP or UDS).
pub async fn handle_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut sock: S,
    shared: Arc<Shared>,
    rt: Arc<HranaRuntime>,
    peer_host: String,
) {
    let Some(_guard) = try_enter_conn(MAX_CONNS) else {
        eprintln!("[hrana] connection refused: at cap {MAX_CONNS}");
        return;
    };
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    for req_idx in 0..MAX_KEEPALIVE_REQS {
        let head_timeout = if req_idx == 0 {
            HEAD_TIMEOUT
        } else {
            KEEPALIVE_IDLE_TIMEOUT
        };
        let (rep, keep_alive) =
            match read_request(&mut sock, &mut buf, head_timeout, BODY_TIMEOUT).await {
                Ok(Some((req, ka))) => {
                    let rep = route_request(&shared, &rt, req, &peer_host).await;
                    (rep, ka && req_idx + 1 < MAX_KEEPALIVE_REQS)
                }
                Ok(None) => break,
                Err(rep) => (rep, false),
            };
        let wrote = tokio::time::timeout(WRITE_TIMEOUT, write_reply(&mut sock, &rep, keep_alive))
            .await
            .map_err(|_| ())
            .and_then(|r| r.map_err(|_| ()));
        if wrote.is_err() || !keep_alive {
            break;
        }
    }
    let _ = sock.shutdown().await;
}

/// Dispatch one decoded HTTP request onto Hrana v2/v3 routes.
pub async fn route_request(
    shared: &Shared,
    rt: &HranaRuntime,
    req: HttpReq,
    peer_host: &str,
) -> HttpReply {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => HttpReply {
            status: 200,
            body: br#"{"status":"ok"}"#.to_vec(),
        },
        ("GET", "/v2") => HttpReply {
            status: 200,
            body: br#"{"version":"hrana-2"}"#.to_vec(),
        },
        ("GET", "/v3") => HttpReply {
            status: 200,
            body: br#"{"version":"hrana-3"}"#.to_vec(),
        },
        ("POST", _) => match parse_route_db(&req.path, &req.headers) {
            Ok(Some((db_ns, "pipeline"))) => {
                handle_pipeline(shared, rt, req, peer_host, db_ns).await
            }
            Ok(Some((db_ns, "drop"))) => handle_drop_db(shared, req, peer_host, db_ns).await,
            Ok(None) | Ok(Some(_)) => {
                if matches!(req.path.as_str(), "/health" | "/v2" | "/v3") {
                    json_err(405, "METHOD_NOT_ALLOWED", "method not allowed for endpoint")
                } else {
                    json_err(404, "NOT_FOUND", "unknown hrana endpoint")
                }
            }
            Err(msg) => json_err(400, "BAD_REQUEST", msg),
        },
        (_, "/health" | "/v2" | "/v3" | "/v2/pipeline" | "/v3/pipeline") => {
            json_err(405, "METHOD_NOT_ALLOWED", "method not allowed for endpoint")
        }
        _ => json_err(404, "NOT_FOUND", "unknown hrana endpoint"),
    }
}

async fn handle_drop_db(
    shared: &Shared,
    req: HttpReq,
    peer_host: &str,
    db_ns: Option<String>,
) -> HttpReply {
    let token = effective_token(&shared.conf);
    let local_uds = peer_host == "unix" && token.is_empty();
    if !local_uds && !hrana_authorized(&req.headers, token) {
        return json_err(401, "UNAUTHORIZED", "missing or invalid bearer token");
    }
    let Some(ns) = db_ns else {
        return json_err(400, "BAD_REQUEST", "cannot drop default database namespace");
    };
    match drop_namespace_tables(shared, &ns).await {
        Ok(dropped) => {
            json_ok(&serde_json::json!({ "ok": true, "database": ns, "dropped_tables": dropped }))
        }
        Err(e) => json_err(500, "SQL_ERROR", &e),
    }
}

async fn handle_pipeline(
    shared: &Shared,
    rt: &HranaRuntime,
    req: HttpReq,
    peer_host: &str,
    db_ns: Option<String>,
) -> HttpReply {
    let token = effective_token(&shared.conf);
    let local_uds = peer_host == "unix" && token.is_empty();
    if !local_uds && !hrana_authorized(&req.headers, token) {
        return json_err(401, "UNAUTHORIZED", "missing or invalid bearer token");
    }
    let parsed: PipelineReq = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(e) => return json_err(400, "BAD_REQUEST", &format!("invalid pipeline JSON: {e}")),
    };
    match tokio::time::timeout(
        QUERY_TIMEOUT,
        run_pipeline_in_db(shared, rt, parsed, peer_host, db_ns),
    )
    .await
    {
        Ok(PipelineOutcome::Ok(resp)) => json_ok(&resp),
        Ok(PipelineOutcome::BadBaton(err)) => HttpReply {
            status: 400,
            body: serde_json::to_vec(&err).unwrap_or_default(),
        },
        Ok(PipelineOutcome::TooManySessions(err)) => HttpReply {
            status: 503,
            body: serde_json::to_vec(&err).unwrap_or_default(),
        },
        Err(_) => json_err(408, "TIMEOUT", "pipeline execution timed out"),
    }
}
