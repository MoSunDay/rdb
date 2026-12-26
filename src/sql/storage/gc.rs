//! Watermark-driven MVCC version garbage collection (M2).
//!
//! Row versions at or below the snapshot oracle's watermark are invisible
//! to every live snapshot: a reader picks, per primary key, the NEWEST
//! version with `ts <= read_ts`, and no snapshot reads below the
//! watermark. Within one pk group -- the versions of one
//! `(slot, table_id, pk_key)`, contiguous in the key and newest-first
//! (inverted ts suffix) -- the sweep applies:
//!
//! - versions with `ts > watermark` are never touched (snapshots at or
//!   beyond the watermark may still read them);
//! - the NEWEST version with `ts <= watermark` is the "anchor" -- the
//!   version a snapshot sitting exactly at the watermark resolves to. It
//!   is KEPT while live; a tombstone anchor is deleted too (all of its
//!   older siblings are garbage, so nothing can resurrect);
//! - every older version with `ts <= watermark` is shadowed by the
//!   anchor for every possible reader -> deleted.
//!
//! One sweep deletes at most [`MAX_DELETES_PER_SWEEP`] versions (bounded
//! work); [`run_gc_loop`] re-runs every ~30s (env-tunable, see
//! [`gc_period`]) and catches up. Deletes go out in one synced
//! `WriteBatch`, mirroring the expire sampler.
//!
//! DROPPED TABLES: a DROP TABLE leaves its row versions and index
//! entries physically behind (the catalog tombstone only makes them
//! unreachable; ids are never reused, so nothing aliases them). Every
//! node's background sweep also consults the replicated catalog's
//! dropped-id set -- the `sql_dropped/<id>` side entries Drop queues
//! next to the id-less name tombstone (plus legacy decimal-valued
//! tombstones under `sql_catalog/`, see `catalog::dropped_ids`): all
//! versions of a dropped table's pk groups are garbage regardless of
//! the watermark (there are no readers by definition), and its 0x21/
//! 0x22 index entries are deleted as they are met. Columnar segments
//! have their own sweep ([`crate::sql::columnar`] M5) with the same
//! catalog-driven rule.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::store::WriteBatch;

use crate::sql::index::keys;
use crate::sql::storage::catalog;
use crate::sql::storage::row::{parse_version_key, HEADER_TOMBSTONE};
use crate::state::Shared;
use crate::store::ops;
use crate::store::Store;

/// Upper bound on versions deleted by one sweep: keeps a single call
/// bounded; the periodic loop catches up on later rounds.
pub const MAX_DELETES_PER_SWEEP: usize = 10_000;

/// Default background sweep period (ms).
const GC_PERIOD_DEFAULT_MS: u64 = 30_000;
/// Floor for a configured period (ms): anything faster would spin the
/// RocksDB sweep hot.
const GC_PERIOD_MIN_MS: u64 = 100;

