//! Linux Unix Domain Socket SQL listener (`0600` permissions, stale-socket
//! cleanup, symlink refusal, and RAII unlink on drop) supporting both Hrana
//! HTTP v2/v3 and MySQL wire protocols over zero-TCP-stack local IPC.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use opensrv_mysql::AsyncMysqlIntermediary;
use tokio::io::BufWriter;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;

use crate::sql::front::serve::effective_user;
use crate::sql::front::shim::{intermediary_options, new_shim};
use crate::sql::hrana::baton::{
    create_runtime, spawn_reaper, DEFAULT_IDLE_TTL, DEFAULT_MAX_SESSIONS,
};
use crate::sql::hrana::http::handle_stream;
use crate::sql::tx;
use crate::state::Shared;

const MAX_UNIX_CONNS: usize = 1024;
static NEXT_UNIX_MYSQL_ID: AtomicU64 = AtomicU64::new(1);

/// Protocol spoken over a Unix Domain Socket listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixProtocol {
    Hrana,
    MySql,
}

/// Parse configured protocol label (`"mysql"` -> `MySql`, default `"hrana"` -> `Hrana`).
pub fn parse_protocol(raw: &str) -> UnixProtocol {
    if raw.trim().eq_ignore_ascii_case("mysql") {
        UnixProtocol::MySql
    } else {
        UnixProtocol::Hrana
    }
}

/// RAII guard that unlinks the Unix socket path when the listener exits or drops.
#[derive(Debug)]
pub struct UnixSocketGuard {
    path: PathBuf,
}

impl UnixSocketGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Safely prepare and bind a Unix Domain Socket at `path`:
/// - refuses symlinks and non-socket regular files/directories;
/// - probes any pre-existing socket: refuses if actively listening, unlinks if stale;
/// - creates parent directories if needed;
/// - enforces strict `0o600` owner-only permissions immediately upon bind.
pub fn bind_unix(path: &Path) -> Result<(UnixListener, UnixSocketGuard), String> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to bind unix socket over symlink {}",
                path.display()
            ));
        }
        if !meta.file_type().is_socket() {
            return Err(format!(
                "refusing to overwrite non-socket file {}",
                path.display()
            ));
        }
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => {
                return Err(format!(
                    "unix socket {} is already active in another process",
                    path.display()
                ));
            }
            Err(_) => {
                std::fs::remove_file(path)
                    .map_err(|e| format!("remove stale socket {}: {e}", path.display()))?;
            }
        }
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
    }

    let listener = UnixListener::bind(path)
        .map_err(|e| format!("bind unix socket {}: {e}", path.display()))?;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(path);
        return Err(format!("chmod 0600 {}: {e}", path.display()));
    }
    Ok((
        listener,
        UnixSocketGuard {
            path: path.to_path_buf(),
        },
    ))
}

/// Serve either Hrana HTTP v2/v3 or MySQL protocol on a bound Unix socket,
/// holding `_guard` so task abort/shutdown unlinks the socket cleanly.
pub async fn serve_unix(
    listener: UnixListener,
    _guard: UnixSocketGuard,
    shared: Arc<Shared>,
    protocol: UnixProtocol,
) {
    match protocol {
        UnixProtocol::Hrana => serve_unix_hrana(listener, shared).await,
        UnixProtocol::MySql => serve_unix_mysql(listener, shared).await,
    }
}

async fn serve_unix_hrana(listener: UnixListener, shared: Arc<Shared>) {
    let rt = create_runtime(DEFAULT_MAX_SESSIONS, DEFAULT_IDLE_TTL);
    spawn_reaper(Arc::clone(&shared), Arc::clone(&rt));
    let sem = Arc::new(Semaphore::new(MAX_UNIX_CONNS));
    loop {
        match listener.accept().await {
            Ok((sock, _)) => {
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                    continue;
                };
                let shared = Arc::clone(&shared);
                let rt = Arc::clone(&rt);
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_stream(sock, shared, rt, "unix".to_string()).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn serve_unix_mysql(listener: UnixListener, shared: Arc<Shared>) {
    let user = effective_user(&shared.conf.mysql_user);
    let password = shared.conf.mysql_password.clone();
    let sem = Arc::new(Semaphore::new(MAX_UNIX_CONNS));
    loop {
        match listener.accept().await {
            Ok((sock, _)) => {
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                    continue;
                };
                let shared = Arc::clone(&shared);
                let user = user.clone();
                let password = password.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_mysql_unix_conn(sock, shared, user, password).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn handle_mysql_unix_conn(
    sock: UnixStream,
    shared: Arc<Shared>,
    user: String,
    password: String,
) {
    let (read_half, write_half) = sock.into_split();
    let writer = BufWriter::with_capacity(64 * 1024, write_half);
    let seed = NEXT_UNIX_MYSQL_ID.fetch_add(1, Ordering::Relaxed);
    let shim = new_shim::<BufWriter<tokio::net::unix::OwnedWriteHalf>>(
        Arc::clone(&shared),
        user,
        password,
        seed,
        "unix".to_string(),
    );
    let sess = shim.session_handle();
    let opts = intermediary_options();
    let _ = AsyncMysqlIntermediary::run_with_options(shim, read_half, writer, &opts).await;
    let mut guard = sess.lock().await;
    if let Some(txn) = guard.txn.take() {
        tx::rollback(&shared.sql_ts, txn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unix_socket_enforces_0600_cleans_stale_refuses_live_and_unlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("rdb.sock");

        // Regular file must not be overwritten.
        let regular = dir.path().join("regular.txt");
        std::fs::write(&regular, b"keep").unwrap();
        assert!(bind_unix(&regular).is_err());

        // Bind fresh socket -> mode 0600.
        let (listener, guard) = bind_unix(&sock_path).expect("bind");
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Second bind while live listener exists must fail.
        assert!(bind_unix(&sock_path).is_err());

        // Dropping listener + guard unlinks the socket cleanly.
        drop(listener);
        drop(guard);
        assert!(!sock_path.exists());

        // Stale socket left behind by an abrupt crash is cleaned and re-bound.
        let stale = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        drop(stale);
        assert!(sock_path.exists());
        let (_l2, g2) = bind_unix(&sock_path).expect("rebind stale");
        let mode2 = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode2, 0o600);
        drop(g2);
        assert!(!sock_path.exists());
    }
}
