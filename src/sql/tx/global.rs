//! M3: cluster-global timestamp allocation (the `ClusterTs` core).
//!
//! M1's oracle hands out node-local timestamps; once `cluster init`
//! makes `topology.cluster_ready` true, every node switches (behind the
//! SAME [`super::Oracle`] API) to blocks leased from a raft-authorized
//! global cursor:
//! - the leader persists `sql_ts_cursor = lo + size` via raft BEFORE a
//!   block `[lo, lo+size)` is served, so a crash or leadership change
//!   never reuses a timestamp (the new leader's first `lo` is the cursor
//!   the old one committed; gaps are fine, only reuse is not);
//! - followers lease blocks over the control API (`/sql/ts`), resolving
//!   the leader through the `sql_nodes` registry (leader raft addr ->
//!   http bind) refreshed from the FSM kv dump every ~3s;
//! - `alloc`/`alloc_n` NEVER block on raft or HTTP: a background
//!   refiller keeps blocks stocked. When the local block is exhausted
//!   before a refill lands, the node serves a LOCALLY-bumped range
//!   above `last_cursor + TS_FALLBACK_GAP` (and `global_hi`), marks
//!   itself degraded and keeps retrying; the next successful fetch
//!   pushes the cursor above its floor (`floor = global_hi + 1`),
//!   re-anchoring the global sequence above every fallback grant.
//!
//! `now()` is the node's LOCAL knowledge (`global_hi`): it may lag
//! cluster-wide grants by up to one block + one refresh, which is safe
//! for snapshot reads (an older read timestamp still observes a
//! consistent committed prefix).

use std::ops::Range;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use crate::rpc_util as join;
use crate::rtypes::RaftLogEntryData;
use crate::state::{self, RaftState};
use crate::topology::Topology;

use super::nodes::{leader_http_addr, NodeBinds};

#[path = "global_tests.rs"]
#[cfg(test)]
mod global_tests;

/// FSM key holding the exclusive end of all raft-authorized blocks (the
/// next grantable timestamp; "cursor-before-serve" writes it ahead of
/// any local carving).
pub const TS_CURSOR_KEY: &str = "sql_ts_cursor";
/// Default block size leased per fetch (bounded so the persisted cursor
/// never runs far ahead of the served timestamps).
pub const TS_BLOCK: u64 = 4096;
/// Headroom the degraded fallback jumps above the last observed cursor:
/// every block granted elsewhere is a sub-range below the cursor, so a
/// fallback starting `GAP` above it cannot collide until the cluster
/// has allocated through the gap -- at a pathological 1M ts/s that is
/// 4+ seconds, versus a 200ms refill retry that re-anchors the cursor
/// above the degraded node's floor long before.
pub const TS_FALLBACK_GAP: u64 = 4 << 20;
/// Upper bound on one remote lease (`/sql/ts?n=`); bigger `alloc_n`s
/// are served by the requester's own (unbounded) local fallback.
pub const MAX_REMOTE_BLOCK: u64 = 1 << 20;

/// Strict-reserve failure text (surfaces as SQL 1213, retryable): the
/// ts authority could not be reached to lease a block above the write
/// frontier, and a distributed commit must not stamp GAP-fallback
/// versions (no cursor ride can ever cover them).
pub const TS_AUTHORITY_UNREACHABLE: &str = "sql ts: ts authority unreachable, no block above the write frontier (distributed commits fail fast; retry)";

/// Refill cadence; also how fast a degraded node recovers its floor.
const REFILL_INTERVAL: Duration = Duration::from_millis(200);
/// Fetch the next block once the current one is half drained.
const REFILL_LOW_WATER: u64 = TS_BLOCK / 2;

/// Narrow, cloneable dependencies injected into [`ClusterTs`] (never
/// the whole `Shared` -- that would create Arc cycles with
/// `Shared.sql_ts`).
#[derive(Clone)]
pub struct ClusterTsDeps {
    pub raft: Arc<RwLock<RaftState>>,
    pub topo: Arc<RwLock<Topology>>,
    pub binds: NodeBinds,
    pub token: String,
}

