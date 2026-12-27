//! Cluster-wide Extent GC: O(1) orphan segment unlink & online `>= 50%` dead-ratio compaction (`22-2`).

use std::collections::HashSet;

use super::meta_plane::{
    complete_gc_entry, enqueue_gc, get_extent_meta, list_extent_metas, list_gc_queue,
    list_objects_ordered, mark_orphan_chunks_dead, now_ms, put_extent_meta, put_object_cas, ExtentMetaPlane,
};
use super::meta_schema::{ChunkRef, GcQueueEntry, ObjectManifest};
use super::placement::{allocate_open_extent, PlacementRegistry};
use super::read_router::smart_read_range;
use super::repl_client::{
    replicated_append, replicated_seal, replicated_unlink, ReplicatedExtentCluster,
};
use super::types::{ExtentId, ExtentResult, ExtentState};

/// Default dead-byte ratio triggering cluster-wide online S3 segment compaction (`50%`).
pub const DEFAULT_COMPACT_DEAD_RATIO: f64 = 0.50;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReclaimStats {
    pub extents_reclaimed: usize,
    pub replicas_unlinked: usize,
    pub skipped_nonzero_ref: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcCompactStats {
    pub candidate_extents: usize,
    pub objects_relocated: usize,
    pub objects_cas_skipped: usize,
    pub bytes_relocated: u64,
    pub extents_reclaimed: usize,
}

/// Drain the ORkv `gc/` orphan queue: O(1) `replicated_unlink` across all replicas + drop Meta.
pub async fn drain_orphan_gc_queue(
    mp: &ExtentMetaPlane,
    cluster: &ReplicatedExtentCluster,
) -> ExtentResult<GcReclaimStats> {
    let entries = list_gc_queue(mp)?;
    let mut stats = GcReclaimStats::default();
    for entry in entries {
        let em_opt = get_extent_meta(mp, entry.extent_id)?;
        if let Some(ref em) = em_opt {
            if em.refcount > 0 {
                stats.skipped_nonzero_ref += 1;
                continue;
            }
        }
        let mut unlinked = 0usize;
        if let Some(ec) = em_opt.as_ref().and_then(|em| em.ec_stripe.as_ref()) {
            for (sh_eid, target) in &ec.shard_extents {
                unlinked += replicated_unlink(
                    cluster,
                    *sh_eid,
                    entry.epoch,
                    std::slice::from_ref(target),
                )
                .await?;
            }
        }
        unlinked +=
            replicated_unlink(cluster, entry.extent_id, entry.epoch, &entry.replicas).await?;
        complete_gc_entry(mp, entry.extent_id)?;
        stats.extents_reclaimed += 1;
        stats.replicas_unlinked += unlinked;
    }
    Ok(stats)
}

/// Online cluster-wide compaction for sealed S3 extents with `dead_bytes / size >= dead_ratio`.
///
/// Order of operations guarantees zero dangling pointers & zero lost concurrent writes:
/// 1. Copy surviving chunks into a new 3-replica compacted extent (`fdatasync` `RPO=0`).
/// 2. CAS-update each surviving `ObjectManifest` (`expected_version_id = old.version_id`);
///    concurrent overwrites are cleanly skipped without clobbering newer versions.
/// 3. Seal the new compacted extent; when the old extent's `refcount` reaches `0`,
///    enqueue `gc/` and drain O(1) `replicated_unlink` across all replicas.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactOpts<'a> {
    pub bucket: &'a str,
    pub dead_ratio_threshold: f64,
    pub rf: usize,
    pub epoch: u64,
}

pub async fn compact_dead_s3_extents(
    mp: &ExtentMetaPlane,
    cluster: &ReplicatedExtentCluster,
    placement: &PlacementRegistry,
    bucket: &str,
    dead_ratio_threshold: f64,
    rf: usize,
    epoch: u64,
) -> ExtentResult<GcCompactStats> {
    let opts = CompactOpts { bucket, dead_ratio_threshold, rf, epoch };
    compact_dead_s3_extents_with_hook(mp, cluster, placement, opts, |_| {}).await
}

