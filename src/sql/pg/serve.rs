//! PostgreSQL v3 Wire TCP listener (`MAX_PG_CONNS = 1024`, `allow_ip_list`,
//! `TCP_NODELAY`, 64 KiB `BufWriter`, 10s pre-auth timeout) and per-connection
//! handshake + message loop with guaranteed MVCC rollback on disconnect.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::conf::Config;
use crate::state::Shared;

use super::cancel::{
    new_cancel_registry, register_cancel, trigger_cancel, PgCancelGuard, PgCancelHandle,
    PgCancelRegistry,
};
use super::exec::{dispatch_msg_slice, new_conn_state, PgSessionGuard};
use super::wire::{
    random_salt, read_client_msg, read_client_msg_into, read_cstr, read_startup, verify_password, write_auth_md5,
    write_auth_ok, write_backend_key, write_error, write_param_status, write_ready_for_query,
    write_ssl_reject, StartupFrame,
};

const MAX_PG_CONNS: usize = 1024;
const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_BUF_CAP: usize = 64 * 1024;

static NEXT_CONN_ID: AtomicI64 = AtomicI64::new(1);

/// Bind a non-blocking Tokio [`TcpListener`] for the PGWire v3 frontend.
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Resolve active PG password (`pg_password` if set, falling back to `raft_token`).
pub fn effective_password(conf: &Config) -> &str {
    if !conf.pg_password.is_empty() {
        &conf.pg_password
    } else {
        &conf.raft_token
    }
}

/// Accept loop matching the MySQL frontend's safety and performance envelope.
pub async fn serve(listener: TcpListener, shared: Arc<Shared>) {
    let sem = Arc::new(Semaphore::new(MAX_PG_CONNS));
    let cancel_reg = new_cancel_registry();
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                    continue;
                };
                let _ = sock.set_nodelay(true);
                let shared = Arc::clone(&shared);
                let cancel_reg = Arc::clone(&cancel_reg);
                let peer_host = peer.ip().to_string();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(sock, shared, peer_host, cancel_reg).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn handle_conn(
    sock: TcpStream,
    shared: Arc<Shared>,
    peer_host: String,
    cancel_reg: Arc<PgCancelRegistry>,
) {
    sock.set_nodelay(true).ok();
    let (read_half, write_half) = sock.into_split();
    let mut reader = BufReader::with_capacity(WRITE_BUF_CAP, read_half);
    let mut writer = BufWriter::with_capacity(WRITE_BUF_CAP, write_half);

    let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let expected_pw = effective_password(&shared.conf).to_string();
    let auth_res = tokio::time::timeout(
        PRE_AUTH_TIMEOUT,
        handshake(&mut reader, &mut writer, &expected_pw, conn_id, &cancel_reg),
    )
    .await;

    let (user, cancel_handle, _cancel_guard) = match auth_res {
        Ok(Ok(Some(res))) => res,
        Ok(Ok(None)) => return,
        Ok(Err(e)) => {
            eprintln!("[pg] handshake error from {peer_host}: {e}");
            return;
        }
        Err(_) => {
            let _ = write_error(&mut writer, "FATAL", "08006", "authentication timeout").await;
            let _ = writer.flush().await;
            return;
        }
    };

    let mut state = new_conn_state(&user, &peer_host, conn_id);
    state.cancel = cancel_handle;
    let mut guard = PgSessionGuard {
        oracle: &shared.sql_ts,
        state,
    };

    let mut read_buf: Vec<u8> = Vec::with_capacity(512);
    loop {
        // Zero-copy fast paths on borrowed BufReader slice:
        // 1) Simple Query ('Q'): ONE syscall direct write.
        // 2) Extended pipeline N*(Bind+Execute)+Sync ('B'): batch-encoded into out_buf,
        //    flushed ONCE on Sync (or threshold if spanning multiple TCP packets).
        let fast_done: Option<(usize, bool)> = {
            let buf = match reader.fill_buf().await {
                Ok([]) => break,
                Ok(b) => b,
                Err(e) => {
                    let _ = super::wire::flush_out_buf(&mut writer, &mut guard.state.out_buf).await;
                    let _ = write_error(&mut writer, "FATAL", "08P01", &e.to_string()).await;
                    let _ = writer.flush().await;
                    break;
                }
            };
            if buf.len() >= 5 && buf[0] == b'Q' && guard.state.out_buf.is_empty() {
                let mlen = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                let total = 1 + mlen;
                if (5..=512).contains(&mlen)
                    && buf.len() >= total
                    && !guard.state.in_failed_txn
                    && !guard.state.cancel.is_cancelled()
                    && guard.state.sql_sess.txn.is_none()
                    && guard.state.sql_sess.trigger_depth == 0
                    && (guard.state.sql_sess.db.is_empty()
                        || guard.state.sql_sess.db.eq_ignore_ascii_case("rdb"))
                    && super::fast_wire::try_encode_pg_simple_query(
                        &shared,
                        &buf[5..total],
                        b'I',
                        &mut guard.state.pg_fast_wire,
                        &mut guard.state.out_buf,
                    )
                {
                    guard.state.sql_sess.last_row_count = -1;
                    Some((total, true))
                } else {
                    None
                }
            } else if buf.len() >= 5 && buf[0] == b'B' {
                super::fast_pipeline::try_consume_pg_extended_pipeline(&shared, &mut guard.state, buf)
            } else {
                None
            }
        };
        if let Some((consumed, should_flush)) = fast_done {
            reader.consume(consumed);
            if should_flush {
                if writer.buffer().is_empty() {
                    if writer.get_mut().write_all(&guard.state.out_buf).await.is_err() {
                        break;
                    }
                } else if writer.write_all(&guard.state.out_buf).await.is_err()
                    || writer.flush().await.is_err()
                {
                    break;
                }
                guard.state.out_buf.clear();
            } else if super::wire::maybe_flush_out_buf(&mut writer, &mut guard.state.out_buf)
                .await
                .is_err()
            {
                break;
            }
            continue;
        }
        match read_client_msg_into(&mut reader, &mut read_buf).await {
            Ok(Some(tag)) => {
                match dispatch_msg_slice(&shared, &mut guard.state, tag, &read_buf, &mut writer).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(_) => break,
                }
            }
            Ok(None) => break,
            Err(e) => {
                let _ = write_error(&mut writer, "FATAL", "08P01", &e.to_string()).await;
                let _ = writer.flush().await;
                break;
            }
        }
    }
    let _ = super::wire::flush_out_buf(&mut writer, &mut guard.state.out_buf).await;
    let _ = writer.flush().await;
    // `guard` drops here, rolling back any uncommitted MVCC txn + row latches.
}

