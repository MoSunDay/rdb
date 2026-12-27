//! Per-connection state machine: read RESP frames, dispatch handlers, flush
//! responses. Mirrors the MoSunDay/redcon fork connection loop plus the Go
//! server's dispatch pipeline (`internal/server/server.go`):
//!
//! 1. AUTH gate (fork behavior: only `AUTH`/`auth` with the raft token is
//!    accepted pre-auth; everything else gets `-ERR: NOAUTH`).
//! 2. Unknown command -> `-ERR unknown command '<original-case>'`.
//! 3. Non-whitelisted commands go through slot routing; foreign slots get a
//!    `-MOVED <slot> <addr>` redirect.
//! 4. Handlers run under `catch_unwind`, reproducing Go's `defer recover()`
//!    which replies `fatal error: <panic>` instead of dropping the client.
//!
//! DEVIATION (BREAKING, approved): Go indexed cmd.Args[0]/[1] unconditionally,
//! so an empty multibulk or a lone command name surfaced as a fabricated
//! runtime-panic reply; here both reply the Redis-standard arity error.
//!
//! DEVIATION (documented per task): Go measured latency with a fake clock
//! ticking every 5ms (`conf.Content.Sentinel.RTime`); here we observe real
//! elapsed milliseconds. Histogram buckets are unchanged. Like Go, no
//! latency sample is recorded on the arity-error or panic paths.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::command;
use crate::ds::latch;
use crate::hash;
use crate::monitor;
use crate::resp::codec;
use crate::router;
use crate::state;
use crate::tx::keyspec;
use crate::tx::session::{ConnState, QueueResult};

/// Cumulative per-connection read-buffer cap: a client that streams
/// incomplete-but-valid data forever would grow `buf` without bound.
/// Applies only to AUTHENTICATED connections; pre-auth traffic gets the
/// far tighter [`PREAUTH_MAX_BUF`].
const MAX_CONN_BUF: usize = 1024 * 1024 * 1024; // 1GB

/// Pre-auth read-buffer cap: before AUTH succeeds, an unverified client
/// may hold at most this much unparsed junk (the 1GB [`MAX_CONN_BUF`] is
/// reserved for authenticated traffic). Without it a stranger pins ~1GB
/// of memory per connection just by connecting and streaming garbage.
const PREAUTH_MAX_BUF: usize = 64 * 1024;

/// Reply-buffer flush threshold: while draining a huge pipeline the
/// replies for earlier commands must not ALL be buffered until the batch
/// ends -- an N-command pipeline would hold every reply in memory before
/// the first socket write. Once `out` crosses this, it is flushed
/// mid-drain (before the next parse iteration).
const OUT_FLUSH_THRESHOLD: usize = 64 * 1024;

/// Pre-auth read window, CUMULATIVE since connect: an unauthenticated
/// connection that has not produced a usable AUTH within this long is
/// dropped (authenticated reads are unbounded). A per-read timeout would
/// not do: a client dribbling one byte every few seconds resets each
/// read and holds its slot forever. Reads that produce a complete AUTH
/// reset nothing here -- once AUTH succeeds the deadline (and the caps)
/// lift for the rest of the connection.
const PREAUTH_DEADLINE: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const SHRINK_THRESHOLD: usize = 256 * 1024;

async fn write_all_timed(wr: &mut tokio::net::tcp::OwnedWriteHalf, data: &[u8]) -> Result<(), ()> {
    tokio::time::timeout(WRITE_TIMEOUT, wr.write_all(data))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

/// Pure helper: has the cumulative buffer grown past the cap?
fn exceeds_conn_cap(len: usize) -> bool {
    len > MAX_CONN_BUF
}

/// Pure helper: has the PRE-AUTH buffer grown past the tighter cap?
fn exceeds_preauth_cap(len: usize) -> bool {
    len > PREAUTH_MAX_BUF
}

/// Pure decision for the pre-auth read timeout: only an unauthenticated
/// connection whose read has already stalled for the full deadline expires.
fn preauth_expired(authed: bool, elapsed: Duration) -> bool {
    !authed && elapsed >= PREAUTH_DEADLINE
}

/// Constant-time byte equality for the AUTH token: folds XOR over the full
/// length of BOTH slices (double-walk) so the running time does not depend
/// on how many leading bytes matched; differing lengths are false.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    crate::utils::ct_eq(a, b)
}

/// One connection: parse-loop with pipelining, write-after-drain.
pub async fn handle_conn(sock: TcpStream, shared: Arc<state::Shared>) {
    // The connection's whole lifetime runs inside a task-local latch
    // scope: during EXEC replays the latch layer recognizes keys the
    // transaction already holds and makes handler acquisitions
    // reentrant. Outside transactions the scope is inert.
    latch::with_conn_scope(handle_conn_inner(sock, shared)).await
}

