//! Command registry and dispatch (Go: internal/command/command.go).
//!
//! Handlers are free functions over `Ctx`; responses are appended to `out`
//! as RESP frames via `crate::resp::codec` helpers. Handlers never touch the
//! socket directly; `quit` asks for connection close via `close_conn`.

pub mod bitops;
pub mod client_cmd;
pub mod cluster;
pub mod cluster_slot;
pub mod cmd_meta;
pub mod dispatch_meta;
pub mod flushdb;
pub mod hash_cmd;
pub mod hash_incr;
pub mod hash_scan;
pub mod hll;
pub mod json_arr;
pub mod json_cmd;
pub mod json_obj;
pub mod json_path;
pub mod json_str;
pub mod keys;
pub mod keys_core;
pub mod keys_scan;
pub mod keyspace_role;
pub mod list_block;
pub mod list_cmd;
pub mod list_move;
pub mod list_mpop;
pub mod list_ops;
pub mod list_rewrite;
pub mod migrate;
pub mod raft_cmd;
pub mod readonly;
pub mod server_cmd;
pub mod set_cmd;
pub mod set_scan;
pub mod setops_cmd;
pub mod string;
pub mod string_incr;
pub mod string_opts;
pub mod string_rw;
pub mod tx_cmd;
pub mod vectorset_attr;
pub mod vectorset_cmd;
pub mod vectorset_sim;
pub mod zset_block;
pub mod zset_cmd;
pub mod zset_pop;
pub mod zset_range;
pub mod zset_read;
pub mod zset_remops;
pub mod zset_scan;
pub mod zset_util;
pub mod zsetops_cmd;

use std::panic::AssertUnwindSafe;

use futures::FutureExt;

use crate::hash;
use crate::resp::codec;
use crate::router;
use crate::state;
use crate::tx::session::ConnState;

/// Per-command execution context (Go rtypes.CommandContext).
pub struct Ctx<'a> {
    pub shared: &'a state::Shared,
    /// "<decimal-slot>/" prefix computed from the (hash-tagged) first key;
    /// empty for whitelist commands.
    pub prefix_key: Vec<u8>,
    /// argv minus the command name.
    pub args: Vec<Vec<u8>>,
    /// RESP response buffer.
    pub out: &'a mut Vec<u8>,
    /// Set by `quit`; the connection layer closes after flushing.
    pub close_conn: bool,
    /// Connection transaction state (MULTI queue / WATCHes); handlers of
    /// the transaction control commands mutate it, everything else only
    /// reads it.
    pub conn: &'a mut ConnState,
    /// Whether the command performed a write; the connection layer uses
    /// this to implicitly UNWATCH after writes outside MULTI.
    pub wrote: bool,
}

impl<'a> Ctx<'a> {
    /// Commit a write batch through the async fsync path. All command
    /// handlers write through this method (never `ops::batch_write_async`
    /// directly) so the write is visible to the implicit-UNWATCH rule and,
    /// during EXEC replays, is covered by the transaction's latches.
    pub async fn commit(&mut self, batch: crate::store::WriteBatch) -> Result<(), String> {
        self.wrote = true;
        crate::resp::write_group_commit::commit_resp_batch(
            std::sync::Arc::clone(&self.shared.store),
            batch,
        )
        .await
    }

    /// 2-stage ELR commit releasing `guard` immediately after WAL+MemTable Stage A (`19-3`).
    pub async fn commit_releasing<G>(
        &mut self,
        batch: crate::store::WriteBatch,
        guard: G,
    ) -> Result<(), String> {
        self.wrote = true;
        crate::resp::write_group_commit::commit_resp_batch_elr(
            std::sync::Arc::clone(&self.shared.store),
            batch,
            guard,
        )
        .await
    }
}

/// Boxed handler future: handlers are async because write commands await
/// off-worker fsyncs (see `store::set_async` and friends).
pub type HandlerFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
// `Ctx<'_>` (not `Ctx<'a>`) keeps the ctx's internal lifetime decoupled from
// the future's borrow: `&'a mut Ctx<'a>` is invariant and would expire the
// ctx for the post-await panic reply in `resp::conn`.
pub type Handler = for<'a> fn(&'a mut Ctx<'_>) -> HandlerFuture<'a>;

