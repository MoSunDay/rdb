//! Hrana HTTP v2/v3 listener, `allow_ip_list` + constant-time Bearer auth, and
//! route dispatch (`GET /health`, `GET /v2`, `GET /v3`, `POST /v2/pipeline`,
//! `POST /v3/pipeline`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::conf::Config;
use crate::state::Shared;

use super::baton::{
    create_runtime, spawn_reaper, HranaRuntime, DEFAULT_IDLE_TTL, DEFAULT_MAX_SESSIONS,
};
use super::exec::{run_pipeline_in_db, run_pipeline_pinned, PipelineOutcome, StreamStmtCache};
use super::bin_codec::{decode_pipeline_req, encode_pipeline_resp, CONTENT_TYPE_RDB_BIN};
use super::http_io::{bin_ok, json_err, json_ok, read_request, write_reply, HttpReply, HttpReq};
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
    // Peek first 4 bytes to auto-negotiate raw persistent binary framing (`RDBP` v1)
    // over UDS/TCP while preserving 100% transparent HTTP/1.1 compatibility (`17-5`).
    let mut first = [0u8; 4096];
    let n0 = match tokio::time::timeout(HEAD_TIMEOUT, sock.read(&mut first)).await {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };
    buf.extend_from_slice(&first[..n0]);
    if buf.len() >= 4 && &buf[..4] == b"RDBP" {
        handle_rdbp_stream(&mut sock, &mut buf, &shared, &rt, &peer_host).await;
        let _ = sock.shutdown().await;
        return;
    }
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
            content_type: "application/json",
            body: br#"{"status":"ok"}"#.to_vec(),
        },
        ("GET", "/v2") => HttpReply {
            status: 200,
            content_type: "application/json",
            body: br#"{"version":"hrana-2"}"#.to_vec(),
        },
        ("GET", "/v3") => HttpReply {
            status: 200,
            content_type: "application/json",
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
    let is_bin_req = req
        .headers
        .iter()
        .any(|(k, v)| k == "content-type" && v.contains(CONTENT_TYPE_RDB_BIN));
    let wants_bin_resp = is_bin_req
        || req
            .headers
            .iter()
            .any(|(k, v)| k == "accept" && v.contains(CONTENT_TYPE_RDB_BIN));
    let parsed: PipelineReq = if is_bin_req {
        match decode_pipeline_req(&req.body) {
            Ok(p) => p,
            Err(e) => return json_err(400, "BAD_REQUEST", &format!("invalid binary pipeline: {e}")),
        }
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(p) => p,
            Err(e) => return json_err(400, "BAD_REQUEST", &format!("invalid pipeline JSON: {e}")),
        }
    };
    match tokio::time::timeout(
        QUERY_TIMEOUT,
        run_pipeline_in_db(shared, rt, parsed, peer_host, db_ns),
    )
    .await
    {
        Ok(PipelineOutcome::Ok(resp)) => {
            if wants_bin_resp {
                bin_ok(encode_pipeline_resp(&resp))
            } else {
                json_ok(&resp)
            }
        }
        Ok(PipelineOutcome::BadBaton(err)) => HttpReply {
            status: 400,
            content_type: "application/json",
            body: serde_json::to_vec(&err).unwrap_or_default(),
        },
        Ok(PipelineOutcome::TooManySessions(err)) => HttpReply {
            status: 503,
            content_type: "application/json",
            body: serde_json::to_vec(&err).unwrap_or_default(),
        },
        Err(_) => json_err(408, "TIMEOUT", "pipeline execution timed out"),
    }
}


