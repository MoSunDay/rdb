//! Cluster-wide Extent GC: parallel O(1) orphan unlink & batched online `>= 50%` compaction (`22-2` / `27-2`).
//!
//! Strict crash-safe zero-dangling-pointer order (`RPO=0`):
//! 1. Bounded concurrent prefetch (`buffer_unordered(8)`, window payload `<= 4 MiB`) via `smart_read_range`
//!    (supports local fast read, replica failover, and RS(4,2)/RS(6,3) EC transparent read).
//! 2. Contiguous `<= 4 MiB` `OP_APPEND_BATCH_AT` wave writes into compacted targets (`FLAG_NO_SYNC` on
//!    intermediate waves, fused `FLAG_SEAL_AFTER` `fdatasync` + `Sealed` on final wave) + commit sealed `ExtentMeta`.
//! 3. Batched atomic CAS manifest switch (`put_objects_cas_batch` via `MetaWriteCoalescer` 1-wave group commit)
//!    preserving strict `expected_version_id` anti-clobber protection and batch orphan-chunk dead-byte accounting.
//! 4. Batched `enqueue_gc_batch` + parallel `join_all` `drain_orphan_gc_queue` across all EC shards & replicas.

use std::collections::HashSet;

use futures::future::join_all;
use futures::stream::{self, StreamExt};

use super::meta_plane::{
    complete_gc_entries_batch, enqueue_gc_batch, get_extent_meta, list_extent_metas,
    list_gc_queue, list_objects_ordered, mark_orphan_chunks_dead, now_ms, put_extent_meta,
    put_objects_cas_batch, ExtentMetaPlane,
};
use super::meta_schema::{ChunkRef, ExtentMeta, GcQueueEntry, ObjectManifest};
use super::placement::{plan_new_extent, PlacementRegistry};
use super::read_router::smart_read_range;
use super::repl_client::{
    replicated_append_prebuilt_batch_ret, replicated_unlink, ReplicatedExtentCluster,
};
use super::repl_proto::BATCH_WIRE_PREFIX_LEN;
use super::segment_codec::{encode_chunk_header, CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN, FILE_HEADER_LEN};
use super::types::{extent_crc32c, ExtentId, ExtentResult, ExtentState, ReplicaTarget};

/// Default dead-byte ratio triggering cluster-wide online S3 segment compaction (`50%`).
pub const DEFAULT_COMPACT_DEAD_RATIO: f64 = 0.50;
/// Maximum in-flight relocation window payload bytes (`<= 4 MiB`, keeping framed wave `<= 4.5 MiB`).
const GC_WAVE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Bounded concurrent chunk prefetch fanout via `smart_read_range`.
const GC_PREFETCH_CONCURRENCY: usize = 8;
/// Bounded parallel unlink fanout across orphan extents & EC shards.
const GC_UNLINK_CONCURRENCY: usize = 32;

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

/// Drain the ORkv `gc/` orphan queue: parallel `replicated_unlink` across all EC shards & replicas +
/// single atomic `complete_gc_entries_batch` ORkv WriteBatch (`27-2`).
pub async fn drain_orphan_gc_queue(
    mp: &ExtentMetaPlane,
    cluster: &ReplicatedExtentCluster,
) -> ExtentResult<GcReclaimStats> {
    let entries = list_gc_queue(mp)?;
    let mut stats = GcReclaimStats::default();
    if entries.is_empty() {
        return Ok(stats);
    }

    let mut ready_eids: Vec<ExtentId> = Vec::with_capacity(entries.len());
    let mut unlink_jobs: Vec<(ExtentId, u64, Vec<ReplicaTarget>)> = Vec::new();
    for entry in entries {
        let em_opt = get_extent_meta(mp, entry.extent_id)?;
        if let Some(ref em) = em_opt {
            if em.refcount > 0 {
                stats.skipped_nonzero_ref += 1;
                continue;
            }
        }
        if let Some(ec) = em_opt.as_ref().and_then(|em| em.ec_stripe.as_ref()) {
            for (sh_eid, target) in &ec.shard_extents {
                unlink_jobs.push((*sh_eid, entry.epoch, vec![target.clone()]));
            }
        }
        unlink_jobs.push((entry.extent_id, entry.epoch, entry.replicas));
        ready_eids.push(entry.extent_id);
    }
    if ready_eids.is_empty() {
        return Ok(stats);
    }

    for batch in unlink_jobs.chunks(GC_UNLINK_CONCURRENCY) {
        let unlink_results = join_all(
            batch.iter().map(|(eid, ep, reps)| replicated_unlink(cluster, *eid, *ep, reps)),
        )
        .await;
        for r in unlink_results {
            stats.replicas_unlinked += r?;
        }
    }
    complete_gc_entries_batch(mp, &ready_eids)?;
    stats.extents_reclaimed = ready_eids.len();
    Ok(stats)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactOpts<'a> {
    pub bucket: &'a str,
    pub dead_ratio_threshold: f64,
    pub rf: usize,
    pub epoch: u64,
}