/// Mutex-guarded allocation state; no await ever holds this lock (raft
/// applies and HTTP fetches run outside, under `fetch_mux`).
#[derive(Default)]
pub struct TsState {
    /// Locally servable block `[block_lo, block_hi)` (empty when equal).
    pub block_lo: u64,
    pub block_hi: u64,
    /// Highest timestamp this node knows has been granted (carved,
    /// fetched or observed); `now()` returns this (or the frontier
    /// below, when the cursor moved further).
    pub global_hi: u64,
    /// Highest timestamp this node knows was COMMITTED elsewhere
    /// (`advance_to` on 2PC decide, local-counter mirrors). Unlike
    /// `global_hi` this never includes this node's own reserved-but-
    /// unused block tail, so it is the exact floor a new grant must
    /// clear to stay above versions the node already read.
    pub observed_floor: u64,
    /// Last raft cursor observed (exclusive end of every block
    /// authorized so far); the fallback jumps above `cursor + GAP`,
    /// and `now()` rides `cursor - 1` so the read point tracks the
    /// cluster's assigned-time frontier even when this node's own
    /// block lease lags it.
    pub last_cursor: u64,
    /// True while allocations come from the locally-bumped fallback.
    pub degraded: bool,
}

pub struct ClusterTs {
    deps: ClusterTsDeps,
    state: Mutex<TsState>,
    /// Serializes block fetches (refiller vs `/sql/ts` handler): two
    /// concurrent fetches would compute the same `lo` from the cursor.
    fetch_mux: tokio::sync::Mutex<()>,
}

// ---- pure helpers (unit-tested in global_tests.rs) ----

pub fn remaining(st: &TsState) -> u64 {
    st.block_hi.saturating_sub(st.block_lo)
}

/// Carve `n` consecutive timestamps from the local block; `None` when
/// the block is exhausted, or when the remainder went STALE.
pub fn carve(st: &mut TsState, n: u64) -> Option<Range<u64>> {
    if n == 0 {
        return Some(st.block_lo..st.block_lo);
    }
    // Stale-tail guard: when this node OBSERVED commits at or above its
    // reserved tail (2PC participant applying a commit decided elsewhere,
    // via `observe_floor`), the tail's grants sit below commits the node
    // itself already read. Stamping them would bury the write under the
    // versions it replaces (newest-ts-wins) and silently lose it.
    // Discard the poisoned remainder; `alloc_n` falls back above
    // `global_hi` (>= observed floor) once, and the refiller re-anchors
    // the cursor with `floor = global_hi + 1`.
    if st.block_lo <= st.observed_floor {
        st.block_lo = st.block_hi;
        return None;
    }
    if remaining(st) < n {
        return None;
    }
    let r = st.block_lo..st.block_lo + n;
    st.block_lo = r.end;
    st.global_hi = st.global_hi.max(r.end - 1);
    Some(r)
}

/// Like [`carve`] but only when the WHOLE local block sits at or above
/// `floor` (the requester already granted everything below it).
pub fn carve_above_floor(st: &mut TsState, n: u64, floor: u64) -> Option<Range<u64>> {
    (st.block_lo >= floor).then(|| carve(st, n)).flatten()
}

/// Would the reserved tail serve an imminent alloc of `want` stamps
/// above `floor` -- the same availability [`carve_above_floor`] grants?
/// Pure read (consumes nothing); the strict reserve verdict uses it.
pub fn tail_covers(st: &TsState, floor: u64, want: u64) -> bool {
    st.block_lo >= floor && remaining(st) >= want
}

/// Degraded fallback: a locally-bumped range above every grant this node
/// knows of. Correct (monotonic, never reused locally, disjoint from
/// all cursor-authorized blocks for at least `TS_FALLBACK_GAP`);
/// recovered by the next fetch honoring `floor = global_hi + 1`.
pub fn fallback_range(st: &mut TsState, n: u64) -> Range<u64> {
    let lo = st.global_hi.max(st.last_cursor + TS_FALLBACK_GAP) + 1;
    let r = lo..lo + n;
    st.global_hi = st.global_hi.max(r.end.saturating_sub(1));
    st.degraded = true;
    r
}

/// Adopt a fetched block; rejected (false) unless it sits strictly above
/// everything already granted (`lo > global_hi`) -- a misbehaving or
/// stale leader must never walk the sequence backwards.
pub fn install_block(st: &mut TsState, lo: u64, hi: u64) -> bool {
    if hi <= lo || lo <= st.global_hi {
        return false;
    }
    st.block_lo = lo;
    st.block_hi = hi;
    st.global_hi = st.global_hi.max(hi - 1);
    st.last_cursor = st.last_cursor.max(hi);
    true
}

/// First `lo` of a new block: never 0 (the oracle's local sequence
/// starts at 1), never below the raft cursor (crash-safety) and never
/// below the requester's floor (degraded recovery).
pub fn next_block_lo(cursor: u64, floor: u64) -> u64 {
    cursor.max(floor).max(1)
}

