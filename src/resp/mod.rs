//! RESP server layer: TCP listener + per-connection command machine.
//!
//! Mirrors Go `internal/server/server.go`: bind on the configured address,
//! accept connections, hand each socket to `conn::handle_conn`. The AUTH
//! gate and `-ERR: NOAUTH` text come from the MoSunDay/redcon fork; the
//! command dispatch/routing pipeline itself lives in `conn.rs`.

pub mod client;
pub mod codec;
pub mod conn;
pub mod frame_slice;
pub mod pipeline_batch;
pub mod pipeline_batch_range;
mod pipeline_batch_stream;
pub mod pipeline_batch_read;
pub mod pipeline_read;
pub mod pubsub;
pub mod typed_key_filter;
pub mod write_group_commit;
pub mod pubsub_cmd;
pub mod resp3;

use std::sync::Arc;
use std::time::Duration;

use crate::state;

/// Bind a TCP listener on `addr`. Error text mirrors Go
/// `confLogger.Fatal(fmt.Sprintf("listen %s failed: %s", ...))`.
///
/// Synchronous (std listener converted to tokio) so callers can grab
/// `local_addr()` before handing the listener to [`serve`].
pub fn bind(addr: &str) -> Result<tokio::net::TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    tokio::net::TcpListener::from_std(std_listener)
        .map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Accept loop (Go redcon `ListenAndServe`): one task per connection.
/// Accept errors are skipped, matching redcon's silent retry, but with a
/// 10ms backoff so an EMFILE-style error storm cannot busy-spin the loop.
/// Accepted sockets get `TCP_NODELAY` like Redis (`acceptCommonHandler`)
/// and `sql::dist`; replies here are already one write per batch, so this
/// is parity with the other listeners, not a measured win (batch-14 R5).
const MAX_RESP_CONNS: usize = 16_384;

pub async fn serve(listener: tokio::net::TcpListener, shared: Arc<state::Shared>) -> ! {
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_RESP_CONNS));
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let Ok(permit) = sem.clone().try_acquire_owned() else {
                    continue;
                };
                sock.set_nodelay(true).ok();
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    conn::handle_conn(sock, shared).await;
                });
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conf;
    use crate::monitor;
    use crate::store;
    use crate::topology;
    use std::sync::RwLock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn ephemeral_shared() -> Arc<state::Shared> {
        let c = conf::Config {
            bind: "127.0.0.1:0".to_string(),
            raft_token: "tok".to_string(),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("rdb-resp-mod-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = store::data_path(dir.to_str().unwrap(), &c.bind);
        let st = store::open(path.to_str().unwrap()).unwrap();
        Arc::new(state::Shared {
            mode: state::Mode::Normal,
            store: Arc::new(st),
            topology: Arc::new(RwLock::new(topology::empty())),
            raft: Arc::new(RwLock::new(state::stub_raft(&c))),
            monitor: Arc::new(monitor::new_collector()),
            latch: crate::ds::latch::Latch::new(),
            wait_hub: crate::ds::wait::WaitHub::new(),
            lite: std::sync::Arc::new(crate::lite::new_runtime()),
            sql_ts: std::sync::Arc::new(crate::sql::tx::Oracle::new()),
            migrating: std::sync::Arc::new(RwLock::new(std::collections::HashMap::new())),
            importing: std::sync::Arc::new(RwLock::new(std::collections::HashMap::new())),
            migrate_busy: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            conf: c,
        })
    }

    #[tokio::test]
    async fn bind_error_text_and_serve_roundtrip() {
        let err = bind("999.999.999.999:99").unwrap_err();
        assert!(
            err.starts_with("listen 999.999.999.999:99 failed: "),
            "{err}"
        );

        let shared = ephemeral_shared();
        let listener = bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(serve(listener, shared));

        let mut sock = tokio::net::TcpStream::connect(addr).await.expect("connect");
        // Pre-auth anything is rejected with the fork's exact NOAUTH text.
        sock.write_all(b"*1\r\n$4\r\nPING\r\n").await.unwrap();
        let mut buf = vec![0u8; 14];
        tokio::time::timeout(std::time::Duration::from_secs(5), sock.read_exact(&mut buf))
            .await
            .expect("timeout")
            .expect("read");
        assert_eq!(buf, b"-ERR: NOAUTH\r\n");
    }
}