/// Online cluster-wide compaction for sealed S3 extents with `dead_bytes / size >= dead_ratio`.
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

struct RelocWork {
    obj_idx: usize,
    chunk_idx: usize,
    chunk: ChunkRef,
    frame_est: u64,
}

struct WavePlan {
    target_idx: usize,
    seal_after: bool,
    items: Vec<RelocWork>,
}

struct ObjRelocState {
    old: ObjectManifest,
    new_chunks: Vec<Option<ChunkRef>>,
    written_chunks: Vec<ChunkRef>,
    copied_bytes: u64,
    remaining_dead: usize,
}

fn plan_relocation_waves(
    live_targets: &[ObjectManifest],
    dead_set: &HashSet<ExtentId>,
    max_seg: u64,
) -> (Vec<ObjRelocState>, Vec<WavePlan>, usize) {
    let mut states = Vec::with_capacity(live_targets.len());
    let mut flat: Vec<RelocWork> = Vec::new();
    for (oi, obj) in live_targets.iter().enumerate() {
        let mut new_chunks = vec![None; obj.chunks.len()];
        let mut rem = 0usize;
        for (ci, ch) in obj.chunks.iter().enumerate() {
            if dead_set.contains(&ch.extent_id) {
                rem += 1;
                let frame_est = u64::from(ch.len) + (CHUNK_HEADER_LEN + CHUNK_TRAILER_LEN) as u64;
                flat.push(RelocWork { obj_idx: oi, chunk_idx: ci, chunk: ch.clone(), frame_est });
            } else {
                new_chunks[ci] = Some(ch.clone());
            }
        }
        states.push(ObjRelocState {
            old: obj.clone(),
            new_chunks,
            written_chunks: Vec::with_capacity(rem),
            copied_bytes: 0,
            remaining_dead: rem,
        });
    }

    let mut waves: Vec<WavePlan> = Vec::new();
    if flat.is_empty() {
        return (states, waves, 0);
    }

    let mut target_idx = 0usize;
    let mut target_written = FILE_HEADER_LEN;
    let mut cur_wave_bytes = 0usize;
    let mut cur_items: Vec<RelocWork> = Vec::new();

    for work in flat {
        let est_usize = work.frame_est as usize;
        // Rotate compacted target extent if adding this chunk exceeds segment_max_bytes.
        if target_written > FILE_HEADER_LEN && target_written + work.frame_est > max_seg {
            if !cur_items.is_empty() {
                waves.push(WavePlan { target_idx, seal_after: true, items: std::mem::take(&mut cur_items) });
            } else if let Some(last) = waves.last_mut() {
                last.seal_after = true;
            }
            target_idx += 1;
            target_written = FILE_HEADER_LEN;
            cur_wave_bytes = 0;
        } else if !cur_items.is_empty() && cur_wave_bytes + est_usize > GC_WAVE_MAX_BYTES {
            waves.push(WavePlan { target_idx, seal_after: false, items: std::mem::take(&mut cur_items) });
            cur_wave_bytes = 0;
        }
        target_written += work.frame_est;
        cur_wave_bytes += est_usize;
        cur_items.push(work);
    }
    if !cur_items.is_empty() {
        waves.push(WavePlan { target_idx, seal_after: true, items: cur_items });
    } else if let Some(last) = waves.last_mut() {
        last.seal_after = true;
    }
    (states, waves, target_idx + 1)
}

