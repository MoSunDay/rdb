//! PostgreSQL v3 Wire TCP listener (`MAX_PG_CONNS = 1024`, `allow_ip_list`,
//! `TCP_NODELAY`, 64 KiB `BufWriter`, 10s pre-auth timeout) and per-connection
//! handshake + message loop with guaranteed MVCC rollback on disconnect.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::conf::Config;
use crate::state::Shared;

use super::exec::{dispatch_msg, new_conn_state, PgSessionGuard};
use super::wire::{
    random_salt, read_client_msg, read_cstr, read_startup, verify_password, write_auth_md5,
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
                let peer_host = peer.ip().to_string();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(sock, shared, peer_host).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn handle_conn(sock: TcpStream, shared: Arc<Shared>, peer_host: String) {
    let (read_half, write_half) = sock.into_split();
    let mut reader = BufReader::with_capacity(8 * 1024, read_half);
    let mut writer = BufWriter::with_capacity(WRITE_BUF_CAP, write_half);

    let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let expected_pw = effective_password(&shared.conf).to_string();
    let auth_res = tokio::time::timeout(
        PRE_AUTH_TIMEOUT,
        handshake(&mut reader, &mut writer, &expected_pw, conn_id),
    )
    .await;

    let user = match auth_res {
        Ok(Ok(Some(u))) => u,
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

    let mut guard = PgSessionGuard {
        oracle: &shared.sql_ts,
        state: new_conn_state(&user, &peer_host, conn_id),
    };

    loop {
        match read_client_msg(&mut reader).await {
            Ok(Some(msg)) => {
                match dispatch_msg(&shared, &mut guard.state, msg, &mut writer).await {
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
    let _ = writer.flush().await;
    // `guard` drops here, rolling back any uncommitted MVCC txn + row latches.
}

async fn handshake<R, W>(
    reader: &mut R,
    writer: &mut W,
    expected_pw: &str,
    conn_id: i64,
) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let params = loop {
        match read_startup(reader).await? {
            None | Some(StartupFrame::CancelRequest { .. }) => return Ok(None),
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
    let secret = i32::from_be_bytes(random_salt());
    write_backend_key(writer, conn_id as i32, secret).await?;
    write_ready_for_query(writer, b'I').await?;
    writer.flush().await?;
    Ok(Some(user))
}
