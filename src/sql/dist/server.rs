//! The SQL 2PC RPC listener (`sql_rpc_bind`; empty = disabled).
//!
//! One task per connection; requests are handled strictly serially per
//! NODE behind a single mutex, which closes the check-then-write race
//! between two concurrent Prepares on the same unique value or row --
//! both would pass validation independently, but the serialized batch
//! writer makes the second one see the first one's staged state.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use super::client;
use super::participant;
use super::proto::{self, Outcome, Req, Resp};
use crate::state::Shared;
use crate::utils;

const MAX_CONNS: usize = 512;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Cap a single Decide watermark jump to prevent clock-poisoning DoS
/// while leaving ample headroom above multi-node degraded fallback gaps.
const MAX_WATERMARK_JUMP: u64 = 1 << 30;


/// Bind `addr` for the 2PC transport (fatal-error style of the other
/// listeners: returns the failure text, never a socket on error).
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Bind `addr` and serve 2PC requests forever.
pub async fn serve(addr: &str, shared: Arc<Shared>) -> io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    serve_on(listener, shared).await
}

/// Serve on an already-bound listener.
pub async fn serve_on(listener: TcpListener, shared: Arc<Shared>) -> io::Result<()> {
    let sem = Arc::new(Semaphore::new(MAX_CONNS));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("sql rpc: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        if !utils::ip_allowed(&shared.conf.ip_list, peer) {
            continue;
        }
        let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
            eprintln!("sql rpc: connection limit ({MAX_CONNS}) reached");
            continue;
        };
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = handle(stream, shared).await {
                eprintln!("sql rpc: connection ended: {e}");
            }
        });
    }
}