/// Background sweep period: env `RDB_SQL_GC_PERIOD_MS`, default 30s,
/// floored at 100ms. Read once per loop start -- never cached across
/// restarts of the loop -- so e2e suites can shorten the rounds by
/// exporting the var before spawning the node (the child inherits the
/// parent env).
fn gc_period() -> Duration {
    let ms = std::env::var("RDB_SQL_GC_PERIOD_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(GC_PERIOD_DEFAULT_MS)
        .max(GC_PERIOD_MIN_MS);
    Duration::from_millis(ms)
}

/// Streaming fold state over the newest-first version stream.
#[derive(Default)]
struct GroupCursor {
    /// `(slot, table_id, pk_key)` of the group currently being folded.
    group: Option<(u16, u32, Vec<u8>)>,
    /// Whether the anchor (newest version with `ts <= wm`) of the
    /// current group has been seen yet.
    anchor_seen: bool,
    /// True while the current group belongs to a dropped table: every
    /// version of the group is unreachable and is deleted (the dropped
    /// id set may grow between rounds, so this is re-derived on every
    /// group transition).
    dropped_group: bool,
}

/// Fold one parsed version into the sweep; `Some(key)` = delete it.
///
/// The physical walk delivers each pk group newest-first, so the FIRST
/// version with `ts <= wm` is the anchor (what a snapshot at the
/// watermark reads). Versions above `wm` never delete; older siblings
/// below the anchor always delete; a tombstone anchor takes itself out.
fn fold_version(
    cur: &mut GroupCursor,
    wm: u64,
    dropped: &HashSet<u32>,
    key: &[u8],
    parsed: (u16, u32, Vec<u8>, u64),
    val: &[u8],
) -> Option<Vec<u8>> {
    let (slot, table_id, pk, ts) = parsed;
    let same_group = cur
        .group
        .as_ref()
        .is_some_and(|(s, t, p)| *s == slot && *t == table_id && *p == pk);
    if !same_group {
        cur.group = Some((slot, table_id, pk));
        cur.anchor_seen = false;
        cur.dropped_group = dropped.contains(&table_id);
    }
    if cur.dropped_group {
        // Dropped table: no snapshot can ever read these versions, so
        // even the newest and prepared ones are garbage.
        return Some(key.to_vec());
    }
    if ts > wm {
        return None;
    }
    if crate::sql::storage::row::is_prepared(val) {
        // An uncommitted 2PC prepared version is invisible to readers and MUST
        // NOT become the anchor; otherwise GC would delete the committed live
        // row underneath an in-flight (or later-aborted) 2PC transaction.
        return None;
    }
    if cur.anchor_seen {
        return Some(key.to_vec()); // older sibling below the anchor
    }
    cur.anchor_seen = true;
    match val.first() {
        Some(&HEADER_TOMBSTONE) => Some(key.to_vec()),
        // Live anchor stays; any unknown header stays conservatively.
        _ => None,
    }
}

/// Exclusive end of the slot keyspace: SQL row versions live under
/// `"<slot>/" + 0x20 + ...`, slot prefixes are decimal ASCII, so the
/// successor of the lexicographically largest prefix ("9999/" beats
/// every 5-digit "1xxxx/") bounds the whole region. Derived from the
/// real slot space, not a magic literal.
fn slot_space_end() -> Vec<u8> {
    let last = (0..crate::topology::SLOT_NUMBER as u16)
        .map(crate::store::rocksdb::slot_prefix)
        .max()
        .unwrap_or_default();
    crate::store::rocksdb::key_upper_bound(&last).unwrap_or_default()
}

/// One GC pass over the SQL row version space: delete every version made
/// invisible by `watermark`, plus everything left by tables in
/// `dropped` (dropped-table rows and 0x21/0x22 index entries). Returns
/// the number of versions deleted; scan/write failures log and delete
/// nothing.
pub fn sweep(store: &Store, watermark: u64, dropped: &HashSet<u32>) -> usize {
    sweep_capped(store, watermark, dropped, MAX_DELETES_PER_SWEEP)
}

/// Testable core of [`sweep`] with an explicit delete cap.
pub fn sweep_capped(store: &Store, watermark: u64, dropped: &HashSet<u32>, cap: usize) -> usize {
    sweep_with_live_indexes(store, watermark, dropped, None, cap)
}

/// Parse `(kind, table_id, col_pos)` from a 0x24..=0x26 SQL vector index key.
fn parse_vector_index_key(key: &[u8]) -> Option<(u8, u32, u32)> {
    let plen = crate::ds::expire::slot_prefix_len(key)?;
    if key.len() < plen + 9 {
        return None;
    }
    let kind = key[plen];
    if !crate::sql::index::vector::is_vector_kind(kind) {
        return None;
    }
    let tid = u32::from_be_bytes(key[plen + 1..plen + 5].try_into().ok()?);
    let col = u32::from_be_bytes(key[plen + 5..plen + 9].try_into().ok()?);
    Some((kind, tid, col))
}

/// Optional live-table index truth: `(live_table_ids, live_0x21_0x22_triples, live_vec_pairs)`.
type LiveIndexTruth<'a> = (
    &'a HashSet<u32>,
    &'a HashSet<(u32, u32, u8)>,
    &'a HashSet<(u32, u32)>,
);