pub use dispatch_meta::lookup;

/// Redirect line for one routed command, or `None` when this node serves it.
///
/// Redis cluster semantics, in order:
/// 1. Slot in this node's IMPORTING table: only an ASKING connection is
///    served; anyone else is redirected `MOVED` back to the source node.
/// 2. Normal ownership routing: the raft `slot_owner_map` first, then the
///    equal-split band. Foreign slots redirect `MOVED`.
/// 3. Slot in this node's MIGRATING table and the key absent locally: the
///    data already moved (or never existed) -> `ASK` to the destination.
pub(crate) fn redirect_line(
    shared: &state::Shared,
    slot: u16,
    key: &[u8],
    asking: bool,
) -> Option<String> {
    // 1. IMPORTING gate (before ownership routing: the importing node may
    // not own the slot in any routing table yet).
    // These routing locks are read on EVERY cross-node command, OUTSIDE the
    // handler panic net: a poisoned lock (a control-plane writer panicked
    // while holding it) must not cascade-panic the connection task, and the
    // guarded data is still structurally valid -- so recover, never unwrap.
    let importing = shared
        .importing
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(src) = importing.get(&slot) {
        if !asking {
            return Some(router::moved_error_line(slot, src));
        }
        return None;
    }
    drop(importing);
    // 2. ownership routing with per-slot overrides.
    let decision = {
        let topo = shared
            .topology
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        router::route_with_owners(
            slot,
            &topo.stable_addrs,
            topo.per_node_slots,
            &shared.conf.bind,
            &topo.owner_map,
        )
    };
    if let router::RouteDecision::Moved { slot, addr } = decision {
        return Some(router::moved_error_line(slot, &addr));
    }
    // 3. MIGRATING source: missing key -> ASK to the destination.
    let migrating = shared
        .migrating
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(dst) = migrating.get(&slot) {
        if !key_present(shared, slot, key) {
            return Some(format!("ASK {} {}", slot, dst));
        }
    }
    None
}

/// Does `key` (of `slot`) exist on this node? Best-effort read through the
/// standard resolver (lazy-expire purges detached, as on all read paths).
fn key_present(shared: &state::Shared, slot: u16, key: &[u8]) -> bool {
    let prefix = crate::store::rocksdb::slot_prefix(slot);
    crate::command::keys_core::resolve_arc(&shared.store, &prefix, key, crate::ds::expire::now_ms())
        .is_present()
}

fn arity_error(out: &mut Vec<u8>, cmd: &str) {
    codec::append_error(
        out,
        &format!("ERR wrong number of arguments for '{cmd}' command"),
    );
}

fn observe(shared: &state::Shared, cmd: &str, is_moved: bool, start: std::time::Instant) {
    crate::monitor::observe_latency(
        &shared.monitor,
        state::mode_label(shared.mode),
        cmd,
        is_moved,
        start.elapsed().as_millis() as f64,
    );
}

