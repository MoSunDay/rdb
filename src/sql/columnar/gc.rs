//! M5 background orphan/garbage sweep for columnar segments.
//!
//! Source of truth is the store's 0x23 metas, never the in-memory
//! registry. One sweep walks every meta key and classifies it:
//!
//! - undecodable meta or malformed key -> garbage;
//! - meta classified by the table_id parsed from its KEY against the
//!   id-keyed raft truth (the meta's own table_name may be stale:
//!   RENAME never rewrites metas): a LIVE id (in `list_tables_raft`)
//!   is kept, checked FIRST so a legacy rename tombstone that still
//!   reads as dropped cannot wipe a live id; a DROPPED id (in the
//!   `sql_dropped/<id>` side set, or a legacy decimal tombstone) is
//!   garbage -- this covers DROP and TRUNCATE old ids on every node,
//!   since only the leader runs `drop_table_segments` eagerly; any
//!   other id is "unknown, not gone" and kept (pre-side-entry debris,
//!   or the restart window where the FSM view has not loaded and both
//!   the live and dropped sets read empty -- absence proves nothing);
//! - `Prepared` meta referenced by NO in-doubt 2PC marker -> garbage
//!   once its file is missing or older than [`ORPHAN_MIN_AGE`] (a
//!   crash after Prepare, before Decide). A marker-referenced meta
//!   belongs to an undecided txn and is kept regardless of age;
//! - everything else is kept and its file joins the referenced set.
//!
//! Garbage metas go out in one WriteBatch, the registry is resynced
//! (remove garbage, idempotently re-insert every kept Live meta),
//! then the directory is walked: unreferenced `.col`/`.tmp` files
//! older than [`ORPHAN_MIN_AGE`] are unlinked. The age floor keeps
//! files of in-flight commits safe (the rename lands before the meta
//! batch does). Mirrors `storage::gc`: sync sweep on the blocking
//! pool, quiet rounds log nothing.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::store::WriteBatch;

use super::meta::{self, SegmentMeta, SegmentState};
use super::{registry_of, writer, Registry};
use crate::sql::dist::participant;
use crate::sql::storage::catalog;
use crate::sql::storage::codec::KIND_SQL_SEGMENT;
use crate::state::Shared;
use crate::store::{ops, Store};

/// Same cadence as the MVCC watermark GC.
pub const SWEEP_PERIOD: Duration = Duration::from_secs(30);
/// Files younger than this are possibly mid-commit (file rename
/// precedes the meta batch); only older unreferenced files are
/// orphans.
pub const ORPHAN_MIN_AGE: Duration = Duration::from_secs(3600);

/// Serializes columnar registry refreshes in `sweep_core` against eager
/// `drop_table_segments` so a concurrent GC pass cannot re-insert metas of
/// a just-dropped table.
pub(crate) fn registry_sync_mu() -> &'static std::sync::Mutex<()> {
    static MU: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    MU.get_or_init(|| std::sync::Mutex::new(()))
}

/// Outcome of one sweep round.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepStats {
    pub metas_deleted: u64,
    pub files_deleted: u64,
}

/// One synchronous sweep round (runs on the blocking pool).
pub fn sweep(shared: &Shared, orphan_age: Duration) -> Result<SweepStats, String> {
    sweep_core(
        &shared.store,
        &shared.raft,
        &shared.conf,
        &registry_of(shared),
        orphan_age,
    )
}

