//! Participant 2PC Decide execution & columnar post-apply (`32-3` split from `participant.rs`).

use crate::sql::storage::row;
use crate::store::{ops, Store, WriteBatch};

use super::super::now_secs;
use super::*;

/// Post-durability columnar registry/file cleanup for [`decide_elr_stage`].
pub struct DecidePostApply {
    pub commit_ts: u64,
    pub live_metas: Vec<crate::sql::columnar::meta::SegmentMeta>,
    pub abort_segments: Vec<(u32, u64, String)>,
}

/// Apply columnar registry & file mutations ONLY AFTER the durable batch succeeds.
pub fn apply_decide_post(
    dir: &std::path::Path,
    registry: &crate::sql::columnar::Registry,
    post: DecidePostApply,
) -> u64 {
    for meta in &post.live_metas {
        registry.insert(meta);
    }
    for (table_id, segment_id, file) in post.abort_segments {
        registry.remove(table_id, &[segment_id]);
        if crate::utils::safe_single_filename(&file) && file.ends_with(".col") {
            let _ = std::fs::remove_file(dir.join(&file));
        }
    }
    post.commit_ts
}

pub fn decide(
    store: &Store,
    dir: &std::path::Path,
    registry: &crate::sql::columnar::Registry,
    txn_id: &str,
    bind: &str,
    commit: bool,
    index_ops: &[WireOp],
) -> Result<u64, String> {
    let (post, batch) = decide_build_batch(store, txn_id, bind, commit, index_ops, None)?;
    ops::batch_write(store, batch)?;
    Ok(apply_decide_post(dir, registry, post))
}

/// Stage-A ELR variant of [`decide`]: builds and stages the flip/index/outcome batch
/// under striped latches; caller drops latches, awaits [`await_staged`] (`RPO=0`),
/// and ONLY THEN calls [`apply_decide_post`] and advances `sql_ts`.
pub fn decide_elr_stage(
    store: &Store,
    txn_id: &str,
    bind: &str,
    commit: bool,
    index_ops: &[WireOp],
) -> Result<(DecidePostApply, StagedBatch), String> {
    let (post, batch) = decide_build_batch(store, txn_id, bind, commit, index_ops, None)?;
    let staged = stage_or_write(store, batch)?;
    Ok((post, staged))
}

/// Atomic coordinator-side combined `sql2pc_out` + local participant `Decide` (`21-1`):
/// merges the full multi-participant `OutcomeRecord` with the coordinator's own
/// prepared-row flips and marker removal into ONE `WriteBatch` + ONE `fdatasync`,
/// strictly preserving `sql2pc_out` durability BEFORE any remote `Decide` leaves the node.
pub fn decide_coordinator_elr_stage(
    store: &Store,
    txn_id: &str,
    bind: &str,
    commit: bool,
    own_ops: &[WireOp],
    all_index_ops: BTreeMap<String, Vec<WireOp>>,
) -> Result<(DecidePostApply, StagedBatch), String> {
    let (post, batch) =
        decide_build_batch(store, txn_id, bind, commit, own_ops, Some(all_index_ops))?;
    let staged = stage_or_write(store, batch)?;
    Ok((post, staged))
}

