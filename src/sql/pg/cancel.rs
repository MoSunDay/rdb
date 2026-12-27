//! PostgreSQL v3 `BackendKeyData` / `CancelRequest` registry & cancellable query helpers (`29-1`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

/// Standard PostgreSQL SQLSTATE for user-initiated query cancellation.
pub const SQLSTATE_QUERY_CANCELED: &str = "57014";
/// Standard PostgreSQL message emitted when a query is canceled via `CancelRequest`.
pub const MSG_QUERY_CANCELED: &str = "canceling statement due to user request";
const MAX_PG_SLEEP_SECS: f64 = 60.0;

/// Per-connection atomic cancel flag paired with a zero-spin [`Notify`] wake handle.
pub struct PgCancelHandle {
    cancelled: AtomicBool,
    notify: Notify,
}

impl Default for PgCancelHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl PgCancelHandle {
    pub fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    #[inline]
    pub fn take_cancelled(&self) -> bool {
        self.cancelled.swap(false, Ordering::AcqRel)
    }

    pub fn trigger(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Wait until this handle is triggered, consuming the flag with zero lost wakeups.
    pub async fn wait_cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.cancelled.swap(false, Ordering::AcqRel) {
                return;
            }
            notified.await;
            if self.cancelled.swap(false, Ordering::AcqRel) {
                return;
            }
        }
    }
}

/// Listener-scoped map from `(backend_pid, secret_key)` to active [`PgCancelHandle`].
pub struct PgCancelRegistry {
    entries: Mutex<HashMap<(i32, i32), Arc<PgCancelHandle>>>,
}

/// RAII registration guard removing `(pid, secret)` on disconnect.
pub struct PgCancelGuard {
    registry: Arc<PgCancelRegistry>,
    key: (i32, i32),
}

impl Drop for PgCancelGuard {
    fn drop(&mut self) {
        let mut map = self
            .registry
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&self.key);
    }
}

/// Create an empty [`PgCancelRegistry`] shared across one PGWire listener.
pub fn new_cancel_registry() -> Arc<PgCancelRegistry> {
    Arc::new(PgCancelRegistry {
        entries: Mutex::new(HashMap::new()),
    })
}

/// Register one authenticated PG session and return its cancel handle + RAII guard.
pub fn register_cancel(
    registry: &Arc<PgCancelRegistry>,
    pid: i32,
    secret: i32,
) -> (Arc<PgCancelHandle>, PgCancelGuard) {
    let handle = Arc::new(PgCancelHandle::new());
    let key = (pid, secret);
    let mut map = registry
        .entries
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(key, Arc::clone(&handle));
    (
        handle,
        PgCancelGuard {
            registry: Arc::clone(registry),
            key,
        },
    )
}

/// Trigger cancellation for `(pid, secret)` if registered; returns `true` on match.
pub fn trigger_cancel(registry: &PgCancelRegistry, pid: i32, secret: i32) -> bool {
    let handle = {
        let map = registry
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(&(pid, secret)).cloned()
    };
    match handle {
        Some(h) => {
            h.trigger();
            true
        }
        None => false,
    }
}

/// Parse standalone `SELECT pg_sleep(<seconds>)` for PGWire cancellation / sleep parity.
pub fn try_parse_pg_sleep(sql: &str) -> Result<Option<Duration>, (&'static str, String)> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let lower = trimmed.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("select") else {
        return Ok(None);
    };
    let expr = rest.trim();
    let Some(inner) = expr.strip_prefix("pg_sleep(").and_then(|s| s.strip_suffix(')')) else {
        return Ok(None);
    };
    let secs: f64 = inner
        .trim()
        .parse()
        .map_err(|_| ("22P02", format!("invalid pg_sleep argument: {inner}")))?;
    if !secs.is_finite() || secs < 0.0 || secs > MAX_PG_SLEEP_SECS {
        return Err((
            "22023",
            format!("pg_sleep duration must be between 0 and {MAX_PG_SLEEP_SECS} seconds"),
        ));
    }
    Ok(Some(Duration::from_secs_f64(secs)))
}

/// Encode the single empty-text row returned by PostgreSQL `SELECT pg_sleep(...)`.
pub fn push_pg_sleep_row(out_buf: &mut bytes::BytesMut) {
    let col = [super::wire::PgColDesc {
        name: "pg_sleep".into(),
        oid: super::types::OID_TEXT,
        type_len: -1,
        format: 0,
    }];
    super::wire::push_row_description(out_buf, &col);
    super::wire::push_data_row(out_buf, &[crate::sql::storage::schema::Value::Str(String::new())], &[]);
    super::wire::push_command_complete(out_buf, "SELECT 1");
}

/// Sleep for `dur`, aborting immediately with SQLSTATE `57014` if `cancel` fires.
pub async fn run_cancellable_sleep(
    dur: Duration,
    cancel: &PgCancelHandle,
) -> Result<(), (&'static str, String)> {
    if cancel.take_cancelled() {
        return Err((SQLSTATE_QUERY_CANCELED, MSG_QUERY_CANCELED.into()));
    }
    tokio::select! {
        biased;
        () = cancel.wait_cancelled() => Err((SQLSTATE_QUERY_CANCELED, MSG_QUERY_CANCELED.into())),
        () = tokio::time::sleep(dur) => Ok(()),
    }
}