fn flush_completed_cas<F>(
    mp: &ExtentMetaPlane,
    bucket: &str,
    states: &mut [ObjRelocState],
    ready_indices: &mut Vec<usize>,
    on_before_cas: &mut F,
    stats: &mut GcCompactStats,
) -> ExtentResult<()>
where
    F: FnMut(&str),
{
    if ready_indices.is_empty() {
        return Ok(());
    }
    let indices = std::mem::take(ready_indices);
    let mut updates: Vec<(ObjectManifest, Option<u64>)> = Vec::with_capacity(indices.len());
    for &oi in &indices {
        let st = &states[oi];
        on_before_cas(&st.old.key);
        let chunks: Vec<ChunkRef> = st.new_chunks.iter().filter_map(Clone::clone).collect();
        updates.push((ObjectManifest { chunks, ..st.old.clone() }, Some(st.old.version_id)));
    }
    let results = put_objects_cas_batch(mp, bucket, updates)?;
    let mut orphan_chunks: Vec<ChunkRef> = Vec::new();
    for (oi, res) in indices.into_iter().zip(results) {
        let st = &mut states[oi];
        match res {
            Ok(_) => {
                stats.objects_relocated += 1;
                stats.bytes_relocated += st.copied_bytes;
            }
            Err(_) => {
                stats.objects_cas_skipped += 1;
                orphan_chunks.append(&mut st.written_chunks);
            }
        }
    }
    if !orphan_chunks.is_empty() {
        mark_orphan_chunks_dead(mp, &orphan_chunks)?;
    }
    Ok(())
}