/// Execute one parsed command post-auth: lookup, slot routing, handler
/// under the panic net, latency metrics (Go `server.go` dispatch pipeline;
/// hoisted here so EXEC replays run the exact same path).
///
/// Returns whether the command performed a write (`Ctx::wrote`) -- the
/// connection layer unwatches on writes outside MULTI.
pub(crate) async fn dispatch(
    shared: &state::Shared,
    mut argv: Vec<Vec<u8>>,
    conn: &mut ConnState,
    out: &mut Vec<u8>,
    close: &mut bool,
) -> bool {
    let raw0 = String::from_utf8_lossy(&argv[0]);
    let first = raw0.to_lowercase();
    let start = std::time::Instant::now();

    let handler = match lookup(&first) {
        Some(h) => h,
        // Go: `ERR unknown command '<original case>'`; no latency observed.
        None => {
            codec::append_error(out, &format!("ERR unknown command '{raw0}'"));
            return false;
        }
    };

    // Backup listener: read-only gate (Redis replica semantics). Runs
    // after lookup so unknown commands keep their specific error, and
    // covers EXEC replays too (they re-enter dispatch). Go's BackupServer
    // had no such gate.
    if shared.mode == state::Mode::Backup && !readonly::allowed(&first) {
        codec::append_error(out, readonly::ERROR);
        observe(shared, &first, false, start);
        return false;
    }

    // Slot routing for non-whitelisted commands.
    let mut prefix_key: Vec<u8> = Vec::new();
    if !router::is_whitelisted(&first) {
        // BREAKING (approved): Go indexed cmd.Args[1] unconditionally, so a
        // lone command name surfaced as a fabricated runtime-panic reply;
        // use the Redis-standard arity error instead. No latency sample on
        // this error path (Go observes only after the handler returns).
        // The routing key sits at argv[1] except for token-led commands
        // (LMPOP/SINTERCARD count, BITOP operation): router owns the index.
        let key_idx = router::routing_key_index(&first);
        if argv.len() < key_idx + 1 {
            arity_error(out, &first);
            return false;
        }
        if shared.conf.keyspace_layout.is_ordered_native() {
            prefix_key = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX.to_vec();
            conn.asking = false;
            if !readonly::allowed(&first) {
                let cp = state::cluster_runtime(shared);
                if !crate::cluster_port::is_standalone(&cp) {
                    match crate::cluster_port::check_write_fence(&cp, &argv[key_idx], None) {
                        crate::cluster_port::WriteFenceResult::Allowed { .. } => {}
                        crate::cluster_port::WriteFenceResult::NotLeader {
                            leader_hint, ..
                        }
                        | crate::cluster_port::WriteFenceResult::StaleEpoch {
                            leader_hint, ..
                        } => {
                            let hint = leader_hint.unwrap_or_default();
                            codec::append_error(
                                out,
                                &format!("READONLY not leader (leader={hint})"),
                            );
                            observe(shared, &first, false, start);
                            return false;
                        }
                    }
                }
            }
        } else {
            let tag = hash::hash_tag(&argv[key_idx]);
            let (slot, prefix) = hash::slot_with_prefix(tag);
            prefix_key = prefix;
            let asking = conn.asking;
            conn.asking = false; // single-shot: consumed by this routed command
                                 // The routing read runs BEFORE the handler panic net below but can
                                 // panic in principle too (the MIGRATING check does a best-effort
                                 // store read): catch it and reply exactly like a panicked handler,
                                 // closing the connection after the flush.
            let line = match std::panic::catch_unwind(AssertUnwindSafe(|| {
                redirect_line(shared, slot, &argv[key_idx], asking)
            })) {
                Ok(line) => line,
                Err(payload) => {
                    codec::append_error(out, &format!("fatal error: {}", panic_payload(&payload)));
                    *close = true;
                    return false;
                }
            };
            if let Some(line) = line {
                codec::append_error(out, &line);
                observe(shared, &first, true, start);
                return false;
            }
        }
    }

    // Run the handler behind Go's `defer recover()` safety net.
    let mut ctx = Ctx {
        shared,
        prefix_key,
        args: argv.split_off(1),
        out,
        close_conn: false,
        conn,
        wrote: false,
    };
    let panicked = {
        AssertUnwindSafe(handler(&mut ctx))
            .catch_unwind()
            .await
            .err()
    };
    match panicked {
        Some(payload) => {
            codec::append_error(
                ctx.out,
                &format!("fatal error: {}", panic_payload(&payload)),
            );
            // Reply text is unchanged, but the connection now closes after
            // the flush: a panicked handler may have desynced the framing,
            // so keep talking on it is unsafe.
            *close = true;
        }
        // Label order mirrors Go: (mode, lowercase command, was-MOVED). Go
        // observes after `fn(...)` returns; a panicking handler unwinds past
        // it, so no late sample is recorded on this error path.
        None => observe(shared, &first, false, start),
    }

    if ctx.close_conn {
        // Go `quit` writes its replies then closes the connection; the flush
        // happens in the caller before we return.
        *close = true;
    }
    ctx.wrote
}

