//! Consumer-group offset cache: in-memory delivered/committed watermarks
//! with periodic (200ms) disk snapshots for crash resume.
//!
//! Lite semantics (no PEL): `delivered` advances on every XREADGROUP `>`
//! delivery but is memory-only between flushes; `committed` advances on
//! XACK and is what survives a crash. On lazy load after a restart the
//! effective delivery point is clamped to `committed`, so un-acked
//! messages are redelivered -- at-least-once, matching RocketMQ Lite.
//!
//! Flushing swaps the dirty set out under one lock write-guard and builds
//! the RocksDB batch OUTSIDE the lock: acks racing the swap simply stay
//! dirty and ride the next round.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use crate::store::WriteBatch;

use super::model::{self, EntryId};

/// Cached state of one (stream, group).
#[derive(Clone, Debug, PartialEq)]
pub struct GroupState {
    pub created_ms: u64,
    pub delivered: EntryId,
    pub committed: EntryId,
    /// Cache-only unacked-pending (PEL) count; NOT part of the persisted
    /// GroupPayload. Reloaded exactly from the kind-0x0F window on the
    /// first load after a restart, then maintained by delivery (+n),
    /// XACK (-n) and XGROUP DELCONSUMER (-k) deltas.
    pub pending: u64,
    /// Ordered-group flag (queue-exclusive ownership + in-flight cap);
    /// persisted in the GroupPayload so it survives restarts.
    pub ordered: bool,
    /// Per-queue unacked-entry cap; normalized to >= 1 for ordered
    /// groups (0 only on unordered ones).
    pub inflight_max: u64,
    /// Dead-letter cap (0 = never) and resolved target stream name of
    /// the group (empty = none; default `<stream>/dlq`). The Vec makes
    /// the state Clone-only (not Copy): delivery paths peek the target
    /// ONCE before taking latches.
    pub maxdelivery: u64,
    pub dlq: Vec<u8>,
}

/// Cache keys are RAW BYTES `(stream, group)`, never lossy-decoded
/// Strings: group names are not charset-validated at the command layer,
/// and `from_utf8_lossy` would collapse every invalid-UTF8 name to
/// U+FFFD -- distinct groups would share one cache entry (phantom
/// NOGROUP hits, cross-group acks). The persisted records were already
/// byte-keyed (`model::group_key`); only this cache was lossy.
struct Inner {
    map: HashMap<(Vec<u8>, Vec<u8>), GroupState>,
    dirty: HashSet<(Vec<u8>, Vec<u8>)>,
}

pub struct OffsetCache {
    inner: RwLock<Inner>,
}

pub fn new_cache() -> OffsetCache {
    OffsetCache {
        inner: RwLock::new(Inner {
            map: HashMap::new(),
            dirty: HashSet::new(),
        }),
    }
}

/// Lazily load a group into the cache. `None` when the group record does
/// not exist (misses are not cached, so a later XGROUP CREATE works).
/// Restart rule: delivery resumes from `committed`.
pub fn load(
    cache: &OffsetCache,
    store: &crate::store::Store,
    prefix: &[u8],
    stream: &[u8],
    group: &[u8],
) -> Result<Option<GroupState>, String> {
    let key = (stream.to_vec(), group.to_vec());
    {
        let read = cache
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(st) = read.map.get(&key) {
            return Ok(Some(st.clone()));
        }
    }
    let loaded = model::read_group(store, prefix, stream, group)?;
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Double-check: a concurrent loader may have won the race.
    if let Some(st) = write.map.get(&key) {
        return Ok(Some(st.clone()));
    }
    let Some(p) = loaded else { return Ok(None) };
    // Exact pending backlog after a restart: one PEL scan per group per
    // process (loads are cached), then deltas keep it exact.
    let pending = super::pel::count_pend(store, prefix, stream, group).unwrap_or(0);
    let st = GroupState {
        created_ms: p.created_ms,
        delivered: EntryId {
            ms: p.committed_ms,
            seq: p.committed_seq,
        },
        committed: EntryId {
            ms: p.committed_ms,
            seq: p.committed_seq,
        },
        pending,
        ordered: p.ordered,
        inflight_max: super::model::normalize_inflight(p.ordered, p.inflight_max),
        maxdelivery: p.maxdelivery,
        dlq: p.dlq,
    };
    write.map.insert(key.clone(), st.clone());
    Ok(Some(st))
}