/// Internal hookable compaction entry point allowing deterministic CAS-race testing (`26-1` / `27-2`).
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

    let mut stats = GcCompactStats { candidate_extents: dead_set.len(), ..GcCompactStats::default() };
    if dead_set.is_empty() {
        return Ok(stats);
    }

    let mut live_targets: Vec<ObjectManifest> = Vec::new();
    let mut after = String::new();
    loop {
        let page = list_objects_ordered(mp, bucket, "", "", &after, 512)?;
        for obj in &page.objects {
            if obj.chunks.iter().any(|c| dead_set.contains(&c.extent_id)) {
                live_targets.push(obj.clone());
            }
        }
        if !page.truncated { break; }
        let Some(next) = page.next_after else { break; };
        after = next;
    }

    let (mut states, waves, num_targets) = plan_relocation_waves(&live_targets, &dead_set, cluster.cfg.segment_max_bytes);
    let mut created_targets: Vec<ExtentId> = Vec::with_capacity(num_targets);
    let mut target_metas: Vec<Option<ExtentMeta>> = vec![None; num_targets];
    let mut target_sizes: Vec<u64> = vec![FILE_HEADER_LEN; num_targets];
    let mut wire = Vec::new();
    let mut ready_for_cas: Vec<usize> = Vec::new();

    for wave in waves {
        let tidx = wave.target_idx;
        if target_metas[tidx].is_none() {
            let em = plan_new_extent(mp, placement, rf, cluster.local_node_id, epoch)?;
            created_targets.push(em.extent_id);
            target_metas[tidx] = Some(em);
        }
        let target_ext = match target_metas[tidx].as_ref() {
            Some(em) => em.clone(),
            None => continue,
        };

        // 1. Bounded concurrent prefetch (`buffer_unordered(8)`, window payload <= 4 MiB).
        let items_ref = &wave.items;
        let prefetched: Vec<ExtentResult<(usize, Vec<u8>)>> = stream::iter(0..items_ref.len())
            .map(|wi| async move {
                let ch = &items_ref[wi].chunk;
                let bytes = smart_read_range(
                    cluster, mp, ch.extent_id, ch.offset,
                    ch.len as usize, Some(ch.crc32c), &ch.replicas,
                ).await?;
                Ok((wi, bytes))
            })
            .buffer_unordered(GC_PREFETCH_CONCURRENCY)
            .collect()
            .await;

        let mut ordered_blobs: Vec<Vec<u8>> = vec![Vec::new(); wave.items.len()];
        let mut total_wire_len = BATCH_WIRE_PREFIX_LEN;
        for res in prefetched {
            let (wi, bytes) = res?;
            total_wire_len += CHUNK_HEADER_LEN + bytes.len() + CHUNK_TRAILER_LEN;
            ordered_blobs[wi] = bytes;
        }

        // 2. Pack contiguous `OP_APPEND_BATCH_AT` wave & replicate (fused seal_after on final wave of target).
        wire.clear();
        if wire.capacity() < total_wire_len + 4 {
            wire.reserve(total_wire_len + 4);
        }
        wire.resize(BATCH_WIRE_PREFIX_LEN, 0);
        let mut lens = Vec::with_capacity(wave.items.len());
        let mut crcs = Vec::with_capacity(wave.items.len());
        for (item, data) in wave.items.iter().zip(ordered_blobs.iter()) {
            let pcrc = item.chunk.crc32c;
            let chdr = encode_chunk_header(epoch, data.len() as u32, pcrc);
            let hcrc = extent_crc32c(&chdr);
            wire.extend_from_slice(&chdr);
            wire.extend_from_slice(data);
            wire.extend_from_slice(&hcrc.to_le_bytes());
            lens.push(data.len() as u32);
            crcs.push(pcrc);
        }
        drop(ordered_blobs);

        let required_acks = (target_ext.replicas.len() / 2) + 1;
        let (res, rec) = replicated_append_prebuilt_batch_ret(
            cluster, target_ext.extent_id, epoch, std::mem::take(&mut wire),
            &lens, &crcs, &target_ext.replicas, required_acks, wave.seal_after, wave.seal_after,
        ).await;
        wire = rec;
        let slices = res?;

        for (item, sl) in wave.items.iter().zip(slices) {
            target_sizes[tidx] = target_sizes[tidx].max(sl.offset + u64::from(sl.len) + CHUNK_TRAILER_LEN as u64);
            let cref = ChunkRef {
                extent_id: sl.extent_id, offset: sl.offset, len: sl.len,
                crc32c: sl.crc32c, replicas: target_ext.replicas.clone(),
            };
            let st = &mut states[item.obj_idx];
            st.copied_bytes += u64::from(sl.len);
            st.written_chunks.push(cref.clone());
            st.new_chunks[item.chunk_idx] = Some(cref);
            st.remaining_dead = st.remaining_dead.saturating_sub(1);
            if st.remaining_dead == 0 {
                ready_for_cas.push(item.obj_idx);
            }
        }

        // 3. Target is now fdatasync+Sealed on disk -> commit sealed ExtentMeta, then batch-CAS all completed objects!
        if wave.seal_after {
            let mut sealed_em = target_ext;
            sealed_em.state = ExtentState::Sealed;
            sealed_em.size = target_sizes[tidx];
            put_extent_meta(mp, &sealed_em)?;
            flush_completed_cas(mp, bucket, &mut states, &mut ready_for_cas, &mut on_before_cas, &mut stats)?;
        }
    }

    // 4. Batch-enqueue all refcount==0 orphan targets & reclaimed dead extents in 1 atomic WriteBatch.
    let mut del_metas: Vec<ExtentMeta> = Vec::new();
    let mut gc_entries: Vec<GcQueueEntry> = Vec::new();
    let ts = now_ms();
    for tid in created_targets {
        if let Some(mut em) = get_extent_meta(mp, tid)? {
            if em.refcount == 0 {
                em.state = ExtentState::Deleting;
                gc_entries.push(GcQueueEntry {
                    extent_id: tid, epoch: em.epoch, replicas: em.replicas.clone(),
                    enqueued_ms: ts, reason: "s3_compaction_cas_orphan".into(),
                });
                del_metas.push(em);
            }
        }
    }
    for eid in dead_set {
        if let Some(em) = get_extent_meta(mp, eid)? {
            if em.refcount == 0 {
                gc_entries.push(GcQueueEntry {
                    extent_id: eid, epoch: em.epoch, replicas: em.replicas.clone(),
                    enqueued_ms: ts, reason: "s3_compaction_reclaimed".into(),
                });
            }
        }
    }
    enqueue_gc_batch(mp, &del_metas, &gc_entries)?;

    let reclaimed = drain_orphan_gc_queue(mp, cluster).await?;
    stats.extents_reclaimed = reclaimed.extents_reclaimed;
    Ok(stats)
}