/// Parse a `/sql/ts` body ("lo hi") into a non-empty block.
pub fn parse_ts_block(body: &str) -> Option<(u64, u64)> {
    let mut it = body.split_whitespace();
    let lo = it.next()?.parse::<u64>().ok()?;
    let hi = it.next()?.parse::<u64>().ok()?;
    (hi > lo).then_some((lo, hi))
}

impl ClusterTs {
    pub fn new(deps: ClusterTsDeps) -> ClusterTs {
        ClusterTs {
            deps,
            state: Mutex::new(TsState::default()),
            fetch_mux: tokio::sync::Mutex::new(()),
        }
    }

    /// Narrow dependency view (registration loop and callers re-use it).
    pub fn deps(&self) -> &ClusterTsDeps {
        &self.deps
    }

    /// Cluster mode is only active once `cluster init` made the topology
    /// ready; otherwise the oracle keeps its exact local-atomic
    /// behavior (and mirrors local grants into `global_hi` so the later
    /// switch can never reuse a pre-cluster timestamp).
    pub fn active(&self) -> bool {
        self.deps.topo.read().unwrap_or_else(std::sync::PoisonError::into_inner).cluster_ready
    }

    /// Allocate `n` timestamps; sync, never blocks on raft/HTTP.
    pub fn alloc_n(&self, n: u64) -> Range<u64> {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match carve(&mut st, n) {
            Some(r) => r,
            None => {
                if !st.degraded {
                    eprintln!(
                        "sql ts: no block left (above {}, gap {}), degraded until refill",
                        st.global_hi, TS_FALLBACK_GAP
                    );
                }
                fallback_range(&mut st, n)
            }
        }
    }

    /// Allocate `n` timestamps for a statement whose read point is
    /// `floor`. The reserved tail serves while it is fresh (carve's
    /// observed-commit guard); when it is poisoned or exhausted the
    /// range is carved from the locally-bumped fallback, which always
    /// lands above both the observed commits and `floor` (a
    /// snapshot-isolated write must stamp versions newer than everything
    /// it read). The next fetch re-anchors the cursor above the bump.
    pub fn alloc_above(&self, n: u64, floor: u64) -> Range<u64> {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(r) = carve_above_floor(&mut st, n, floor.saturating_add(1)) {
            return r;
        }
        st.block_lo = st.block_hi;
        st.global_hi = st.global_hi.max(floor);
        fallback_range(&mut st, n)
    }

    /// Local knowledge of the newest granted timestamp (`global_hi`).
    pub fn now(&self) -> u64 {
        let st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.global_hi.max(st.last_cursor.saturating_sub(1))
    }

    /// Fold the raft-replicated `sql_ts_cursor` into the local view. The
    /// cursor is the exclusive end of every block the cluster has
    /// authorized, so `cursor - 1` is a strict lower bound on all
    /// assigned timestamps: raising `last_cursor` lifts the `now()`
    /// read point to the cluster frontier even while this node's own
    /// block lease (and hence `global_hi`) lags behind it.
    pub fn note_cursor(&self, cursor: u64) {
        if cursor == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.last_cursor = st.last_cursor.max(cursor);
    }