fn decide_build_batch(
    store: &Store,
    txn_id: &str,
    bind: &str,
    commit: bool,
    index_ops: &[WireOp],
    coord_all_ops: Option<BTreeMap<String, Vec<WireOp>>>,
) -> Result<(DecidePostApply, WriteBatch), String> {
    let marker = read_marker(store, txn_id);
    let mut batch = WriteBatch::default();
    // Highest version ts this decision makes visible (0 when this node
    // staged no rows): the caller raises its read point to it.
    let mut hi = marker.as_ref().map(|m| m.commit_ts).unwrap_or(0);
    let mut live_metas: Vec<crate::sql::columnar::meta::SegmentMeta> = Vec::new();
    let mut abort_segments: Vec<(u32, u64, String)> = Vec::new();
    if commit {
        if let Some(m) = &marker {
            for key in &m.keys {
                if crate::sql::columnar::meta::parse_meta_key(key).is_some() {
                    if let Some(v) = ops::get_physical(store, key)? {
                        if let Ok(mut meta) = crate::sql::columnar::meta::decode_meta(&v) {
                            hi = hi.max(meta.commit_ts);
                            if meta.state == crate::sql::columnar::meta::SegmentState::Prepared {
                                meta.state = crate::sql::columnar::meta::SegmentState::Live;
                                if let Ok(enc) = crate::sql::columnar::meta::encode_meta(&meta) {
                                    batch.put(key, enc);
                                }
                            }
                            live_metas.push(meta);
                        }
                    }
                    continue;
                }
                if let Some(v) = ops::get_physical(store, key)? {
                    if row::is_prepared(&v) {
                        let mut final_v = v;
                        final_v[0] = row::final_header(&final_v);
                        batch.put(key, final_v);
                        if let Some((.., ts)) = row::parse_version_key(key) {
                            hi = hi.max(ts);
                        }
                    }
                }
            }
            for key in &m.delete_on_commit {
                batch.delete(key);
            }
        }
        for (key, val) in index_ops {
            let kind = if let Some((k, ..)) = crate::sql::index::keys::parse_index_key(key) {
                Some(k)
            } else {
                let Some(plen) = crate::ds::expire::slot_prefix_len(key) else {
                    return Err("invalid index_op key prefix".to_string());
                };
                key.get(plen).copied()
            };
            if kind != Some(crate::sql::storage::codec::KIND_SQL_INDEX)
                && kind != Some(crate::sql::storage::codec::KIND_SQL_UNIQUE_INDEX)
            {
                return Err("invalid index_op key kind".to_string());
            }
            match val {
                Some(v) => batch.put(key, v),
                None => batch.delete(key),
            }
        }
    } else if let Some(m) = &marker {
        for key in &m.keys {
            if let Some((table_id, segment_id)) = crate::sql::columnar::meta::parse_meta_key(key) {
                if let Ok(Some(v)) = ops::get_physical(store, key) {
                    if let Ok(meta) = crate::sql::columnar::meta::decode_meta(&v) {
                        abort_segments.push((table_id, segment_id, meta.file));
                    }
                }
            }
            batch.delete(key);
        }
        for (key, old_val) in &m.restore_on_abort {
            batch.put(key, old_val);
        }
    }
    batch.delete(marker_key(txn_id));
    // Preserve any existing coordinator-written per-participant `index_ops` map
    // so applying the coordinator's own slice never wipes sibling participants'
    // index ops needed for `/sql2pc/status` crash recovery!
    let mut merged_index_ops = match coord_all_ops {
        Some(all_ops) => all_ops,
        None => read_outcome(store, txn_id)
            .filter(|prev| prev.commit == commit)
            .map(|prev| prev.index_ops)
            .unwrap_or_default(),
    };
    if commit {
        merged_index_ops.insert(bind.to_string(), index_ops.to_vec());
    } else {
        merged_index_ops.clear();
    }
    let rec = OutcomeRecord {
        commit,
        commit_ts: marker.as_ref().map(|m| m.commit_ts).unwrap_or(0),
        written_at: now_secs(),
        index_ops: merged_index_ops,
        own_ops: index_ops.to_vec(),
    };
    batch.put(
        outcome_key(txn_id),
        serde_json::to_vec(&rec).map_err(|e| e.to_string())?,
    );
    // Same-batch ts floor, only when this decision made something
    // visible: hi == 0 means the node had no marker (idempotent replay
    // or a foreign txn) and the batch is bookkeeping only -- stamping 0
    // would regress the persisted floor below earlier commits.
    if commit && hi > 0 {
        crate::sql::tx::floor::stamp(&mut batch, hi);
    }
    Ok((
        DecidePostApply {
            commit_ts: hi,
            live_metas,
            abort_segments,
        },
        batch,
    ))
}