async fn handshake<R, W>(
    reader: &mut R,
    writer: &mut W,
    expected_pw: &str,
    conn_id: i64,
    cancel_reg: &Arc<PgCancelRegistry>,
) -> std::io::Result<Option<(String, Arc<PgCancelHandle>, PgCancelGuard)>>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let params = loop {
        match read_startup(reader).await? {
            None => return Ok(None),
            Some(StartupFrame::CancelRequest { pid, secret }) => {
                trigger_cancel(cancel_reg, pid, secret);
                return Ok(None);
            }
            Some(StartupFrame::SslRequest | StartupFrame::GssEncRequest) => {
                write_ssl_reject(writer).await?;
            }
            Some(StartupFrame::UnsupportedVersion(v)) => {
                write_error(
                    writer,
                    "FATAL",
                    "0A000",
                    &format!("unsupported protocol version {v}"),
                )
                .await?;
                writer.flush().await?;
                return Ok(None);
            }
            Some(StartupFrame::Startup { params }) => break params,
        }
    };

    let user = params
        .get("user")
        .cloned()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "postgres".to_string());

    if expected_pw.is_empty() {
        write_error(
            writer,
            "FATAL",
            "28P01",
            "authentication required: no password configured",
        )
        .await?;
        writer.flush().await?;
        return Ok(None);
    }

    let salt = random_salt();
    write_auth_md5(writer, salt).await?;
    writer.flush().await?;

    let Some(pw_msg) = read_client_msg(reader).await? else {
        return Ok(None);
    };
    if pw_msg.tag != b'p' {
        write_error(writer, "FATAL", "08P01", "expected PasswordMessage").await?;
        writer.flush().await?;
        return Ok(None);
    }
    let received = read_cstr(&pw_msg.payload, 0).map(|(s, _)| s).unwrap_or("");
    if !verify_password(&user, expected_pw, Some(salt), received) {
        write_error(
            writer,
            "FATAL",
            "28P01",
            &format!("password authentication failed for user \"{user}\""),
        )
        .await?;
        writer.flush().await?;
        return Ok(None);
    }

    write_auth_ok(writer).await?;
    for (k, v) in [
        ("server_version", "16.0 (rdb)"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("TimeZone", "UTC"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
    ] {
        write_param_status(writer, k, v).await?;
    }
    let raw_secret = i32::from_be_bytes(random_salt());
    let secret = if raw_secret == 0 { 1 } else { raw_secret };
    let (cancel_handle, cancel_guard) = register_cancel(cancel_reg, conn_id as i32, secret);
    write_backend_key(writer, conn_id as i32, secret).await?;
    write_ready_for_query(writer, b'I').await?;
    writer.flush().await?;
    Ok(Some((user, cancel_handle, cancel_guard)))
}