/// XGROUP CREATE path: insert a fresh state (clean -- CREATE persists it).
pub fn insert_new(cache: &OffsetCache, stream: &[u8], group: &[u8], st: GroupState) {
    cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .map
        .insert((stream.to_vec(), group.to_vec()), st);
}

/// Cached-only group peek for cheap read-side probes (the blocking
/// read's gate re-check): NO lazy load, NO store IO, so it stays safe
/// to call after every waiter registration. `None` only means "not
/// cached right now" (the command path evicts on reaps/DESTROY);
/// callers wanting the durable truth use [`load`].
pub fn peek_cached(cache: &OffsetCache, stream: &[u8], group: &[u8]) -> Option<GroupState> {
    cache
        .inner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .map
        .get(&(stream.to_vec(), group.to_vec()))
        .cloned()
}

/// XREADGROUP `>`: advance the memory-only delivery watermark.
pub fn advance_delivered(cache: &OffsetCache, stream: &[u8], group: &[u8], id: EntryId) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    if let Some(st) = write.map.get_mut(&key) {
        if id > st.delivered {
            st.delivered = id;
        }
    }
}

/// XACK, Kafka committed-offset semantics: the committed watermark is a
/// POSITION that only ever advances over a CONTIGUOUS acked prefix.
/// `head_after` is the first pending row that survives this ack beyond
/// the old watermark (None = no survivor up to the max acked id,
/// computed by `pel::head_after_ack` under the stream latch); the
/// watermark stops right below it, so a restart can never resume PAST
/// an unacked entry (the old `max(committed, id)` skip-commit could
/// lose delivered-but-unacked messages). Ids acked beyond a gap still
/// count in the reply and stay acked on the PEL side -- the tail is
/// redelivered later (at-least-once duplicates, never loss). Returns
/// how many of `ids` were beyond the old watermark.
pub fn ack(
    cache: &OffsetCache,
    stream: &[u8],
    group: &[u8],
    ids: &[EntryId],
    head_after: Option<EntryId>,
) -> Option<usize> {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    let st = write.map.get_mut(&key)?;
    let old = st.committed;
    let mut count = 0usize;
    for id in ids {
        if *id > old {
            count += 1;
        }
    }
    // Contiguous-prefix candidate: the largest acked id with no
    // surviving pending row between the old watermark and itself.
    let max_acked = ids.iter().max().copied().unwrap_or(old);
    let candidate = match head_after {
        None => max_acked,
        // Ids at/after the gap head cannot advance the position; ids
        // strictly below it are contiguous by construction (the head
        // IS the first survivor).
        Some(h) => ids
            .iter()
            .copied()
            .filter(|id| *id < h)
            .max()
            .unwrap_or(old),
    }
    .max(old);
    if candidate > st.committed {
        st.committed = candidate;
    }
    if st.committed > old {
        if st.committed > st.delivered {
            st.delivered = st.committed;
        }
        write.dirty.insert(key);
    }
    Some(count)
}

/// Dead-letter resolve (see `dlq::transfer_entries`): the resolved
/// ids leave the group like an ack, but the committed watermark may
/// advance PAST the batch's own ids -- up to `bound` (the delivery
/// watermark) -- when no surviving pending row stands between: ids
/// resolved by EARLIER batches no longer cap the contiguous prefix,
/// so draining a group's last gap lands the watermark on the stream
/// position, not on the last transferred id. `head_after` is the
/// first survivor probe (`pel::head_after_ack` walked to `bound`).
pub fn resolve(
    cache: &OffsetCache,
    stream: &[u8],
    group: &[u8],
    ids: &[EntryId],
    head_after: Option<EntryId>,
    bound: EntryId,
) -> usize {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    let Some(st) = write.map.get_mut(&key) else {
        return 0;
    };
    let old = st.committed;
    let count = ids.iter().filter(|id| **id > old).count();
    let candidate = match head_after {
        // Solid prefix to the bound: land on the stream position.
        None => ids.iter().copied().max().unwrap_or(old).max(bound),
        // A survivor caps the advance at the batch's ids below it.
        Some(h) => ids
            .iter()
            .copied()
            .filter(|id| *id < h)
            .max()
            .unwrap_or(old),
    }
    .max(old);
    if candidate > st.committed {
        st.committed = candidate;
    }
    if st.committed > old {
        if st.committed > st.delivered {
            st.delivered = st.committed;
        }
        write.dirty.insert(key);
    }
    count
}