/// One connection: optional auth handshake, then request -> reply until EOF.
async fn handle(stream: TcpStream, shared: Arc<Shared>) -> io::Result<()> {
    stream.set_nodelay(true).ok();
    let (mut r, mut w) = stream.into_split();
    let mut authed = shared.conf.raft_token.is_empty();
    loop {
        let timeout_dur = if authed { READ_TIMEOUT } else { AUTH_TIMEOUT };
        let (req, is_bin) = match tokio::time::timeout(timeout_dur, proto::recv_req_auto(&mut r)).await {
            Ok(Ok(pair)) => pair,
            _ => return Ok(()), // EOF, timeout, or garbage: close quietly
        };
        if !authed {
            match req {
                Req::Auth { ref token }
                    if utils::ct_eq(token.as_bytes(), shared.conf.raft_token.as_bytes()) =>
                {
                    authed = true;
                    tokio::time::timeout(
                        WRITE_TIMEOUT,
                        proto::send_resp_auto(&mut w, &Resp::Ack, is_bin),
                    )
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timeout"))??;
                    continue;
                }
                _ => return Ok(()), // unauthenticated request: close immediately
            }
        }
        let resp = dispatch(&req, &shared).await;
        tokio::time::timeout(
            WRITE_TIMEOUT,
            proto::send_resp_auto(&mut w, &resp, is_bin),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timeout"))??;
    }
}

/// Map one request to its reply. All store mutations sit behind the
/// node-wide 2PC mutex (see module doc).
async fn dispatch(req: &Req, shared: &Shared) -> Resp {
    match req {
        Req::Auth { .. } => Resp::Ack,
        Req::Ping => Resp::Pong,
        Req::Prepare {
            txn_id,
            coordinator,
            commit_ts,
            read_ts,
            entries,
        } => {
            let _elr_scope = participant::enter_elr_scope(&shared.store);
            let stripes = crate::sql::tx::commit_latch::stripes_for_2pc_entries(entries);
            let staged_res = {
                let _guard = crate::sql::tx::commit_latch::acquire_stripes(
                    shared.sql_ts.commit_latches(),
                    &stripes,
                )
                .await;
                participant::vote_elr_stage(
                    &shared.store,
                    &shared.raft,
                    &crate::sql::columnar::writer::columnar_dir(&shared.conf),
                    txn_id,
                    coordinator,
                    *commit_ts,
                    *read_ts,
                    entries,
                    &[], // wire participants never receive segments in M2
                )
            };
            match staged_res {
                Ok((participant::Vote::Yes, staged)) => {
                    match participant::await_staged(Arc::clone(&shared.store), staged).await {
                        Ok(()) => Resp::Vote {
                            yes: true,
                            reason: String::new(),
                        },
                        Err(e) => Resp::Vote {
                            yes: false,
                            reason: format!("error: {e}"),
                        },
                    }
                }
                Ok((participant::Vote::No(reason), _)) => Resp::Vote { yes: false, reason },
                Err(e) => Resp::Vote {
                    yes: false,
                    reason: format!("error: {e}"),
                },
            }
        }
        Req::Decide {
            txn_id,
            commit,
            watermark,
            index_ops,
        } => {
            let _elr_scope = participant::enter_elr_scope(&shared.store);
            let marker = participant::read_marker(&shared.store, txn_id);
            let stripes = crate::sql::tx::commit_latch::stripes_for_2pc_decide(
                marker.as_ref(),
                index_ops,
                txn_id,
            );
            let staged_res = {
                let _guard = crate::sql::tx::commit_latch::acquire_stripes(
                    shared.sql_ts.commit_latches(),
                    &stripes,
                )
                .await;
                participant::decide_elr_stage(
                    &shared.store,
                    txn_id,
                    &shared.conf.bind,
                    *commit,
                    index_ops,
                )
            };
            match staged_res {
                Ok((post, staged)) => {
                    if let Err(e) =
                        participant::await_staged(Arc::clone(&shared.store), staged).await
                    {
                        return Resp::Vote {
                            yes: false,
                            reason: format!("error: {e}"),
                        };
                    }
                    let commit_ts = participant::apply_decide_post(
                        &crate::sql::columnar::writer::columnar_dir(&shared.conf),
                        &crate::sql::columnar::registry_of(shared),
                        post,
                    );
                    if *commit {
                        let cur = shared.sql_ts.now();
                        let safe_wm = (*watermark).min(cur.saturating_add(MAX_WATERMARK_JUMP));
                        shared.sql_ts.advance_to(safe_wm.max(commit_ts));
                    }
                    Resp::Ack
                }
                Err(e) => Resp::Vote {
                    yes: false,
                    reason: format!("error: {e}"),
                },
            }
        }
        Req::TxnStatus { txn_id, node } => Resp::Status {
            outcome: participant::status(&shared.store, txn_id, node),
        },
        Req::ScanBand {
            table_id,
            slot_lo,
            slot_hi,
            read_ts,
            projected_cols,
            push_filter,
        } => {
            // Read-only band scan: no mutex, it cannot race the 2PC
            // write path any worse than a local scan could (MVCC
            // versions are immutable once written).
            let res = crate::sql::exec::scan::band_rows_pushed(
                shared,
                *table_id,
                *read_ts,
                *slot_lo,
                *slot_hi,
                projected_cols.as_deref(),
                push_filter.as_ref(),
            );
            match res {
                Ok(rows) => Resp::BandRows {
                    rows,
                    error: String::new(),
                },
                Err(e) => Resp::BandRows {
                    rows: Vec::new(),
                    error: e.to_string(),
                },
            }
        }
        Req::ScanRegion {
            table_id,
            region_ids,
            read_ts,
            projected_cols,
            push_filter,
        } => {
            let res = super::gather::scan_local_regions_pushed(
                shared,
                *table_id,
                *read_ts,
                region_ids,
                projected_cols.as_deref(),
                push_filter.as_ref(),
            );
            match res {
                Ok(rows) => Resp::BandRows {
                    rows,
                    error: String::new(),
                },
                Err(e) => Resp::BandRows {
                    rows: Vec::new(),
                    error: e.to_string(),
                },
            }
        }
        Req::ScanColumnar { table_id, read_ts } => {
            // Same read-only rationale as ScanBand: segment files are
            // immutable once published, so no mutex is needed.
            let res =
                crate::sql::columnar::reader::table_rows_async(shared, *table_id, *read_ts).await;
            match res {
                Ok(rows) => Resp::ColumnarRows {
                    rows,
                    error: String::new(),
                },
                Err(e) => Resp::ColumnarRows {
                    rows: Vec::new(),
                    error: e.to_string(),
                },
            }
        }
    }
}

/// Coordinator helper: address to reach a participant's 2PC port for
/// its RESP address (resolved through the `sql_nodes` registry; None
/// when the peer has not registered its sql_rpc bind yet).
pub fn sql_rpc_of(shared: &Shared, resp_addr: &str) -> Option<String> {
    if resp_addr == shared.conf.bind {
        return None; // self: direct call, no TCP
    }
    #[cfg(feature = "backend-orkv")]
    if let Some(c) = crate::state::lookup_orkv_cluster(&shared.store) {
        if let Some(rpc) = crate::cluster_port::orkv_cluster_lookup_sql_rpc(&c, resp_addr) {
            return Some(rpc);
        }
    }
    let binds = crate::sql::tx::nodes::binds_by_resp(&shared.raft, resp_addr)?;
    (!binds.sql_rpc.is_empty()).then_some(binds.sql_rpc)
}

/// Health probe used by tests and startup wiring.
pub async fn ping(sql_rpc_addr: &str) -> Result<(), String> {
    match client::request(sql_rpc_addr, &Req::Ping).await {
        Ok(Resp::Pong) => Ok(()),
        Ok(other) => Err(format!("unexpected reply: {other:?}")),
        Err(e) => Err(e),
    }
}

/// TxnStatus over TCP (mainly tests; recovery uses HTTP).
pub async fn txn_status(sql_rpc_addr: &str, txn_id: &str, node: &str) -> Result<Outcome, String> {
    match client::request(
        sql_rpc_addr,
        &Req::TxnStatus {
            txn_id: txn_id.to_string(),
            node: node.to_string(),
        },
    )
    .await
    {
        Ok(Resp::Status { outcome }) => Ok(outcome),
        Ok(other) => Err(format!("unexpected reply: {other:?}")),
        Err(e) => Err(e),
    }
}