/// Internal hookable compaction entry point allowing deterministic CAS-race testing (`26-1`).
pub(crate) async fn compact_dead_s3_extents_with_hook<F>(
    mp: &ExtentMetaPlane,
    cluster: &ReplicatedExtentCluster,
    placement: &PlacementRegistry,
    opts: CompactOpts<'_>,
    mut on_before_cas: F,
) -> ExtentResult<GcCompactStats>
where
    F: FnMut(&str),
{
    let CompactOpts { bucket, dead_ratio_threshold, rf, epoch } = opts;
    let all_extents = list_extent_metas(mp)?;
    let dead_set: HashSet<ExtentId> = all_extents
        .iter()
        .filter(|em| {
            let denom = (em.live_bytes + em.dead_bytes).max(em.size);
            em.state == ExtentState::Sealed
                && denom > 0
                && (em.dead_bytes as f64 / denom as f64) >= dead_ratio_threshold
        })
        .map(|em| em.extent_id)
        .collect();

    let mut stats = GcCompactStats {
        candidate_extents: dead_set.len(),
        ..GcCompactStats::default()
    };
    if dead_set.is_empty() {
        return Ok(stats);
    }

    // Collect live objects in `bucket` referencing any candidate dead extent.
    let mut live_targets: Vec<ObjectManifest> = Vec::new();
    let mut after = String::new();
    loop {
        let page = list_objects_ordered(mp, bucket, "", "", &after, 512)?;
        for obj in &page.objects {
            if obj.chunks.iter().any(|c| dead_set.contains(&c.extent_id)) {
                live_targets.push(obj.clone());
            }
        }
        if !page.truncated {
            break;
        }
        let Some(next) = page.next_after else { break; };
        after = next;
    }

    let mut created_targets: Vec<ExtentId> = Vec::new();
    if !live_targets.is_empty() {
        let mut target_ext =
            allocate_open_extent(mp, placement, rf, cluster.local_node_id, epoch)?;
        created_targets.push(target_ext.extent_id);
        let mut target_written = 32u64;
        let max_seg = cluster.cfg.segment_max_bytes;
        for old_obj in live_targets {
            let mut new_chunks = Vec::with_capacity(old_obj.chunks.len());
            let mut written_chunks = Vec::with_capacity(old_obj.chunks.len());
            let mut copied_bytes = 0u64;
            for ch in &old_obj.chunks {
                if !dead_set.contains(&ch.extent_id) {
                    new_chunks.push(ch.clone());
                    continue;
                }
                let data = smart_read_range(
                    cluster,
                    mp,
                    ch.extent_id,
                    ch.offset,
                    ch.len as usize,
                    Some(ch.crc32c),
                    &ch.replicas,
                )
                .await?;
                let frame_est = data.len() as u64 + 28;
                if target_written > 32 && target_written + frame_est > max_seg {
                    let st =
                        replicated_seal(cluster, target_ext.extent_id, epoch, &target_ext.replicas)
                            .await?;
                    if let Some(mut em) = get_extent_meta(mp, target_ext.extent_id)? {
                        em.state = ExtentState::Sealed;
                        em.size = st.len;
                        put_extent_meta(mp, &em)?;
                    }
                    target_ext =
                        allocate_open_extent(mp, placement, rf, cluster.local_node_id, epoch)?;
                    created_targets.push(target_ext.extent_id);
                }
                let required_acks = (target_ext.replicas.len() / 2) + 1;
                let sl = replicated_append(
                    cluster,
                    target_ext.extent_id,
                    epoch,
                    &data,
                    &target_ext.replicas,
                    required_acks,
                )
                .await?;
                target_written = sl.offset + u64::from(sl.len) + 4;
                copied_bytes += data.len() as u64;
                let cref = ChunkRef {
                    extent_id: sl.extent_id,
                    offset: sl.offset,
                    len: sl.len,
                    crc32c: sl.crc32c,
                    replicas: target_ext.replicas.clone(),
                };
                written_chunks.push(cref.clone());
                new_chunks.push(cref);
            }
            on_before_cas(&old_obj.key);
            let updated = ObjectManifest {
                chunks: new_chunks,
                ..old_obj.clone()
            };
            match put_object_cas(mp, bucket, updated, Some(old_obj.version_id)) {
                Ok(_) => {
                    stats.objects_relocated += 1;
                    stats.bytes_relocated += copied_bytes;
                }
                Err(_) => {
                    stats.objects_cas_skipped += 1;
                    mark_orphan_chunks_dead(mp, &written_chunks)?;
                }
            }
        }
        let st = replicated_seal(cluster, target_ext.extent_id, epoch, &target_ext.replicas).await?;
        if let Some(mut em) = get_extent_meta(mp, target_ext.extent_id)? {
            em.state = ExtentState::Sealed;
            em.size = st.len;
            put_extent_meta(mp, &em)?;
        }
    }

    // Reclaim any newly-created compaction target whose objects were all CAS-skipped (refcount == 0).
    for tid in created_targets {
        if let Some(mut em) = get_extent_meta(mp, tid)? {
            if em.refcount == 0 {
                em.state = ExtentState::Deleting;
                put_extent_meta(mp, &em)?;
                enqueue_gc(
                    mp,
                    &GcQueueEntry {
                        extent_id: tid,
                        epoch: em.epoch,
                        replicas: em.replicas.clone(),
                        enqueued_ms: now_ms(),
                        reason: "s3_compaction_cas_orphan".into(),
                    },
                )?;
            }
        }
    }

    // Enqueue any candidate extent whose refcount is now 0, then drain O(1) unlink across replicas.
    for eid in dead_set {
        if let Some(em) = get_extent_meta(mp, eid)? {
            if em.refcount == 0 {
                enqueue_gc(
                    mp,
                    &GcQueueEntry {
                        extent_id: eid,
                        epoch: em.epoch,
                        replicas: em.replicas.clone(),
                        enqueued_ms: now_ms(),
                        reason: "s3_compaction_reclaimed".into(),
                    },
                )?;
            }
        }
    }
    let reclaimed = drain_orphan_gc_queue(mp, cluster).await?;
    stats.extents_reclaimed = reclaimed.extents_reclaimed;
    Ok(stats)
}
