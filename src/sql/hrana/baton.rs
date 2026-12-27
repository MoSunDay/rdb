//! Bounded Hrana `baton` session registry (`10-4` T15: sharded lock-free
//! `DashMap<String, BatonSession>`), rotating cryptographic baton tokens, and
//! idle-TTL MVCC snapshot / row-latch cleanup.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;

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
    pub db_ns: Option<String>,
    pub attached_dbs: HashMap<String, String>,
    pub last_used: Instant,
}

/// Shared sharded Hrana session registry owned by one listener.
pub struct HranaRuntime {
    pub sessions: DashMap<String, BatonSession>,
    pub active_pinned: AtomicUsize,
    pub max_sessions: usize,
    pub idle_ttl: Duration,
    pub next_conn_id: AtomicI64,
    pub baton_seq: AtomicU64,
}

/// RAII guard for a stream-pinned `RDBP` session counted against `rt.max_sessions` (`18-1`).
pub struct PinnedSessionGuard<'a> {
    pub oracle: &'a Oracle,
    pub rt: &'a HranaRuntime,
    pub session: Option<BatonSession>,
}

impl Drop for PinnedSessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut sess) = self.session.take() {
            rollback_session(self.oracle, &mut sess.sql_sess);
        }
        self.rt.active_pinned.fetch_sub(1, Ordering::AcqRel);
    }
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
        sessions: DashMap::new(),
        active_pinned: AtomicUsize::new(0),
        max_sessions: max_sessions.max(1),
        idle_ttl,
        next_conn_id: AtomicI64::new(1),
        baton_seq: AtomicU64::new(1),
    })
}

/// Reserve one pinned session slot against `rt.max_sessions` (sweeping expired
/// DashMap sessions if full) and return an RAII [`PinnedSessionGuard`].
pub fn checkout_pinned_session<'a>(
    oracle: &'a Oracle,
    rt: &'a HranaRuntime,
    peer_host: &str,
    db_ns: Option<String>,
) -> Result<PinnedSessionGuard<'a>, HranaError> {
    let mut reserved = false;
    for attempt in 0..2 {
        loop {
            let pinned = rt.active_pinned.load(Ordering::Acquire);
            if rt.sessions.len() + pinned >= rt.max_sessions {
                break;
            }
            if rt
                .active_pinned
                .compare_exchange_weak(pinned, pinned + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                reserved = true;
                break;
            }
        }
        if reserved {
            break;
        }
        if attempt == 0 {
            sweep_expired(oracle, rt);
        }
    }
    if !reserved {
        return Err(hrana_err(
            "STREAM_LIMIT",
            "maximum concurrent Hrana baton sessions reached",
        ));
    }
    match checkout_session(oracle, rt, None, peer_host, db_ns) {
        Ok(sess) => Ok(PinnedSessionGuard {
            oracle,
            rt,
            session: Some(sess),
        }),
        Err(err) => {
            rt.active_pinned.fetch_sub(1, Ordering::AcqRel);
            Err(err)
        }
    }
}

/// Roll back any open MVCC transaction on `sess`, unregistering its snapshot
/// from `oracle` and releasing every held row latch.
pub fn rollback_session(oracle: &Oracle, sess: &mut SqlSession) {
    crate::sql::tx::pipeline_elr::abort_deferred_horizons(oracle, sess);
    if let Some(txn) = sess.txn.take() {
        tx::rollback(oracle, txn);
    }
}

/// Evict every `baton` idle for at least `rt.idle_ttl` and roll back its MVCC
/// transaction outside DashMap shard locks. Returns the number of reaped streams.
pub fn sweep_expired(oracle: &Oracle, rt: &HranaRuntime) -> usize {
    let expired_keys: Vec<String> = rt
        .sessions
        .iter()
        .filter(|e| e.value().last_used.elapsed() >= rt.idle_ttl)
        .map(|e| e.key().clone())
        .collect();
    let mut expired = Vec::with_capacity(expired_keys.len());
    for k in expired_keys {
        if let Some((_, sess)) = rt.sessions.remove(&k) {
            expired.push(sess);
        }
    }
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
    db_ns: Option<String>,
) -> Result<BatonSession, HranaError> {
    if let Some(tok) = baton {
        let Some((_, mut sess)) = rt.sessions.remove(tok) else {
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
        if db_ns.is_some() && sess.db_ns != db_ns {
            rollback_session(oracle, &mut sess.sql_sess);
            return Err(hrana_err(
                "NAMESPACE_MISMATCH",
                "baton belongs to a different database namespace",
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
        db: db_ns.clone().unwrap_or_default(),
        strict_pk: true,
        ..Default::default()
    };
    Ok(BatonSession {
        sql_sess,
        stored_sqls: HashMap::new(),
        db_ns,
        attached_dbs: HashMap::new(),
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
    if rt.sessions.len() + rt.active_pinned.load(Ordering::Acquire) < rt.max_sessions {
        rt.sessions.insert(tok.clone(), sess);
        return Ok(tok);
    }
    sweep_expired(oracle, rt);
    if rt.sessions.len() + rt.active_pinned.load(Ordering::Acquire) >= rt.max_sessions {
        rollback_session(oracle, &mut sess.sql_sess);
        return Err(hrana_err(
            "STREAM_LIMIT",
            "maximum concurrent Hrana baton sessions reached",
        ));
    }
    rt.sessions.insert(tok.clone(), sess);
    Ok(tok)
}

/// Generate a cryptographically random, rotating baton token (128-bit OS
/// entropy + monotonic sequence suffix so collisions are impossible).
pub fn generate_baton(seq: &AtomicU64) -> String {
    let mut raw = [0u8; 16];
    let n = seq.fetch_add(1, Ordering::Relaxed);
    if getrandom::getrandom(&mut raw).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let a = nanos ^ (u64::from(std::process::id()) << 32) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let b = a.wrapping_mul(0xBF58_476D_1CE4_E5B9).rotate_left(27) ^ n;
        raw[..8].copy_from_slice(&a.to_le_bytes());
        raw[8..].copy_from_slice(&b.to_le_bytes());
    }
    format!("{}-{n:x}", hex::encode(raw))
}
