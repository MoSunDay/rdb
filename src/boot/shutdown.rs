//! Graceful SIGTERM/SIGINT signal handling and bounded shutdown drain.

use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "legacy-raft")]
use rdb::rcache::{http::StoreSlot, RdbRaft};
#[cfg(feature = "turso-engine")]
use rdb::sql;
use rdb::state;

async fn flush_lite_offsets(shared: &Arc<state::Shared>) {
    const BOUND: Duration = Duration::from_secs(5);
    match tokio::time::timeout(BOUND, rdb::lite::flush_offsets_once(shared)).await {
        Ok(Ok(())) => eprintln!("[shutdown] lite offset flush done"),
        Ok(Err(e)) => eprintln!("[shutdown] lite offset flush failed: {e}"),
        Err(_) => eprintln!("[shutdown] lite offset flush timed out after 5s, giving up"),
    }
}

/// Wait for the first SIGTERM or SIGINT.
pub async fn wait_for_signal() {
    let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    let interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
    match (term, interrupt) {
        (Ok(mut t), Ok(mut i)) => {
            tokio::select! {
                _ = t.recv() => eprintln!("received SIGTERM, shutting down gracefully"),
                _ = i.recv() => eprintln!("received SIGINT, shutting down gracefully"),
            }
        }
        (Ok(mut t), Err(e)) => {
            eprintln!("[shutdown] cannot watch SIGINT: {e}");
            let _ = t.recv().await;
            eprintln!("received SIGTERM, shutting down gracefully");
        }
        (Err(e), Ok(mut i)) => {
            eprintln!("[shutdown] cannot watch SIGTERM: {e}");
            let _ = i.recv().await;
            eprintln!("received SIGINT, shutting down gracefully");
        }
        (Err(e1), Err(e2)) => {
            eprintln!("[shutdown] cannot watch SIGTERM ({e1}) or SIGINT ({e2})");
            std::future::pending::<()>().await;
        }
    }
}

/// Flush Lite offsets, checkpoint Turso WALs, shut down Raft cleanly, and clear
/// the HTTP store slot before returning to `main()` for runtime teardown.
/// Flush Lite offsets and checkpoint optional Turso WALs cleanly (zero-Raft).
pub async fn drain_local_and_stop(shared: &Arc<state::Shared>) {
    flush_lite_offsets(shared).await;
    state::detach_extent_runtime(&shared.store);
    #[cfg(feature = "turso-engine")]
    if tokio::time::timeout(Duration::from_secs(3), sql::turso::shutdown_all())
        .await
        .is_err()
    {
        eprintln!("[shutdown] turso checkpoint timed out after 3s");
    }
}

#[cfg(feature = "legacy-raft")]
pub async fn drain_and_stop(
    shared: &Arc<state::Shared>,
    raft: &Arc<RdbRaft>,
    http_store_slot: &StoreSlot,
) {
    flush_lite_offsets(shared).await;
    state::detach_extent_runtime(&shared.store);
    #[cfg(feature = "turso-engine")]
    if tokio::time::timeout(Duration::from_secs(3), sql::turso::shutdown_all())
        .await
        .is_err()
    {
        eprintln!("[shutdown] turso checkpoint timed out after 3s");
    }
    match tokio::time::timeout(Duration::from_secs(3), raft.shutdown()).await {
        Ok(Ok(())) => eprintln!("[shutdown] raft shutdown done"),
        Ok(Err(e)) => eprintln!("[shutdown] raft shutdown failed: {e}"),
        Err(_) => eprintln!("[shutdown] raft shutdown timed out after 3s"),
    }
    *http_store_slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}