/// Panic payload -> human text (Go prints `%v` of the recovered value).
/// `pub(crate)`: the connection layer reuses it for its queue-path net.
pub(crate) fn panic_payload(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(n) = payload.downcast_ref::<i32>() {
        n.to_string()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
pub(crate) fn test_ctx<'a>(
    shared: &'a state::Shared,
    prefix_key: Vec<u8>,
    args: Vec<Vec<u8>>,
    out: &'a mut Vec<u8>,
) -> Ctx<'a> {
    // Tests never drive MULTI state; a leaked default is fine (one
    // small struct per call, test-only).
    let leaked: &'a mut ConnState = Box::leak(Box::new(ConnState::default()));
    test_ctx_with_conn(shared, prefix_key, args, out, leaked)
}

/// [`test_ctx`] with explicit per-connection transaction state (the
/// transaction-command tests drive a real session through it).
#[cfg(test)]
pub(crate) fn test_ctx_with_conn<'a>(
    shared: &'a state::Shared,
    prefix_key: Vec<u8>,
    args: Vec<Vec<u8>>,
    out: &'a mut Vec<u8>,
    conn: &'a mut ConnState,
) -> Ctx<'a> {
    Ctx {
        shared,
        prefix_key,
        args,
        out,
        close_conn: false,
        conn,
        wrote: false,
    }
}

#[cfg(test)]
#[path = "hash_tests.rs"]
mod hash_tests;

#[cfg(test)]
#[path = "set_tests.rs"]
mod set_tests;

#[cfg(test)]
#[path = "json_arr_tests.rs"]
mod json_arr_tests;
#[cfg(test)]
#[path = "json_tests.rs"]
mod json_tests;

#[cfg(test)]
#[path = "vectorset_tests.rs"]
mod vectorset_tests;