/// Rollback mark of one cached group: its state plus its dirty-set
/// membership, captured under the stream latch right before a transfer
/// batch is planned. [`restore`] rewinds BOTH when the store commit
/// FAILS: the flusher would otherwise persist a watermark naming ids
/// the store never resolved -- the poison entries neither in the DLQ
/// nor redeliverable, silently lost.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RollbackMark {
    st: GroupState,
    dirty: bool,
}

/// Capture a group's [`RollbackMark`] (`None` = not cached; a transfer
/// against a missing entry mutates nothing, see [`resolve`]).
pub(crate) fn mark(cache: &OffsetCache, stream: &[u8], group: &[u8]) -> Option<RollbackMark> {
    let read = cache
        .inner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    Some(RollbackMark {
        st: read.map.get(&key)?.clone(),
        dirty: read.dirty.contains(&key),
    })
}

/// Rewind to a [`mark`] snapshot (no-op for `None`). Safe under the
/// caller's stream latch: every cache mutator of one group holds it,
/// so the restore cannot clobber a concurrent ack, and the dirty
/// membership it restores is exactly the one the snapshot observed.
pub(crate) fn restore(
    cache: &OffsetCache,
    stream: &[u8],
    group: &[u8],
    mark: Option<RollbackMark>,
) {
    let Some(mark) = mark else { return };
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    write.map.insert(key.clone(), mark.st);
    if mark.dirty {
        write.dirty.insert(key);
    } else {
        write.dirty.remove(&key);
    }
}

/// Adjust the cached pending backlog of one group (delivery +n, ack
/// / DELCONSUMER purges -n). Signed so one call site covers both; the
/// value is a counter, never a watermark -- it must NOT clamp delivery.
pub fn bump_pending(cache: &OffsetCache, stream: &[u8], group: &[u8], delta: i64) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    if let Some(st) = write.map.get_mut(&key) {
        st.pending = if delta >= 0 {
            st.pending.saturating_add(delta as u64)
        } else {
            st.pending.saturating_sub(delta.unsigned_abs())
        };
    }
}

/// Total unacked-pending across every cached group (rdb_lite_backlog).
pub fn total_pending(cache: &OffsetCache) -> u64 {
    cache
        .inner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .map
        .values()
        .map(|st| st.pending)
        .sum()
}

/// Distinct dead-letter target stream names of every cached group that
/// is actually configured for transfers (maxdelivery > 0 and a resolved
/// target): the feed of the `rdb_lite_dlq_depth` gauge. Read-only, no
/// lazy loads -- groups never touched this process are simply absent
/// (they cannot have pending rows to transfer either).
pub fn dlq_streams(cache: &OffsetCache) -> Vec<Vec<u8>> {
    let read = cache
        .inner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut names: Vec<Vec<u8>> = read
        .map
        .values()
        .filter(|st| st.maxdelivery > 0 && !st.dlq.is_empty())
        .map(|st| st.dlq.clone())
        .collect();
    drop(read);
    names.sort();
    names.dedup();
    names
}

/// XGROUP SETID: reset the whole resume position (operator action),
/// persisted with the next flush round.
pub fn set_position(cache: &OffsetCache, stream: &[u8], group: &[u8], id: EntryId) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    if let Some(st) = write.map.get_mut(&key) {
        st.delivered = id;
        st.committed = id;
        write.dirty.insert(key);
    }
}

pub fn remove_group(cache: &OffsetCache, stream: &[u8], group: &[u8]) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (stream.to_vec(), group.to_vec());
    write.map.remove(&key);
    write.dirty.remove(&key);
}

/// Drop every cached group of `stream` (XGROUP-less re-create of a stream).
pub fn remove_stream(cache: &OffsetCache, stream: &[u8]) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    write.map.retain(|(s, _), _| s != stream);
    write.dirty.retain(|(s, _)| s != stream);
}