    /// Fold an externally granted high-water mark into `global_hi` and
    /// past the local reserve (`observed_floor`): a commit decided
    /// elsewhere (or a pre-cluster local grant) must both lift the read
    /// point AND poison any reserved tail sitting below it, so later
    /// allocations can never stamp versions under what this node read.
    pub fn observe_floor(&self, hi: u64) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.global_hi = st.global_hi.max(hi);
        st.observed_floor = st.observed_floor.max(hi);
    }

    /// True once a fetched block has room (tests + refill polls).
    pub fn has_block(&self) -> bool {
        remaining(&self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)) > 0
    }

    pub fn degraded(&self) -> bool {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).degraded
    }

    /// Fold the raft-replicated `sql_ts_cursor` (exclusive end of every
    /// block the cluster authorized) into `last_cursor`: `cursor - 1`
    /// bounds all assigned timestamps, so `now()` can ride the cluster
    /// frontier even while this node's own block lease (and thus
    /// `global_hi`) lags behind it. Cheap: one FSM-mirror read, no RPC.
    pub fn sync_cursor_frontier(&self) {
        if !self.active() {
            return;
        }
        // try_read, never blocking: this runs on runtime workers (per
        // write statement and every refill tick), and blocking here on
        // a DDL's raft write-guard window could freeze the tokio
        // driver. The fold is best-effort; the next tick or statement
        // retries.
        let Ok(r) = self.deps.raft.try_read() else {
            return;
        };
        let cursor = state::raft_get(&r, TS_CURSOR_KEY)
            .parse::<u64>()
            .unwrap_or(0);
        drop(r);
        if cursor > 0 {
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.last_cursor = st.last_cursor.max(cursor);
        }
    }

    /// One refill round: fetch a fresh block when the local one is low.
    pub async fn refill_once(&self) -> Result<(), String> {
        if !self.active() {
            return Ok(());
        }
        self.sync_cursor_frontier();
        let (need, floor) = {
            let st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (remaining(&st) < REFILL_LOW_WATER, st.global_hi + 1)
        };
        if !need {
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.degraded && remaining(&st) >= REFILL_LOW_WATER {
                st.degraded = false;
            }
            return Ok(());
        }
        let (lo, hi) = self.fetch_serialized(TS_BLOCK, floor).await?;
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !install_block(&mut st, lo, hi) {
            return Err(format!(
                "rejected block {lo}..{hi} at global_hi {}",
                st.global_hi
            ));
        }
        if st.degraded {
            st.degraded = false;
            eprintln!("sql ts: cluster blocks recovered, serving [{lo},{hi})");
        }
        Ok(())
    }

    /// Make the locally reserved tail serve the caller's imminent alloc
    /// of `want` timestamps above `floor` (the write's read frontier). A
    /// tail granted BEFORE the cluster cursor moved past it would stamp
    /// versions older than commits the txn just read -- newest-ts-wins
    /// buries such a write silently, and the conflict veto cannot catch
    /// it (the row's newest ts compares below the read point). A tail
    /// SHORTER than `want` is just as fatal: the alloc cannot be served
    /// mid-refill-tick (allocs never fetch) and would degrade to the
    /// GAP fallback, whose stamps no cursor ride can ever cover. So:
    /// fold in the live cursor, drop a stale or short tail, lease
    /// `want.max(TS_BLOCK)` above the frontier. With `strict` (the
    /// write set has a remote slot owner: the commit runs as 2PC) an
    /// unreachable authority fails with [`TS_AUTHORITY_UNREACHABLE`]
    /// instead -- a distributed commit must never stamp fallback
    /// versions. Lenient callers (purely local writes) keep the frozen
    /// degraded semantics: a same-node refill re-anchors them.
    pub async fn reserve_write_frontier(
        &self,
        floor: u64,
        want: u64,
        strict: bool,
    ) -> Result<(), String> {
        if !self.active() {
            return Ok(()); // local mode: nothing degrades, nothing to veto
        }
        self.sync_cursor_frontier();
        let (min_ts, fetch_floor) = {
            let st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let min_ts = floor
                .saturating_add(1)
                .max(st.observed_floor.saturating_add(1));
            let fetch_floor = min_ts.max(st.global_hi.saturating_add(1));
            (min_ts, fetch_floor)
        };
        if !tail_covers(&self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner), min_ts, want) {
            // Discard the stale or short tail (block_lo == block_hi
            // empties it); the fetch below re-leases above the frontier.
            {
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !tail_covers(&st, min_ts, want) {
                    st.block_lo = st.block_hi;
                }
            }
            if let Ok((lo, hi)) = self.fetch_serialized(want.max(TS_BLOCK), fetch_floor).await {
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if install_block(&mut st, lo, hi) {
                    st.degraded = false;
                }
            }
        }
        if strict && !tail_covers(&self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner), min_ts, want) {
            return Err(TS_AUTHORITY_UNREACHABLE.to_string());
        }
        Ok(())
    }

    /// Lease `n` timestamps for a REMOTE follower (`/sql/ts`): carve
    /// from the local block when it fits above `floor`, else fetch
    /// (raft cursor write) first. Same carve logic everywhere.
    pub async fn carve_remote(&self, n: u64, floor: u64) -> Result<Range<u64>, String> {
        // Never serve or fetch below commits THIS leader already observed:
        // the requester's floor only covers its own (possibly older) view.
        let floor = floor.max(self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).observed_floor + 1);
        let fits = {
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner); // dropped at block end
            carve_above_floor(&mut st, n, floor)
        };
        if let Some(r) = fits {
            return Ok(r);
        }
        let (lo, hi) = self.fetch_serialized(n.max(TS_BLOCK), floor).await?;
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !install_block(&mut st, lo, hi) {
            return Err(format!(
                "rejected block {lo}..{hi} at global_hi {}",
                st.global_hi
            ));
        }
        st.degraded = false;
        carve(&mut st, n).ok_or_else(|| "fresh block smaller than n".to_string())
    }

    /// One fetch under `fetch_mux` (refiller and `/sql/ts` share it so
    /// two fetches can never compute the same `lo` from one cursor).
    /// The leadership snapshot is taken BEFORE the mux: blocking on the
    /// raft read lock while holding the mux inverts the lock order
    /// against any raft write guard that ends up waiting on a ts
    /// fetch, a proven leader-wide deadlock.
    async fn fetch_serialized(&self, want: u64, floor: u64) -> Result<(u64, u64), String> {
        let _fetch = self.fetch_mux.lock().await;
        let is_leader = self.deps.raft.read().unwrap_or_else(std::sync::PoisonError::into_inner).is_leader;
        if is_leader {
            leader_fetch(&self.deps, want, floor).await
        } else {
            follower_fetch(&self.deps, want, floor).await
        }
    }
}

