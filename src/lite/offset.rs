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

#[path = "offset_flush.rs"]
mod flush;
pub use self::flush::*;

#[cfg(test)]
#[path = "offset_tests.rs"]
mod tests;