/// RENAME of a stream (batch-14 closure): re-key every cached group of
/// `old` to `new` and mark it dirty, so the next flush round lands the
/// unflushed ack deltas under the name the family/group records now
/// carry -- dropping them (the reap path) would lose up to one flush
/// period of watermarks. Groups cached for `new` are overwritten like
/// the records they mirrored (RENAME replaces the destination).
pub fn rename_stream(cache: &OffsetCache, old: &[u8], new: &[u8]) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let moved: DirtySnapshot = write
        .map
        .iter()
        .filter(|((s, _), _)| s == old)
        .map(|((_, g), st)| ((new.to_vec(), g.clone()), st.clone()))
        .collect();
    write.map.retain(|(s, _), _| s != old && s != new);
    write.dirty.retain(|(s, _)| s != old && s != new);
    for (key, state) in moved {
        write.dirty.insert(key.clone());
        write.map.insert(key, state);
    }
}

/// Snapshot + clear the dirty set (batch construction happens off-lock).
/// Snapshot of dirty group states drained for one flush round:
/// `((stream, group), state)`.
pub type DirtySnapshot = Vec<((Vec<u8>, Vec<u8>), GroupState)>;

pub fn flush_dirty(cache: &OffsetCache) -> DirtySnapshot {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let keys: Vec<(Vec<u8>, Vec<u8>)> = write.dirty.drain().collect();
    keys.into_iter()
        .filter_map(|k| write.map.get(&k).map(|st| (k, st.clone())))
        .collect()
}

/// Drain dirty entries ONLY for streams whose latches the caller actually holds;
/// any newly dirtied unlatched stream stays dirty for the next flush tick.
pub fn flush_dirty_for(cache: &OffsetCache, allowed_streams: &HashSet<Vec<u8>>) -> DirtySnapshot {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let keys: Vec<(Vec<u8>, Vec<u8>)> = write
        .dirty
        .iter()
        .filter(|(s, _)| allowed_streams.contains(s))
        .cloned()
        .collect();
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        write.dirty.remove(&k);
        if let Some(st) = write.map.get(&k) {
            out.push((k, st.clone()));
        }
    }
    out
}

/// Restore dirty flags after a failed flush write so the next round retries.
pub fn requeue_dirty(cache: &OffsetCache, failed: &DirtySnapshot) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (k, _) in failed {
        if write.map.contains_key(k) {
            write.dirty.insert(k.clone());
        }
    }
}

/// Drop the whole cache, dirty set included (FLUSHDB: every stream is
/// being wiped, so every cached group state is stale; leaving entries
/// dirty would let the next flush round resurrect orphan group records
/// onto a wiped keyspace). Safe at any time: loads are read-through, so
/// the cache repopulates from disk on demand.
pub fn clear_all(cache: &OffsetCache) {
    let mut write = cache
        .inner
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    write.map.clear();
    write.dirty.clear();
}

pub fn dirty_len(cache: &OffsetCache) -> usize {
    cache
        .inner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .dirty
        .len()
}

/// Peek the dirty `(stream, group)` keys WITHOUT draining (read lock):
/// lets a flush round derive the per-stream latches to hold BEFORE the
/// dirty set is swapped out, so the snapshot and the write are
/// serialized against XGROUP DESTROY and other flush rounds.
pub fn dirty_keys(cache: &OffsetCache) -> Vec<(Vec<u8>, Vec<u8>)> {
    cache
        .inner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .dirty
        .iter()
        .cloned()
        .collect()
}

/// Re-validate a flush snapshot under the cache lock before it is
/// written: keep only entries that are STILL clean (no newer
/// ack/set-position re-marked them dirty after the snapshot was taken)
/// and whose group still exists. A dropped entry stays dirty and rides
/// the next round, so an old-snapshot batch can never land after a
/// newer write and drag the committed watermark backwards (which would
/// redeliver already-acked messages after a crash).
pub fn drop_superseded(cache: &OffsetCache, dirty: DirtySnapshot) -> DirtySnapshot {
    let inner = cache
        .inner
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    dirty
        .into_iter()
        .filter(|(key, _)| !inner.dirty.contains(key) && inner.map.contains_key(key))
        .collect()
}

/// Build the flush batch: one kind-0x0E record per dirty group.
pub fn build_flush_batch(dirty: &DirtySnapshot) -> Option<WriteBatch> {
    build_flush_batch_for(
        crate::storage_port::keyspace::KeyspaceLayout::LegacySlotted,
        dirty,
    )
}

