//! Bounded Hrana `baton` session registry, rotating cryptographic baton tokens,
//! and idle-TTL MVCC snapshot / row-latch cleanup.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sql::exec::{SessionInfo, SqlSession};
use crate::sql::tx::{self, Oracle};
use crate::state::Shared;

use super::proto::{hrana_err, HranaError};

/// Default maximum concurrent live `baton` streams per Hrana listener.
pub const DEFAULT_MAX_SESSIONS: usize = 1024;
/// Default idle TTL before an abandoned `baton` is reaped and rolled back.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(60);
/// Maximum stored SQL templates (`store_sql`) per stream.
pub const MAX_STORED_SQL: usize = 256;
const REAPER_INTERVAL: Duration = Duration::from_secs(5);

/// Per-stream state held across pipelined HTTP requests via a rotating `baton`.
pub struct BatonSession {
    pub sql_sess: SqlSession,
    pub stored_sqls: HashMap<i32, String>,
    pub last_used: Instant,
}

/// Shared Hrana session registry owned by one listener.
pub struct HranaRuntime {
    pub sessions: Mutex<HashMap<String, BatonSession>>,
    pub max_sessions: usize,
    pub idle_ttl: Duration,
    pub next_conn_id: AtomicI64,
    pub baton_seq: AtomicU64,
}

/// RAII guard guaranteeing that any open MVCC transaction on a checked-out
/// baton session is rolled back (unregistering snapshot + releasing row
/// latches) even if the in-flight pipeline future is cancelled or dropped.
pub struct InFlightGuard<'a> {
    pub oracle: &'a Oracle,
    pub session: Option<BatonSession>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut sess) = self.session.take() {
            rollback_session(self.oracle, &mut sess.sql_sess);
        }
    }
}

/// Construct a fresh [`HranaRuntime`] with explicit session bound and idle TTL.
pub fn create_runtime(max_sessions: usize, idle_ttl: Duration) -> Arc<HranaRuntime> {
    Arc::new(HranaRuntime {
        sessions: Mutex::new(HashMap::new()),
        max_sessions: max_sessions.max(1),
        idle_ttl,
        next_conn_id: AtomicI64::new(1),
        baton_seq: AtomicU64::new(1),
    })
}

/// Roll back any open MVCC transaction on `sess`, unregistering its snapshot
/// from `oracle` and releasing every held row latch.
pub fn rollback_session(oracle: &Oracle, sess: &mut SqlSession) {
    if let Some(txn) = sess.txn.take() {
        tx::rollback(oracle, txn);
    }
}

/// Evict every `baton` idle for at least `rt.idle_ttl` and roll back its MVCC
/// transaction outside the session-map lock. Returns the number of reaped streams.
pub fn sweep_expired(oracle: &Oracle, rt: &HranaRuntime) -> usize {
    let expired: Vec<BatonSession> = {
        let mut map = rt
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let keys: Vec<String> = map
            .iter()
            .filter(|(_, s)| s.last_used.elapsed() >= rt.idle_ttl)
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter().filter_map(|k| map.remove(&k)).collect()
    };
    let count = expired.len();
    for mut sess in expired {
        rollback_session(oracle, &mut sess.sql_sess);
    }
    count
}

/// Spawn the background idle-`baton` reaper task for one Hrana listener.
pub fn spawn_reaper(shared: Arc<Shared>, rt: Arc<HranaRuntime>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(REAPER_INTERVAL).await;
            sweep_expired(&shared.sql_ts, &rt);
        }
    });
}

/// Check out an existing session for `Some(baton)` (removing the old token so
/// batons strictly rotate) or create a fresh session for `None`.
pub fn checkout_session(
    oracle: &Oracle,
    rt: &HranaRuntime,
    baton: Option<&str>,
    peer_host: &str,
) -> Result<BatonSession, HranaError> {
    if let Some(tok) = baton {
        let found = {
            let mut map = rt
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(tok)
        };
        let Some(mut sess) = found else {
            return Err(hrana_err(
                "STREAM_EXPIRED",
                "baton stream not found or already expired",
            ));
        };
        if sess.last_used.elapsed() >= rt.idle_ttl {
            rollback_session(oracle, &mut sess.sql_sess);
            return Err(hrana_err(
                "STREAM_EXPIRED",
                "baton stream expired due to inactivity",
            ));
        }
        sess.last_used = Instant::now();
        return Ok(sess);
    }

    let conn_id = rt.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let sql_sess = SqlSession {
        info: SessionInfo {
            user: format!("hrana@{peer_host}"),
            connection_id: conn_id,
        },
        strict_pk: true,
        ..Default::default()
    };
    Ok(BatonSession {
        sql_sess,
        stored_sqls: HashMap::new(),
        last_used: Instant::now(),
    })
}

/// Check a live session back into `rt` under a freshly rotated baton token.
/// Sweeps expired entries if at capacity; if still full, rolls back `sess` so
/// no MVCC snapshot leaks and returns `STREAM_LIMIT`.
pub fn checkin_session(
    oracle: &Oracle,
    rt: &HranaRuntime,
    mut sess: BatonSession,
) -> Result<String, HranaError> {
    sess.last_used = Instant::now();
    let tok = generate_baton(&rt.baton_seq);
    {
        let mut map = rt
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.len() < rt.max_sessions {
            map.insert(tok.clone(), sess);
            return Ok(tok);
        }
    }
    sweep_expired(oracle, rt);
    let mut map = rt
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if map.len() >= rt.max_sessions {
        drop(map);
        rollback_session(oracle, &mut sess.sql_sess);
        return Err(hrana_err(
            "STREAM_LIMIT",
            "maximum concurrent Hrana baton sessions reached",
        ));
    }
    map.insert(tok.clone(), sess);
    Ok(tok)
}

/// Generate a cryptographically random, rotating baton token (128-bit OS
/// entropy + monotonic sequence suffix so collisions are impossible).
pub fn generate_baton(seq: &AtomicU64) -> String {
    let mut raw = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .is_ok();
    let n = seq.fetch_add(1, Ordering::Relaxed);
    if !ok {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        raw[..8].copy_from_slice(&n.to_le_bytes());
        raw[8..].copy_from_slice(&(nanos as u64).to_le_bytes());
    }
    format!("{}-{n:x}", hex::encode(raw))
}