struct ClientGuard(u64);
impl Drop for ClientGuard {
    fn drop(&mut self) {
        crate::command::client_cmd::unregister_client(self.0);
    }
}

async fn handle_conn_inner(sock: TcpStream, shared: Arc<state::Shared>) {
    let peer_addr = sock
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let client_id = crate::command::client_cmd::register_client(peer_addr.clone());
    let _client_guard = ClientGuard(client_id);
    let (mut rd, mut wr) = sock.into_split();
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; 65_536];
    let mut parsed_cmds: Vec<Vec<Vec<u8>>> = Vec::with_capacity(128);
    let mut authed = false;
    // Per-connection transaction + RESP protocol state; dropped with the socket.
    let mut conn_state = ConnState {
        client_id,
        peer_addr,
        ..ConnState::default()
    };
    let mut pubsub_sess = super::pubsub::new_session(client_id, Arc::clone(&shared.wait_hub.pubsub));
    // ONE cumulative pre-auth clock, started at connect: every
    // unauthenticated read below shares it, so slow-dribble clients
    // cannot reset the deadline per read. Meaningless once authed.
    let preauth_started = std::time::Instant::now();

    loop {
        let n = if authed && super::pubsub::is_active(&pubsub_sess) {
            tokio::select! {
                biased;
                maybe_msg = super::pubsub::recv_push(&mut pubsub_sess) => {
                    let Some(msg) = maybe_msg else { return; };
                    super::pubsub::append_push_msg(&mut out, &msg, conn_state.proto_ver);
                    while let Some(more) = super::pubsub::try_recv_push(&mut pubsub_sess) {
                        super::pubsub::append_push_msg(&mut out, &more, conn_state.proto_ver);
                        if out.len() >= OUT_FLUSH_THRESHOLD { break; }
                    }
                    if write_all_timed(&mut wr, &out).await.is_err() {
                        return;
                    }
                    out.clear();
                    continue;
                }
                res = rd.read(&mut chunk) => match res {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                },
            }
        } else if authed {
            match rd.read(&mut chunk).await {
                Ok(0) | Err(_) => return, // EOF or socket error (redcon: close)
                Ok(n) => n,
            }
        } else {
            // Unauthenticated reads are bounded by a deadline that is
            // CUMULATIVE since connect (timeout_at with a moment already
            // in the past fires immediately), so an idle or slow-dribble
            // pre-auth client cannot hold a slot forever.
            match tokio::time::timeout_at(
                (preauth_started + PREAUTH_DEADLINE).into(),
                rd.read(&mut chunk),
            )
            .await
            {
                Ok(Ok(0)) | Ok(Err(_)) => return,
                Ok(Ok(n)) => n,
                Err(_) if preauth_expired(authed, preauth_started.elapsed()) => {
                    codec::append_error(&mut out, "ERR unauthenticated connection timeout");
                    let _ = write_all_timed(&mut wr, &out).await;
                    return;
                }
                // Defensive only: timeout_at never fires before the full
                // deadline has elapsed since connect.
                Err(_) => return,
            }
        };
        buf.extend_from_slice(&chunk[..n]);
        // The cap tracks trust: authenticated traffic keeps the 1GB
        // cumulative limit, an unverified connection only 64KB (a token
        // and a command name are all it may legitimately send).
        let over_cap = if authed {
            exceeds_conn_cap(buf.len())
        } else {
            exceeds_preauth_cap(buf.len())
        };
        if over_cap {
            codec::append_error(&mut out, "ERR Protocol error: too big cumulative request");
            let _ = wr.write_all(&out).await;
            return;
        }

        // Zero-alloc RESP slice read burst (`21-4`): handle GET/EXISTS/MGET/HGET/HMGET/
        // ZSCORE/ZRANGE/LRANGE/XRANGE directly from `&buf[..]` without Vec<Vec<u8>> copies.
        let mut parse_off = 0usize;
        if authed && !conn_state.in_multi() && !super::pubsub::is_active(&pubsub_sess) {
            while parse_off < buf.len() {
                let consumed = super::pipeline_batch_read::try_exec_raw_read_burst(
                    &shared,
                    &buf[parse_off..],
                    conn_state.proto_ver,
                    &mut out,
                );
                if consumed == 0 {
                    break;
                }
                parse_off += consumed;
                if out.len() >= OUT_FLUSH_THRESHOLD {
                    if write_all_timed(&mut wr, &out).await.is_err() {
                        return;
                    }
                    out.clear();
                }
            }
            if parse_off == buf.len() {
                buf.clear();
                if !out.is_empty() {
                    if write_all_timed(&mut wr, &out).await.is_err() {
                        return;
                    }
                    out.clear();
                }
                continue;
            }
        }

        // Parse remaining complete commands in O(N) reusing inner Vec<Vec<u8>> buffers (`17-2`).
        let mut parsed_len = 0usize;
        loop {
            if parsed_len == parsed_cmds.len() {
                parsed_cmds.push(Vec::with_capacity(4));
            }
            match codec::parse_command_into(&buf[parse_off..], &mut parsed_cmds[parsed_len]) {
                codec::ReuseParseOutcome::Incomplete => break,
                codec::ReuseParseOutcome::ProtocolError(msg) => {
                    codec::append_error(&mut out, &format!("ERR {msg}"));
                    let _ = wr.write_all(&out).await;
                    return;
                }
                codec::ReuseParseOutcome::Complete(consumed) => {
                    parse_off += consumed;
                    parsed_len += 1;
                }
            }
        }
        if parse_off == buf.len() {
            buf.clear();
        } else if parse_off > 0 {
            buf.drain(..parse_off);
        }

        let mut close = false;
        let mut idx = 0usize;
        while idx < parsed_len {
            // Fast paths (`15-2`/`17-2`): batched reads (GET/EXISTS/MGET) & coalesced writes (SET/DEL/INCR/HSET).
            if authed && !conn_state.in_multi() && !super::pubsub::is_active(&pubsub_sess) {
                let read_n = super::pipeline_read::try_exec_read_run(
                    &shared,
                    &parsed_cmds[idx..parsed_len],
                    conn_state.proto_ver,
                    &mut out,
                );
                if read_n >= 2 {
                    idx += read_n;
                    if out.len() >= OUT_FLUSH_THRESHOLD {
                        if write_all_timed(&mut wr, &out).await.is_err() {
                            return;
                        }
                        out.clear();
                    }
                    continue;
                }
                let write_n = super::pipeline_batch::try_exec_write_run(
                    &shared,
                    &parsed_cmds[idx..parsed_len],
                    &mut conn_state,
                    &mut out,
                )
                .await;
                if write_n >= 1 {
                    idx += write_n;
                    if out.len() >= OUT_FLUSH_THRESHOLD {
                        if write_all_timed(&mut wr, &out).await.is_err() {
                            return;
                        }
                        out.clear();
                    }
                    continue;
                }
            }

            let args = std::mem::take(&mut parsed_cmds[idx]);
            idx += 1;

            if authed && !conn_state.in_multi()
                && super::pubsub::try_handle_conn_cmd(
                    &mut pubsub_sess,
                    &args,
                    conn_state.proto_ver,
                    &mut out,
                    &mut close,
                )
            {
                if close {
                    break;
                }
                continue;
            }

            let blocking = !conn_state.in_multi()
                && authed
                && args
                    .first()
                    .is_some_and(|a| may_block(&String::from_utf8_lossy(a).to_lowercase()));
            if blocking && !out.is_empty() {
                if write_all_timed(&mut wr, &out).await.is_err() {
                    return;
                }
                out.clear();
            }
            if blocking {
                let cancelled = tokio::select! {
                    biased;
                    _ = process_command(
                        &shared,
                        args,
                        &mut authed,
                        &mut conn_state,
                        &mut out,
                        &mut close,
                    ) => false,
                    _ = wait_peer_eof(&rd) => true,
                };
                if cancelled {
                    return;
                }
            } else {
                process_command(
                    &shared,
                    args,
                    &mut authed,
                    &mut conn_state,
                    &mut out,
                    &mut close,
                )
                .await;
            }
            if close {
                break;
            }
            if out.len() >= OUT_FLUSH_THRESHOLD {
                if write_all_timed(&mut wr, &out).await.is_err() {
                    return;
                }
                out.clear();
            }
        }

        if !out.is_empty() {
            if write_all_timed(&mut wr, &out).await.is_err() {
                return;
            }
            out.clear();
        }
        if buf.is_empty() && buf.capacity() > SHRINK_THRESHOLD {
            buf.shrink_to(16 * 1024);
        }
        if out.is_empty() && out.capacity() > SHRINK_THRESHOLD {
            out.shrink_to(16 * 1024);
        }
        if close {
            return;
        }
    }
}

/// Commands whose dispatch may PARK the connection (blocking pops and
/// stream reads): any replies already buffered for earlier pipelined
/// commands must be flushed to the socket BEFORE dispatch, mirroring
/// Redis's behavior of answering everything ahead of a blocking call.
/// Resolves when the peer closes/resets the TCP connection while a blocking
/// command is parked, without consuming any pipelined bytes (`peek`).
async fn wait_peer_eof(rd: &tokio::net::tcp::OwnedReadHalf) {
    let mut one = [0u8; 1];
    match rd.as_ref().peek(&mut one).await {
        Ok(0) | Err(_) => {}
        // Peer sent pipelined bytes while blocked: keep running the blocked command.
        Ok(_) => std::future::pending::<()>().await,
    }
}

#[path = "conn_dispatch.rs"]
mod conn_dispatch;
use conn_dispatch::{may_block, process_command};

#[cfg(test)]
#[path = "conn_tests.rs"]
mod tests;