/// Full GC pass: reclaims shadowed row versions, dropped-table rows/indexes/
/// vector-indexes, and (when `live_indexes` is supplied) dropped-index entries
/// of live tables on followers across the cluster.
fn sweep_with_live_indexes(
    store: &Store,
    watermark: u64,
    dropped: &HashSet<u32>,
    live_indexes: Option<LiveIndexTruth<'_>>,
    cap: usize,
) -> usize {
    // Same walk as exec::scan::visible_rows: forward from "0/" over the
    // whole slot space, filtering through parse_version_key. SQL row
    // versions INTERLEAVE with the RESP families inside every slot
    // region (RESP kinds end at 0x1E < 0x20 < 0x21..=0x26), so the
    // kind byte alone cannot bound the walk; non-SQL keys are skipped.
    let end = slot_space_end();
    let bounded = !end.is_empty();
    let mut cur = GroupCursor::default();
    let mut dead: Vec<Vec<u8>> = Vec::new();
    // 1. Sweep slot-free OrderedNative SQL band (`0x1E..=0x1F`, below `"0/"`).
    let ordered_lo = [crate::storage_port::keyspace::NAMESPACE_SQL_IDX];
    let ordered_hi = [crate::storage_port::keyspace::NAMESPACE_SQL_ROW + 1];
    let _ = ops::for_each_from(store, &ordered_lo, false, &mut |key, val| {
        if key >= ordered_hi.as_slice() || dead.len() >= cap {
            return false;
        }
        if let Some(parsed) = parse_version_key(key) {
            if let Some(k) = fold_version(&mut cur, watermark, dropped, key, parsed, val) {
                dead.push(k);
            }
            return dead.len() < cap;
        }
        if let Some((kind, tid, col, _)) = keys::parse_index_key(key) {
            let orphan_live = live_indexes
                .is_some_and(|(lt, li, _)| lt.contains(&tid) && !li.contains(&(tid, col, kind)));
            if dropped.contains(&tid) || orphan_live {
                dead.push(key.to_vec());
            }
        }
        dead.len() < cap
    });
    cur = GroupCursor::default();
    let scanned = ops::for_each_from(store, b"0/", false, &mut |key, val| {
        if dead.len() >= cap {
            return false;
        }
        if bounded && key >= end.as_slice() {
            return false; // past the last slot: no SQL rows beyond
        }
        let Some(parsed) = parse_version_key(key) else {
            // 0x21/0x22 index entries of dropped tables (or dropped indexes of
            // live tables) are unreachable garbage.
            if let Some((kind, tid, col, _)) = keys::parse_index_key(key) {
                let orphan_live = live_indexes.is_some_and(|(lt, li, _)| {
                    lt.contains(&tid) && !li.contains(&(tid, col, kind))
                });
                if dropped.contains(&tid) || orphan_live {
                    dead.push(key.to_vec());
                    if dead.len() >= cap {
                        return false;
                    }
                }
                return true;
            }
            // 0x24..=0x26 vector index keys of dropped tables or dropped vector indexes.
            if let Some((_, tid, col)) = parse_vector_index_key(key) {
                let orphan_live = live_indexes
                    .is_some_and(|(lt, _, lv)| lt.contains(&tid) && !lv.contains(&(tid, col)));
                if dropped.contains(&tid) || orphan_live {
                    dead.push(key.to_vec());
                    if dead.len() >= cap {
                        return false;
                    }
                }
            }
            return true; // RESP / other key riding the same slots
        };
        if let Some(k) = fold_version(&mut cur, watermark, dropped, key, parsed, val) {
            dead.push(k);
            if dead.len() >= cap {
                return false; // capped: next sweep resumes from "0/"
            }
        }
        true
    });
    if let Err(e) = scanned {
        eprintln!("[sql-gc] version scan failed: {e}");
        return 0;
    }
    if dead.is_empty() {
        return 0;
    }
    let mut batch = WriteBatch::default();
    for k in &dead {
        batch.delete(k);
    }
    match ops::batch_write(store, batch) {
        Ok(()) => dead.len(),
        Err(e) => {
            eprintln!("[sql-gc] version delete batch failed: {e}");
            0
        }
    }
}

/// Periodic watermark GC (spawned from main.rs next to the expire and
/// Lite loops). Each round parks the sync RocksDB sweep on tokio's
/// blocking pool; quiet rounds log nothing.
pub async fn run_gc_loop(shared: Arc<Shared>) {
    let mut ticker = tokio::time::interval(gc_period());
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // consume the immediate first tick
    loop {
        ticker.tick().await;
        let wm = shared.sql_ts.watermark();
        let gc_shared = Arc::clone(&shared);
        if let Err(e) = tokio::task::spawn_blocking(move || {
            let dropped: HashSet<u32> = catalog::dropped_ids(&gc_shared).into_iter().collect();
            let live_tables = catalog::list_tables(&gc_shared);
            let live_ids: HashSet<u32> = live_tables.iter().map(|s| s.id).collect();
            let mut live_idx: HashSet<(u32, u32, u8)> = HashSet::new();
            let mut live_vec: HashSet<(u32, u32)> = HashSet::new();
            for s in &live_tables {
                for idx in &s.indexes {
                    if let Some(cpos) = s.column_index(&idx.column) {
                        if idx.vector.is_some() {
                            live_vec.insert((s.id, cpos as u32));
                        } else {
                            let kind = if idx.unique {
                                crate::sql::storage::codec::KIND_SQL_UNIQUE_INDEX
                            } else {
                                crate::sql::storage::codec::KIND_SQL_INDEX
                            };
                            let ns_id = crate::sql::index::composite::index_ns_id(s, idx);
                            live_idx.insert((s.id, ns_id, kind));
                        }
                    }
                }
            }
            let truth = (!live_ids.is_empty()).then_some((&live_ids, &live_idx, &live_vec));
            sweep_with_live_indexes(&gc_shared.store, wm, &dropped, truth, MAX_DELETES_PER_SWEEP)
        })
        .await
        {
            eprintln!("[sql-gc] sweep task failed: {e}");
        }
    }
}

/// main.rs hook: run [`run_gc_loop`] on the normal listener's engine (the
/// backup listener is read-only by design and spawns no data-plane tasks).
pub fn spawn_gc(shared: Arc<Shared>) {
    tokio::spawn(run_gc_loop(shared));
}

#[cfg(test)]
#[path = "gc_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "gc_more_tests.rs"]
mod more_tests;