/// Leader block fetch. `sql_ts_cursor` is persisted via the standard
/// apply path BEFORE the range is returned; the stub path (no apply
/// channel) makes this unit-testable with a plain `RaftState`.
pub async fn leader_fetch(
    deps: &ClusterTsDeps,
    want: u64,
    floor: u64,
) -> Result<(u64, u64), String> {
    let cursor = {
        let r = deps.raft.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        state::raft_get(&r, TS_CURSOR_KEY)
            .parse::<u64>()
            .unwrap_or(0)
    };
    let lo = next_block_lo(cursor, floor);
    let size = want.clamp(TS_BLOCK, MAX_REMOTE_BLOCK.max(TS_BLOCK));
    let end = lo
        .checked_add(size)
        .ok_or_else(|| "sql ts: cursor overflow".to_string())?;
    let entry = RaftLogEntryData {
        key: TS_CURSOR_KEY.to_string(),
        value: end.to_string(),
    };
    let ticket = {
        let mut r = deps.raft.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        state::raft_apply_start(&mut r, &entry)?
    };
    state::raft_apply_await(ticket).await?;
    Ok((lo, end))
}

/// Follower block fetch over the control API. The leader's http bind is
/// resolved from the `sql_nodes` registry via `RaftState.leader_addr`.
pub async fn follower_fetch(
    deps: &ClusterTsDeps,
    want: u64,
    floor: u64,
) -> Result<(u64, u64), String> {
    let http = leader_http_addr(&deps.raft).ok_or("leader http addr unknown (sql_nodes)")?;
    let url = format!(
        "http://{http}/sql/ts?n={want}&floor={floor}&raft-token={}",
        join::percent_encode(&deps.token)
    );
    let (status, body) = join::http_get_status(&url).await?;
    if status != 200 {
        return Err(format!("leader /sql/ts status {status}: {body}"));
    }
    parse_ts_block(&body).ok_or_else(|| format!("bad /sql/ts body: {body}"))
}

/// `/sql/ts?n=&floor=&raft-token=` route: leader-only carve (the same
/// logic the leader's own allocations use), auth via the raft token like
/// every control-API route. Served only when a cluster core is installed.
pub async fn route_sql_ts(
    ts: Option<&Arc<ClusterTs>>,
    token: &str,
    params: &[(String, String)],
) -> (&'static str, String) {
    let Some(ts) = ts else {
        return ("404 Not Found", "404 page not found\n".to_string());
    };
    if !crate::utils::ct_eq(
        crate::rpc_util::first_param(params, "raft-token").as_bytes(),
        token.as_bytes(),
    ) {
        return ("401 Unauthorized", "unauthorized\n".to_string());
    }
    if !ts.deps.raft.read().unwrap_or_else(std::sync::PoisonError::into_inner).is_leader {
        return ("404 Not Found", "not leader\n".to_string());
    }
    let n = param_u64(params, "n")
        .unwrap_or(1)
        .clamp(1, MAX_REMOTE_BLOCK);
    let floor = param_u64(params, "floor").unwrap_or(0);
    match ts.carve_remote(n, floor).await {
        Ok(r) => ("200 OK", format!("{} {}\n", r.start, r.end)),
        Err(e) => ("200 OK", format!("internal error: {e}\n")),
    }
}

fn param_u64(params: &[(String, String)], key: &str) -> Option<u64> {
    crate::rpc_util::first_param(params, key)
        .parse::<u64>()
        .ok()
}

/// Background refiller: keeps a healthy block stocked; logs each failure
/// EPISODE once until the next recovery.
pub fn spawn_refill(ts: Arc<ClusterTs>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(REFILL_INTERVAL);
        ticker.tick().await; // consume the immediate first tick
        let mut logged = false;
        loop {
            ticker.tick().await;
            match ts.refill_once().await {
                Ok(()) => logged = false,
                Err(e) => {
                    if !logged {
                        eprintln!("sql ts: block refill failed: {e} (degraded fallback active)");
                        logged = true;
                    }
                }
            }
        }
    });
}
