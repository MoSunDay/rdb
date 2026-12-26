//! Dirty-snapshot flushing and batch encoding split from `lite::offset` (`16-4`).

use super::*;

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
            model::encode_group(&crate::lite::dlq::payload_of(st)),
        );
    }
    Some(batch)
}