/// Seed a string through the real SET handler (argv WITHOUT the command
/// name, like `test_ctx` callers). Test-only cross-module helper.
#[cfg(test)]
pub(crate) fn seed_for(shared: &state::Shared, key: &[u8], val: &[u8]) {
    let (_, prefix) = crate::hash::slot_with_prefix(crate::hash::hash_tag(key));
    let mut out = Vec::new();
    let argv = vec![key.to_vec(), val.to_vec()];
    let mut ctx = test_ctx(shared, prefix, argv, &mut out);
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime")
        .block_on(crate::command::string::set(&mut ctx));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::testutil;
    use crate::state::Shared;
    use crate::topology;

    const INSTANCES: &str = "127.0.0.1:32681,127.0.0.1:32683,127.0.0.1:32685";

    fn shared_for(bind: &str) -> (std::sync::MutexGuard<'static, ()>, Shared) {
        let guard = crate::command::string::TEST_STORE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut conf = testutil::test_config();
        conf.bind = bind.to_string();
        (guard, testutil::shared_with(conf))
    }

    /// Seed a string via the real SET handler (correct slot prefix).
    /// `test_ctx` receives argv WITHOUT the command name.
    fn seed(shared: &Shared, key: &[u8], val: &[u8]) {
        seed_for(shared, key, val);
    }

    #[test]
    fn redirect_importing_gate_serves_only_asking() {
        let (_guard, shared) = shared_for("127.0.0.1:32681");
        *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
        shared
            .importing
            .write()
            .unwrap()
            .insert(100, "127.0.0.1:32681".to_string());
        // Non-ASKING: redirected MOVED back to the source.
        assert_eq!(
            redirect_line(&shared, 100, b"k", false),
            Some("MOVED 100 127.0.0.1:32681".to_string())
        );
        // ASKING: served locally even though the band owner is this node
        // and the importing table names it as source.
        assert_eq!(redirect_line(&shared, 100, b"k", true), None);
    }

    #[test]
    fn redirect_owner_map_override_wins_over_band() {
        let (_guard, shared) = shared_for("127.0.0.1:32681");
        *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
        // Band says slot 100 lives here; the raft owner map overrides.
        assert_eq!(redirect_line(&shared, 100, b"k", false), None);
        shared
            .topology
            .write()
            .unwrap()
            .owner_map
            .insert(100, "127.0.0.1:32683".to_string());
        assert_eq!(
            redirect_line(&shared, 100, b"k", false),
            Some("MOVED 100 127.0.0.1:32683".to_string())
        );
    }

    #[test]
    fn redirect_migrating_missing_key_asks_to_destination() {
        let (_guard, shared) = shared_for("127.0.0.1:32681");
        *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
        // `{b}` tags to slot 3300, inside this node's (0-5461) band.
        let (slot, _) = crate::hash::slot_with_prefix(crate::hash::hash_tag(b"{b}here"));
        shared
            .migrating
            .write()
            .unwrap()
            .insert(slot, "127.0.0.1:32683".to_string());
        // Key absent locally -> ASK to the destination.
        assert_eq!(
            redirect_line(&shared, slot, b"gone", false),
            Some(format!("ASK {slot} 127.0.0.1:32683"))
        );
        // Key present locally -> served (still the source owner).
        seed(&shared, b"{b}here", b"1");
        assert_eq!(redirect_line(&shared, slot, b"{b}here", false), None);
    }

    /// Poison a routing lock the way real poisoning happens: a writer
    /// panics while holding the guard. (The catch_unwind prints a noisy
    /// panic backtrace to stderr; that is expected in tests.)
    fn poison<T>(lock: &std::sync::RwLock<T>) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = lock.write().unwrap();
            panic!("poison");
        }));
        assert!(lock.is_poisoned());
    }

    #[test]
    fn redirect_survives_poisoned_routing_locks() {
        let (_guard, shared) = shared_for("127.0.0.1:32681");
        *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
        let (slot, _) = crate::hash::slot_with_prefix(crate::hash::hash_tag(b"{b}here"));
        shared
            .migrating
            .write()
            .unwrap()
            .insert(slot, "127.0.0.1:32683".to_string());
        // Poison all three AFTER the setup writes: redirect_line must read
        // through the poison (the guarded data is still valid), not panic.
        poison(&shared.topology);
        poison(&shared.importing);
        poison(&shared.migrating);
        // Local band (slot 100) still served.
        assert_eq!(redirect_line(&shared, 100, b"k", false), None);
        // Foreign band still MOVED (7000 lives on the second node).
        assert_eq!(
            redirect_line(&shared, 7000, b"k", false),
            Some("MOVED 7000 127.0.0.1:32683".to_string())
        );
        // MIGRATING + absent key still ASK to the destination.
        assert_eq!(
            redirect_line(&shared, slot, b"gone", false),
            Some(format!("ASK {slot} 127.0.0.1:32683"))
        );
    }

    /// Same poison, one level up: dispatch routes (redirect_line) and runs
    /// the GET handler without the poisoned locks cascade-panicking the
    /// task. `bar` tags to slot 5061, inside the local (0-5461) band, so
    /// the absent key resolves to a null bulk, not a MOVED.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // TEST_STORE_LOCK guard must outlive Shared
    async fn dispatch_survives_poisoned_routing_locks() {
        let (_guard, shared) = shared_for("127.0.0.1:32681");
        *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
        poison(&shared.topology);
        poison(&shared.importing);
        poison(&shared.migrating);
        let mut out = Vec::new();
        let mut close = false;
        let wrote = dispatch(
            &shared,
            vec![b"get".to_vec(), b"bar".to_vec()],
            &mut ConnState::default(),
            &mut out,
            &mut close,
        )
        .await;
        assert_eq!(out, b"$-1\r\n");
        assert!(!close);
        assert!(!wrote);
    }

    #[test]
    fn panic_payload_strings_and_ints() {
        fn as_any(b: impl 'static + Send) -> Box<dyn std::any::Any + Send> {
            Box::new(b)
        }
        assert_eq!(panic_payload(&as_any("boom".to_string())), "boom");
        assert_eq!(panic_payload(&as_any("bang")), "bang");
        assert_eq!(panic_payload(&as_any(7_i32)), "7");
        assert_eq!(panic_payload(&as_any(true)), "unknown panic payload");
    }
}
