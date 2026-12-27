//! Process bootstrap helpers extracted from `main.rs` so each module stays
//! within the line budget and exposes clean, pure-functional entry points for
//! store opening, floor recovery, Raft sync loops, and protocol fronts.

pub mod fronts;
#[cfg(feature = "backend-orkv")]
pub mod orkv_cluster_run;
pub mod shutdown;

use std::sync::Arc;
#[cfg(feature = "legacy-raft")]
use std::sync::RwLock;
#[cfg(feature = "legacy-raft")]
use std::time::Duration;

#[cfg(feature = "legacy-raft")]
use rdb::rcache::RdbRaft;
#[cfg(feature = "legacy-raft")]
use rdb::rpc_util::KvMap;
use rdb::{ds, sql, state, store};
#[cfg(feature = "legacy-raft")]
use rdb::{monitor, topology};

#[cfg(feature = "legacy-raft")]
pub const TOPOLOGY_KEY: &str = "cluster_slots_stable_instances";

/// Open the store for one listener (Go `newDB`: `filepath.Join(path, bind)`).
#[cfg(feature = "legacy-raft")]
pub fn open_store(store_path: &str, bind: &str) -> Result<store::Store, String> {
    open_store_with_backend(store_path, bind, store::default_backend_name())
}

pub fn open_store_with_backend(
    store_path: &str,
    bind: &str,
    backend: &str,
) -> Result<store::Store, String> {
    let path = store::data_path(store_path, bind);
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("non-UTF8 store path: {}", path.display()))?;
    store::open_named_backend(path_str, backend)
}

/// Replay the persisted SQL timestamp floor into `shared.sql_ts`, falling back
/// to a one-shot keyspace scan on legacy pre-floor stores and stamping the key.
pub fn recover_sql_floor(shared: &state::Shared) {
    let key_floor = sql::tx::floor::recover(&shared.store);
    let floor = if key_floor > 0 {
        key_floor
    } else {
        sql::tx::floor::scan_max_ts(&shared.store)
    };
    if key_floor == 0 && floor > 0 {
        let mut batch = rdb::store::WriteBatch::default();
        sql::tx::floor::stamp(&mut batch, floor);
        if let Err(e) = store::ops::batch_write(&shared.store, batch) {
            eprintln!("sql ts: boot floor stamp after scan failed: {e}");
        }
        eprintln!("sql ts: boot floor scan recovered {floor}");
    }
    shared.sql_ts.advance_to(floor);
}

/// Spawn all periodic data-plane background sweeps (expire, Lite, SQL/columnar GC).
pub fn spawn_background_sweeps(shared: &Arc<state::Shared>) {
    ds::expire::spawn_active_expire(Arc::clone(shared));
    rdb::lite::spawn_background(Arc::clone(shared));
    rdb::lite::redeliver_loop::spawn_redelivery_sweep(Arc::clone(shared));
    rdb::lite::delay::spawn_delay_sweep(Arc::clone(shared));
    rdb::lite::consumer_gc::spawn_consumer_gc(Arc::clone(shared));
    sql::storage::gc::spawn_gc(Arc::clone(shared));
    sql::columnar::gc::spawn_columnar_gc(Arc::clone(shared));
}

/// Go 3s ticker: resync the routing tables from the live raft FSM.
#[cfg(feature = "legacy-raft")]
pub fn spawn_topology_sync(topo: Arc<RwLock<topology::Topology>>, kv: KvMap) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(3));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let (val, owners) = {
                let map = kv.read().unwrap_or_else(std::sync::PoisonError::into_inner);
                (
                    map.get(TOPOLOGY_KEY).cloned().unwrap_or_default(),
                    map.get(topology::OWNER_MAP_KEY)
                        .cloned()
                        .unwrap_or_default(),
                )
            };
            *topo
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                topology::refresh_with_owners(&val, &owners);
        }
        #[allow(unreachable_code)]
        {
            eprintln!("[task-exit] topology_sync");
        }
    });
}

/// Mirror openraft metrics into RaftState (polling at most every 500ms).
#[cfg(feature = "legacy-raft")]
pub fn spawn_metrics_sync(
    raft_state: Arc<RwLock<state::RaftState>>,
    raft: Arc<RdbRaft>,
    self_addr: String,
) {
    let debug_repl = std::env::var("RDB_DEBUG_REPL").is_ok();
    tokio::spawn(async move {
        let mut rx = raft.metrics();
        loop {
            let m = rx.borrow_and_update().clone();
            if let Ok(mut guard) = raft_state.try_write() {
                state::sync_from_metrics(&mut guard, &m, &self_addr);
            }
            if debug_repl {
                eprintln!(
                    "[repl-debug] state={:?} term={} last_log={:?} applied={:?} leader={:?} repl={:?}",
                    m.state,
                    m.current_term,
                    m.last_log_index,
                    m.last_applied,
                    m.current_leader,
                    m.replication
                );
            }
            let changed = tokio::time::timeout(Duration::from_millis(500), rx.changed()).await;
            if matches!(changed, Ok(Err(_))) {
                eprintln!("[task-exit] metrics_sync (metrics channel closed)");
                break;
            }
        }
        eprintln!("[task-exit] metrics_sync (loop end)");
    });
}

/// Go 5s ticker: export the raft state as the `raft_stats` gauge.
#[cfg(feature = "legacy-raft")]
pub fn spawn_raft_stats(raft: Arc<RwLock<state::RaftState>>, collector: Arc<monitor::Collector>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let label = raft.read().unwrap_or_else(std::sync::PoisonError::into_inner).state_label.clone();
            monitor::refresh_state_gauge(&collector, &label);
        }
        #[allow(unreachable_code)]
        {
            eprintln!("[task-exit] raft_stats");
        }
    });
}