pub fn build_flush_batch_for(
    layout: crate::storage_port::keyspace::KeyspaceLayout,
    dirty: &DirtySnapshot,
) -> Option<WriteBatch> {
    if dirty.is_empty() {
        return None;
    }
    let mut batch = WriteBatch::default();
    for ((stream, group), st) in dirty {
        let Some(prefix) = model::stream_prefix_for(layout, stream) else {
            continue;
        };
        batch.put(
            model::group_key(&prefix, stream, group),
            model::encode_group(&super::dlq::payload_of(st)),
        );
    }
    Some(batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(committed_ms: u64) -> GroupState {
        GroupState {
            created_ms: 1,
            delivered: EntryId {
                ms: committed_ms,
                seq: 0,
            },
            committed: EntryId {
                ms: committed_ms,
                seq: 0,
            },
            pending: 0,
            ordered: false,
            inflight_max: 0,
            maxdelivery: 0,
            dlq: Vec::new(),
        }
    }

    #[test]
    fn rename_stream_rekeys_and_remarks_dirty() {
        let c = new_cache();
        insert_new(&c, b"t/q0", b"g", st(10));
        insert_new(&c, b"t/q0", b"h", st(11));
        // Destination already cached (its records are overwritten by
        // RENAME): that state must not survive under the moved stream.
        insert_new(&c, b"t/q9", b"g", st(99));
        insert_new(&c, b"other/q0", b"g", st(5));
        assert_eq!(dirty_len(&c), 0);
        rename_stream(&c, b"t/q0", b"t/q9");
        assert_eq!(peek_cached(&c, b"t/q0", b"g"), None);
        assert_eq!(peek_cached(&c, b"t/q0", b"h"), None);
        assert_eq!(peek_cached(&c, b"t/q9", b"g").unwrap().committed.ms, 10);
        assert_eq!(peek_cached(&c, b"t/q9", b"h").unwrap().committed.ms, 11);
        assert_eq!(peek_cached(&c, b"other/q0", b"g").unwrap().committed.ms, 5);
        let mut keys = dirty_keys(&c);
        keys.sort();
        assert_eq!(
            keys,
            vec![
                (b"t/q9".to_vec(), b"g".to_vec()),
                (b"t/q9".to_vec(), b"h".to_vec())
            ]
        );
        // The next flush round lands them under the NEW name only.
        let flushed = flush_dirty(&c);
        assert!(flushed.iter().all(|((s, _), _)| s == b"t/q9"));
        assert_eq!(flushed.len(), 2);
    }

    #[test]
    fn ack_counts_and_clamps() {
        let c = new_cache();
        insert_new(&c, b"t/q0", b"g", st(10));
        // in-order acks (no surviving pending row): 2 of 3 beyond the
        // watermark, committed advances to the max acked id.
        assert_eq!(
            ack(
                &c,
                b"t/q0",
                b"g",
                &[
                    EntryId { ms: 11, seq: 0 },
                    EntryId { ms: 12, seq: 0 },
                    EntryId { ms: 9, seq: 9 }
                ],
                None
            ),
            Some(2)
        );
        // re-ack of old ids counts nothing
        assert_eq!(
            ack(&c, b"t/q0", b"g", &[EntryId { ms: 11, seq: 0 }], None),
            Some(0)
        );
        assert_eq!(dirty_len(&c), 1);
        let flushed = flush_dirty(&c);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].1.committed, EntryId { ms: 12, seq: 0 });
        assert_eq!(dirty_len(&c), 0);
        // unknown group: no crash, None
        assert_eq!(
            ack(&c, b"t/q0", b"nope", &[EntryId { ms: 1, seq: 0 }], None),
            None
        );
    }

    #[test]
    fn ack_stops_at_the_first_surviving_pending_row() {
        let c = new_cache();
        insert_new(&c, b"t/q0", b"g", st(10));
        // Out-of-order ack: 12-0 acked while 11-0 stays pending. The
        // reply still counts it, but the watermark must NOT skip the
        // gap -- Kafka committed-offset semantics (a skip would make a
        // restart resume past an unacked message: silent loss).
        assert_eq!(
            ack(
                &c,
                b"t/q0",
                b"g",
                &[EntryId { ms: 12, seq: 0 }],
                Some(EntryId { ms: 11, seq: 0 })
            ),
            Some(1)
        );
        assert!(
            flush_dirty(&c).is_empty(),
            "the gap froze the position: nothing new to persist"
        );
        // Gap closes: 11-0 acked, next survivor is 13-0. The position
        // moves to the contiguous prefix max -- 11-0. The earlier acked
        // 12-0 is NOT remembered (no acked-set state): it lies in the
        // redelivered tail, at-least-once duplicates by contract.
        assert_eq!(
            ack(
                &c,
                b"t/q0",
                b"g",
                &[EntryId { ms: 11, seq: 0 }],
                Some(EntryId { ms: 13, seq: 0 })
            ),
            Some(1)
        );
        assert_eq!(flush_dirty(&c)[0].1.committed, EntryId { ms: 11, seq: 0 });
        // All acked below the max acked id: position = max acked.
        assert_eq!(
            ack(&c, b"t/q0", b"g", &[EntryId { ms: 14, seq: 0 }], None),
            Some(1)
        );
        assert_eq!(flush_dirty(&c)[0].1.committed, EntryId { ms: 14, seq: 0 });
        // A gap with NO acked id below it moves nothing (the ack still
        // counts -- the id IS acked on the PEL side, just not committed).
        assert_eq!(
            ack(
                &c,
                b"t/q0",
                b"g",
                &[EntryId { ms: 20, seq: 0 }],
                Some(EntryId { ms: 15, seq: 0 })
            ),
            Some(1)
        );
        assert!(flush_dirty(&c).is_empty());
    }

    #[test]
    fn set_position_and_remove() {
        let c = new_cache();
        insert_new(&c, b"t/q0", b"g", st(10));
        set_position(&c, b"t/q0", b"g", EntryId { ms: 5, seq: 5 });
        assert_eq!(dirty_len(&c), 1);
        // A rewind re-dirties the entry (delivered moves back with it).
        let flushed = flush_dirty(&c);
        assert_eq!(flushed[0].1.delivered, EntryId { ms: 5, seq: 5 });
        remove_stream(&c, b"t/q0");
        assert_eq!(dirty_len(&c), 0);
    }

    #[test]
    fn drop_superseded_keeps_current_states_only() {
        let c = new_cache();
        insert_new(&c, b"t/q0", b"g", st(10));
        // Flush round A snapshots committed=20; a NEWER ack lands
        // BEFORE A's write: A's stale snapshot must be dropped.
        ack(&c, b"t/q0", b"g", &[EntryId { ms: 20, seq: 0 }], None).unwrap();
        let round_a = flush_dirty(&c);
        ack(&c, b"t/q0", b"g", &[EntryId { ms: 30, seq: 0 }], None).unwrap();
        assert!(drop_superseded(&c, round_a).is_empty(), "superseded");
        assert_eq!(dirty_len(&c), 1, "the newer state stays dirty");
        // Round B (committed=30) is still current: it survives and keeps
        // the advanced watermark.
        let round_b = drop_superseded(&c, flush_dirty(&c));
        assert_eq!(round_b.len(), 1);
        assert_eq!(round_b[0].1.committed, EntryId { ms: 30, seq: 0 });
        // A group removed between snapshot and write is also dropped:
        // writing it would resurrect a deleted group record.
        ack(&c, b"t/q0", b"g", &[EntryId { ms: 40, seq: 0 }], None).unwrap();
        let round_c = flush_dirty(&c);
        remove_stream(&c, b"t/q0");
        assert!(drop_superseded(&c, round_c).is_empty(), "removed group");
    }

    #[test]
    fn dirty_keys_peek_does_not_drain() {
        let c = new_cache();
        insert_new(&c, b"t/q0", b"g", st(10));
        // Nothing dirty yet: the peek is empty.
        assert!(dirty_keys(&c).is_empty());
        ack(&c, b"t/q0", b"g", &[EntryId { ms: 20, seq: 0 }], None).unwrap();
        // Peek lists the dirty (stream, group) pair without draining --
        // the flush round derives its latch keys from this snapshot.
        assert_eq!(dirty_keys(&c), vec![(b"t/q0".to_vec(), b"g".to_vec())]);
        assert_eq!(dirty_len(&c), 1, "peek must not clear the dirty set");
        // Draining via flush_dirty empties the peek too.
        let drained = flush_dirty(&c);
        assert_eq!(drained.len(), 1);
        assert!(dirty_keys(&c).is_empty());
    }
}