/// The sweep itself; [`sweep`] is the `Shared`-shaped wrapper that
/// resolves the process-wide registry.
fn sweep_core(
    store: &Store,
    raft: &std::sync::RwLock<crate::state::RaftState>,
    conf: &crate::conf::Config,
    registry: &Registry,
    orphan_age: Duration,
) -> Result<SweepStats, String> {
    let dir = writer::columnar_dir(conf);
    if !dir.exists() {
        return Ok(SweepStats::default());
    }
    let in_doubt: BTreeSet<Vec<u8>> = participant::in_doubt_keys(store).into_iter().collect();
    // Id-keyed truth, built once per round: table ids are monotone,
    // so an id is either live, dropped, or never issued. `live` comes
    // from the name-keyed catalog view (schemas carry their id);
    // `dropped` from the `sql_dropped/<id>` side markers every
    // DROP/TRUNCATE writes (plus legacy decimal tombstones). Names are
    // NOT consulted per meta: RENAME never rewrites segment metas, so
    // the id parsed from the KEY is the only reliable identity.
    let live: HashSet<u32> = catalog::list_tables_raft(raft)
        .into_iter()
        .map(|s| s.id)
        .collect();
    let dropped: HashSet<u32> = catalog::dropped_ids_raft(raft).into_iter().collect();
    // Both sets empty => the FSM view has not loaded yet (right after
    // a restart, slow FSM restore or late topology sync) while this
    // node's segment metas predate it. An empty view proves nothing:
    // sweeping it as "table gone" would silently delete every meta --
    // the source of truth -- so keep every decodable meta this round
    // and retry once the view has loaded.
    let view_loaded = !(live.is_empty() && dropped.is_empty());
    let mut garbage: Vec<Vec<u8>> = Vec::new();
    let mut garbage_ids: Vec<(u32, u64)> = Vec::new();
    let mut kept_live: Vec<SegmentMeta> = Vec::new();
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    let mut metas_seen: u64 = 0;
    ops::for_each_from(store, &[KIND_SQL_SEGMENT], false, &mut |key, value| {
        if key.first() != Some(&KIND_SQL_SEGMENT) {
            return false; // past the 0x23 region
        }
        let (id, meta) = match (meta::parse_meta_key(key), meta::decode_meta(value)) {
            (Some(id), Ok(m)) => (id, m),
            _ => {
                garbage.push(key.to_vec()); // undecodable -> garbage
                return true;
            }
        };
        metas_seen += 1;
        // Classify by table_id, LIVE FIRST: a table renamed by a
        // PRE-UPGRADE binary still carries its legacy decimal
        // tombstone -- which reads as dropped -- while the id is live
        // under the new name, so liveness must win or a rename would
        // wipe the renamed table's segments. A dropped (and not live)
        // id is proven garbage: DROP or TRUNCATE old id, leader or
        // follower alike, since only the leader runs the eager
        // drop_table_segments batch and a crash between the tombstone
        // and that batch leaves the metas to this sweep.
        if !live.contains(&id.0) && dropped.contains(&id.0) {
            garbage.push(key.to_vec());
            garbage_ids.push(id);
            return true;
        }
        // Live, or unknown: unknown is "unknown, not gone"
        // (pre-side-entry debris, or the restart window above where
        // both sets read empty) -- never silently delete.
        if meta.state == SegmentState::Prepared
            && !in_doubt.contains(key)
            && file_stale(&dir, &meta.file, orphan_age)
        {
            garbage.push(key.to_vec());
            garbage_ids.push(id);
            return true;
        }
        referenced.insert(meta.file.clone());
        if meta.state == SegmentState::Live {
            kept_live.push(meta);
        }
        true
    })?;
    if !view_loaded && metas_seen > 0 {
        eprintln!(
            "[columnar-gc] catalog view empty with {metas_seen} segment metas present; kept all for this round"
        );
    }
    if !garbage.is_empty() {
        let mut batch = WriteBatch::default();
        for key in &garbage {
            batch.delete(key);
        }
        ops::batch_write(store, batch)?;
    }
    // Registry hygiene (store already matches): serialize with eager
    // `drop_table_segments` and re-check the latest dropped set so a table
    // dropped mid-sweep never has its segments re-inserted into memory.
    {
        let _sync = registry_sync_mu()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dropped_now: HashSet<u32> = catalog::dropped_ids_raft(raft).into_iter().collect();
        let live_now: HashSet<u32> = catalog::list_tables_raft(raft)
            .into_iter()
            .map(|s| s.id)
            .collect();
        for (table_id, segment_id) in garbage_ids {
            registry.remove(table_id, &[segment_id]);
        }
        for meta in &kept_live {
            if !live_now.contains(&meta.table_id) && dropped_now.contains(&meta.table_id) {
                continue;
            }
            registry.insert(meta);
        }
    }
    let files_deleted = sweep_files(&dir, &referenced, &live, &dropped, orphan_age);
    Ok(SweepStats {
        metas_deleted: garbage.len() as u64,
        files_deleted,
    })
}

/// True when `file` under `dir` is missing or its mtime is at least
/// `orphan_age` old; an unreadable mtime counts as young (conservative).
fn file_stale(dir: &Path, file: &str, orphan_age: Duration) -> bool {
    let md = match std::fs::metadata(dir.join(file)) {
        Ok(md) => md,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    md.modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age >= orphan_age)
}

/// Parse `table_id` from a segment filename (`t<tid>-s<sid>.col[.tmp]`).
fn parse_segment_file_table_id(name: &str) -> Option<u32> {
    let rest = name.strip_prefix('t')?;
    let (tid_s, _) = rest.split_once("-s")?;
    tid_s.parse::<u32>().ok()
}

/// Unlink unreferenced `.col`/`.tmp` files older than `orphan_age`, plus any
/// unreferenced file belonging to a catalog-dropped table immediately (skipping
/// the 1h orphan_age floor because dropped tables have no in-flight commits).
fn sweep_files(
    dir: &Path,
    referenced: &BTreeSet<String>,
    live: &HashSet<u32>,
    dropped: &HashSet<u32>,
    orphan_age: Duration,
) -> u64 {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("[columnar-gc] read_dir {}: {e}", dir.display());
            return 0;
        }
    };
    let mut deleted = 0u64;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if !(name.ends_with(".col") || name.ends_with(".tmp")) || referenced.contains(name) {
            continue;
        }
        let is_dropped_table = parse_segment_file_table_id(name)
            .is_some_and(|tid| !live.contains(&tid) && dropped.contains(&tid));
        let aged = is_dropped_table
            || entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= orphan_age);
        if aged {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => deleted += 1,
                Err(e) => eprintln!("[columnar-gc] remove {}: {e}", entry.path().display()),
            }
        }
    }
    deleted
}

/// Periodic columnar sweep (spawned from main.rs next to the MVCC GC
/// loop). Each round parks the sync sweep on tokio's blocking pool;
/// quiet rounds log nothing.
pub async fn run_sweep_loop(shared: Arc<Shared>) {
    let mut ticker = tokio::time::interval(SWEEP_PERIOD);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // consume the immediate first tick
    loop {
        ticker.tick().await;
        let shared = Arc::clone(&shared);
        match tokio::task::spawn_blocking(move || sweep(&shared, ORPHAN_MIN_AGE)).await {
            Err(e) => eprintln!("[columnar-gc] sweep task failed: {e}"),
            Ok(Err(e)) => eprintln!("[columnar-gc] sweep failed: {e}"),
            Ok(Ok(s)) if s.metas_deleted + s.files_deleted > 0 => eprintln!(
                "[columnar-gc] swept {} metas, {} orphan files",
                s.metas_deleted, s.files_deleted
            ),
            Ok(Ok(_)) => {}
        }
    }
}

/// main.rs hook: run [`run_sweep_loop`] on the normal listener's
/// engine (the backup listener is read-only by design and spawns no
/// data-plane tasks).
pub fn spawn_columnar_gc(shared: Arc<Shared>) {
    tokio::spawn(run_sweep_loop(shared));
}