/// Raw persistent binary pipeline loop (`RDBP` v1, zero HTTP headers, zero JSON,
/// stream-pinned `BatonSession` eliminating DashMap & `getrandom` per query, `17-5`).
async fn handle_rdbp_stream<S: AsyncRead + AsyncWrite + Unpin>(
    sock: &mut S,
    buf: &mut Vec<u8>,
    shared: &Shared,
    rt: &HranaRuntime,
    peer_host: &str,
) {
    use super::baton::{checkout_pinned_session, PinnedSessionGuard};
    let expected_tok = effective_token(&shared.conf);
    let local_uds_noauth = peer_host == "unix" && expected_tok.is_empty();
    let mut out_frame: Vec<u8> = Vec::with_capacity(512);
    let mut tmp = [0u8; 4096];
    let mut pinned: Option<(String, Option<String>, PinnedSessionGuard<'_>)> = None;
    let mut stmt_cache: Option<StreamStmtCache> = None;
    let stream_baton_id = format!(
        "rdbp-{}",
        rt.baton_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );

    for _ in 0..MAX_KEEPALIVE_REQS {
        while buf.len() < 8 {
            match tokio::time::timeout(KEEPALIVE_IDLE_TIMEOUT, sock.read(&mut tmp)).await {
                Ok(Ok(0)) | Err(_) => return,
                Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                Ok(Err(_)) => return,
            }
        }
        if &buf[..4] != b"RDBP" {
            return;
        }
        let payload_len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        if payload_len > 16 * 1024 * 1024 {
            return;
        }
        let total = 8 + payload_len;
        while buf.len() < total {
            match tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut tmp)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
            }
        }

        let (status, body) = {
            let p = &buf[8..total];
            if p.len() < 4 {
                (400u16, b"truncated RDBP header".to_vec())
            } else {
                let tok_len = u16::from_le_bytes([p[0], p[1]]) as usize;
                let db_pos = 2 + tok_len;
                if db_pos + 2 > p.len() {
                    (400u16, b"truncated RDBP token".to_vec())
                } else {
                    let tok = &p[2..db_pos];
                    let db_len = u16::from_le_bytes([p[db_pos], p[db_pos + 1]]) as usize;
                    let body_pos = db_pos + 2 + db_len;
                    if body_pos > p.len() {
                        (400u16, b"truncated RDBP db".to_vec())
                    } else if !local_uds_noauth
                        && (expected_tok.is_empty()
                            || tok.is_empty()
                            || !crate::utils::ct_eq(tok, expected_tok.as_bytes()))
                    {
                        (401u16, b"missing or invalid bearer token".to_vec())
                    } else {
                        let db_ns_res: Result<Option<String>, &'static str> = if db_len == 0 {
                            Ok(None)
                        } else {
                            match std::str::from_utf8(&p[db_pos + 2..body_pos]) {
                                Ok(s) => super::namespace::sanitize_db_key(s),
                                Err(_) => Err("non-UTF-8 database id"),
                            }
                        };
                        match db_ns_res {
                            Err(e) => (400u16, e.as_bytes().to_vec()),
                            Ok(db_ns) => match decode_pipeline_req(&p[body_pos..]) {
                                Err(e) => (400u16, format!("invalid RDBB payload: {e}").into_bytes()),
                                Ok(parsed) => {
                                    let can_use_pinned = match (&pinned, parsed.baton.as_deref()) {
                                        (Some((b_id, p_ns, _)), Some(req_b)) => {
                                            req_b == b_id && *p_ns == db_ns
                                        }
                                        (None, None) => true,
                                        (Some((_, p_ns, _)), None) => *p_ns == db_ns,
                                        _ => false,
                                    };
                                    if can_use_pinned {
                                        if pinned.is_none() {
                                            match checkout_pinned_session(
                                                &shared.sql_ts,
                                                rt,
                                                peer_host,
                                                db_ns.clone(),
                                            ) {
                                                Ok(guard) => {
                                                    pinned = Some((
                                                        stream_baton_id.clone(),
                                                        db_ns,
                                                        guard,
                                                    ));
                                                }
                                                Err(err) => {
                                                    let st = if err.code == "STREAM_LIMIT" {
                                                        503u16
                                                    } else {
                                                        400u16
                                                    };
                                                    let msg = serde_json::to_vec(&err).unwrap_or_default();
                                                    out_frame.clear();
                                                    out_frame.extend_from_slice(b"RDBP");
                                                    out_frame.extend_from_slice(&st.to_le_bytes());
                                                    out_frame.extend_from_slice(&(msg.len() as u32).to_le_bytes());
                                                    out_frame.extend_from_slice(&msg);
                                                    buf.drain(..total);
                                                    if tokio::time::timeout(WRITE_TIMEOUT, sock.write_all(&out_frame))
                                                        .await
                                                        .is_err()
                                                    {
                                                        return;
                                                    }
                                                    continue;
                                                }
                                            }
                                        }
                                        let Some((b_id, _, guard)) = pinned.as_mut() else {
                                            return;
                                        };
                                        let Some(sess) = guard.session.as_mut() else {
                                            return;
                                        };
                                        match tokio::time::timeout(
                                            QUERY_TIMEOUT,
                                            run_pipeline_pinned(shared, sess, parsed, &mut stmt_cache),
                                        )
                                        .await
                                        {
                                            Ok((closed, results)) => {
                                                let next_baton = if closed {
                                                    pinned = None;
                                                    stmt_cache = None;
                                                    None
                                                } else {
                                                    Some(b_id.clone())
                                                };
                                                let resp = super::proto::PipelineResp {
                                                    baton: next_baton,
                                                    base_url: None,
                                                    results,
                                                };
                                                (200u16, encode_pipeline_resp(&resp))
                                            }
                                            Err(_) => {
                                                pinned = None;
                                                stmt_cache = None;
                                                let err = super::proto::hrana_err(
                                                    "TIMEOUT",
                                                    "pipeline execution timed out",
                                                );
                                                (408u16, serde_json::to_vec(&err).unwrap_or_default())
                                            }
                                        }
                                    } else {
                                        match run_pipeline_in_db(shared, rt, parsed, peer_host, db_ns).await {
                                            PipelineOutcome::Ok(resp) => (200u16, encode_pipeline_resp(&resp)),
                                            PipelineOutcome::BadBaton(err) => {
                                                (400u16, serde_json::to_vec(&err).unwrap_or_default())
                                            }
                                            PipelineOutcome::TooManySessions(err) => {
                                                (503u16, serde_json::to_vec(&err).unwrap_or_default())
                                            }
                                        }
                                    }
                                }
                            },
                        }
                    }
                }
            }
        };
        buf.drain(..total);

        out_frame.clear();
        out_frame.reserve(10 + body.len());
        out_frame.extend_from_slice(b"RDBP");
        out_frame.extend_from_slice(&status.to_le_bytes());
        out_frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out_frame.extend_from_slice(&body);
        if !matches!(
            tokio::time::timeout(WRITE_TIMEOUT, sock.write_all(&out_frame)).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}
