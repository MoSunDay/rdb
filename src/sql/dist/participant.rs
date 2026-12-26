//! Participant logic of the SQL 2PC: pure functions over the store,
//! no in-memory txn state. All 2PC state is RocksDB:
//!
//! - prepared row versions (header 0x02 values under their final
//!   version keys) and unique reservations, written by one atomic
//!   Prepare batch together with an in-doubt marker;
//! - a local outcome record per decided txn (`sql2pc_out/<id>`),
//!   written atomically WITH the decision application so a restart
//!   never re-asks about a txn this node already finished.
//!
//! Every batch here is idempotent: a retried Prepare re-stages the
//! same bytes, a retried Decide finds the marker gone (already
//! applied) and just re-records the outcome.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::store::WriteBatch;
use serde::{Deserialize, Serialize};

use super::proto::{Entry, EntryKind, Outcome, WireOp};
use super::{now_secs, LEASE_SECS};
use crate::sql::storage::row;
use crate::store::{ops, Store};

/// In-doubt marker prefix (plain key, outside every slot prefix).
pub const MARKER_PREFIX: &str = "sql2pc/";
/// Local outcome record prefix (coordinator AND participants).
pub const OUTCOME_PREFIX: &str = "sql2pc_out/";

/// Marker payload: everything recovery needs to finish or abort.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Marker {
    /// Coordinator HTTP address (`/sql2pc/status`).
    pub coordinator: String,
    pub read_ts: u64,
    pub commit_ts: u64,
    /// Wall-clock seconds at prepare time (lease base).
    pub started_at: u64,
    /// Every key the prepare batch staged (rows + newly-claimed unique entries
    /// + segment metas): deleted on Abort.
    pub keys: Vec<Vec<u8>>,
    /// Live `0x22` unique keys whose deletion is deferred until Decide(commit)
    /// so an Abort never drops a surviving row's unique constraint.
    #[serde(default)]
    pub delete_on_commit: Vec<Vec<u8>>,
    /// Live `0x22` unique keys overwritten during Prepare by a same-batch
    /// `UniqueDel` + `UniquePut` swap: restored to their prior owner on Abort.
    #[serde(default)]
    pub restore_on_abort: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Outcome payload. Both roles map index ops per node: the
/// coordinator's copy carries every participant's slice (so recovery
/// answers can finish a lost Decide); a participant's copy carries its
/// own slice under its bind (so status answers serve per-node ops
/// without ever leaking another node's slice). `own_ops` is
/// local-replay-only state: this node's slice on a participant.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OutcomeRecord {
    pub commit: bool,
    pub commit_ts: u64,
    pub written_at: u64,
    /// RESP address -> that node's index ops (coordinator copy).
    #[serde(default)]
    pub index_ops: BTreeMap<String, Vec<WireOp>>,
    /// This node's own index ops (participant copy).
    #[serde(default)]
    pub own_ops: Vec<WireOp>,
}

pub fn marker_key(txn_id: &str) -> Vec<u8> {
    format!("{MARKER_PREFIX}{txn_id}").into_bytes()
}

pub fn outcome_key(txn_id: &str) -> Vec<u8> {
    format!("{OUTCOME_PREFIX}{txn_id}").into_bytes()
}

pub fn read_marker(store: &Store, txn_id: &str) -> Option<Marker> {
    ops::get_physical(store, &marker_key(txn_id))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
}

pub fn read_outcome(store: &Store, txn_id: &str) -> Option<OutcomeRecord> {
    ops::get_physical(store, &outcome_key(txn_id))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
}

/// Whether `marker` may be aborted without asking anyone: its lease
/// has fully expired.
pub fn lease_expired(m: &Marker) -> bool {
    now_secs().saturating_sub(m.started_at) > LEASE_SECS
}

/// PREPARE verdict: `No` carries the veto reason (a `conflict:` /
/// `dup:` prefixed string the coordinator maps to a client error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Vote {
    Yes,
    No(String),
}

/// Extract the conflicting commit's ts from a `conflict:` veto reason
/// (the format written by `vote`: "... committed at ts N after read ts
/// R"). A veto proves the coordinator's read point lags a decided
/// commit; the coordinator folds N into its timestamp oracle so the
/// client's retry pins a snapshot above the row that vetoed it instead
/// of re-pinning the same lagging view and vetoing forever.
pub fn conflict_ts(reason: &str) -> Option<u64> {
    const TAG: &str = "committed at ts ";
    let rest = reason.split_once(TAG)?.1;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// PREPARE: validate every entry, then stage one atomic batch.
///
/// Veto reasons are prefixed strings the coordinator maps to client
/// errors: `conflict:` -> 1213, `dup:` -> 1062. A columnar segment is
/// vetoed (`schema mismatch ...`) when the local catalog disagrees.
/// Handle returned by Stage A of ORkv Aether ELR group-commit (`21-1`).
/// When `inner` is `Some`, Stage B (`await_staged`) MUST complete `fdatasync`
/// before any `Vote::Yes`, `Decide` broadcast, or `Resp::Ack` leaves the node.
pub struct StagedBatch {
    #[cfg(feature = "backend-orkv")]
    inner: Option<orkv_lsm::write::StagedWrite>,
}

impl StagedBatch {
    pub fn none() -> Self {
        Self {
            #[cfg(feature = "backend-orkv")]
            inner: None,
        }
    }
}

/// Per-store active 2PC scope guard so ELR coalesces ONLY concurrent ops on the
/// same store (`0us` wait at `c=1`).
pub struct ElrScope {
    #[cfg(feature = "backend-orkv")]
    _inner: crate::sql::tx::group_commit_elr::StoreElrScope,
}

pub fn enter_elr_scope(store: &Arc<Store>) -> ElrScope {
    ElrScope {
        #[cfg(feature = "backend-orkv")]
        _inner: crate::sql::tx::group_commit_elr::enter_store_elr_scope(store),
    }
}

fn stage_or_write(store: &Store, batch: WriteBatch) -> Result<StagedBatch, String> {
    if batch.is_empty() {
        return Ok(StagedBatch::none());
    }
    #[cfg(feature = "backend-orkv")]
    #[allow(irrefutable_let_patterns)]
    if let Store::Orkv(orkv) = store {
        if crate::store::orkv_store::open_sync_mode(orkv) == crate::store::SyncMode::Full
            && !crate::store::orkv_store::has_write_dispatcher(orkv)
        {
            if let Some(staged) = crate::store::orkv_store::stage_batch_elr(orkv, batch)? {
                return Ok(StagedBatch { inner: Some(staged) });
            }
            return Ok(StagedBatch::none());
        }
    }
    ops::batch_write(store, batch)?;
    Ok(StagedBatch::none())
}

/// Stage B durability barrier (`fdatasync`, `RPO=0`) coalesced across concurrent 2PC tasks.
pub async fn await_staged(store: Arc<Store>, staged: StagedBatch) -> Result<(), String> {
    #[cfg(feature = "backend-orkv")]
    if let Some(s) = staged.inner {
        crate::sql::tx::group_commit_elr::wait_elr_durable(store, s).await?;
        return Ok(());
    }
    #[cfg(not(feature = "backend-orkv"))]
    let _ = (store, staged);
    Ok(())
}

/// Persist an arbitrary 2PC batch (`sql2pc_out/<txn_id>`, etc.) with strict `RPO=0`
/// ELR group-commit when backed by `SyncMode::Full` ORkv.
pub async fn persist_batch_elr(store: Arc<Store>, batch: WriteBatch) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }
    let _scope = enter_elr_scope(&store);
    let staged = stage_or_write(&store, batch)?;
    await_staged(store, staged).await
}

#[allow(clippy::too_many_arguments)]
pub fn vote(
    store: &Store,
    raft: &std::sync::RwLock<crate::state::RaftState>,
    dir: &std::path::Path,
    txn_id: &str,
    coordinator: &str,
    commit_ts: u64,
    read_ts: u64,
    entries: &[Entry],
    segments: &[crate::sql::columnar::commit::PendingSegment],
) -> Result<Vote, String> {
    match vote_build_batch(
        store,
        raft,
        dir,
        txn_id,
        coordinator,
        commit_ts,
        read_ts,
        entries,
        segments,
    )? {
        (Vote::Yes, Some(batch)) => ops::batch_write(store, batch).map(|_| Vote::Yes),
        (v, _) => Ok(v),
    }
}

/// Stage-A ELR variant of [`vote`]: validates and stages into memtable/WAL buffer
/// under the caller's striped latch, returning [`StagedBatch`] for outside-latch
/// coalesced `fdatasync` before returning `Vote::Yes` over the wire (`RPO=0`).
#[allow(clippy::too_many_arguments)]
pub fn vote_elr_stage(
    store: &Store,
    raft: &std::sync::RwLock<crate::state::RaftState>,
    dir: &std::path::Path,
    txn_id: &str,
    coordinator: &str,
    commit_ts: u64,
    read_ts: u64,
    entries: &[Entry],
    segments: &[crate::sql::columnar::commit::PendingSegment],
) -> Result<(Vote, StagedBatch), String> {
    match vote_build_batch(
        store,
        raft,
        dir,
        txn_id,
        coordinator,
        commit_ts,
        read_ts,
        entries,
        segments,
    )? {
        (Vote::Yes, Some(batch)) => Ok((Vote::Yes, stage_or_write(store, batch)?)),
        (v, _) => Ok((v, StagedBatch::none())),
    }
}

#[allow(clippy::too_many_arguments)] // explicit handles beat a param struct here
fn vote_build_batch(
    store: &Store,
    raft: &std::sync::RwLock<crate::state::RaftState>,
    dir: &std::path::Path,
    txn_id: &str,
    coordinator: &str,
    commit_ts: u64,
    read_ts: u64,
    entries: &[Entry],
    segments: &[crate::sql::columnar::commit::PendingSegment],
) -> Result<(Vote, Option<WriteBatch>), String> {
    // Unique-entry validation mirrors the local `check_unique`: keys
    // this batch VACATES (UniqueDel) are exempt from the store check
    // (their on-disk owner is leaving in the same batch, e.g. a value
    // swap between two rows of one UPDATE), and two different pks
    // claiming the SAME key inside this batch are a duplicate.
    let vacated: BTreeSet<&[u8]> = entries
        .iter()
        .filter(|e| e.kind == EntryKind::UniqueDel)
        .map(|e| e.key.as_slice())
        .collect();
    let mut claimed: BTreeMap<&[u8], &[u8]> = BTreeMap::new();
    for e in entries {
        match e.kind {
            EntryKind::RowPrepared => {
                let Some((_slot, table_id, pk, ts)) = row::parse_version_key(&e.key) else {
                    return Err("conflict: unparsable row key".into());
                };
                let pn =
                    if crate::storage_port::keyspace::parse_ordered_row_key_ref(&e.key).is_some() {
                        let pfx = crate::storage_port::keyspace::ordered_pk_prefix(table_id, &pk);
                        crate::sql::tx::session::newest_version_ts_at_prefix(store, &pfx)?
                    } else {
                        crate::sql::tx::session::newest_version_ts(store, table_id, &pk)?
                    };
                if let Some(n) = pn {
                    // `n == commit_ts` with a prepared value = our own
                    // retried prepare (the ts range is globally unique,
                    // nobody else can own that ts).
                    let own_retry = n == commit_ts || n == ts;
                    if n > read_ts && !own_retry {
                        return Ok((Vote::No(format!(
                            "conflict: write-write conflict on row committed at ts {n} \
                             after read ts {read_ts}"
                        )), None));
                    }
                }
            }
            EntryKind::UniquePut => {
                if let Some(first) = claimed.get(e.key.as_slice()) {
                    if *first != e.value.as_slice() {
                        return Ok((Vote::No(
                            "dup: unique value already owned by another row".to_string(),
                        ), None));
                    }
                } else {
                    claimed.insert(e.key.as_slice(), e.value.as_slice());
                }
                if vacated.contains(e.key.as_slice()) {
                    continue; // the batch itself removes the old owner
                }
                if let Some(owner) = ops::get_physical(store, &e.key)?.filter(|v| !v.is_empty()) {
                    if owner != e.value {
                        return Ok((Vote::No(
                            "dup: unique value already owned by another row".to_string(),
                        ), None));
                    }
                }
            }
            EntryKind::UniqueDel => {}
        }
    }
    // Validate coordinator against registered cluster nodes when the
    // registry is populated (prevents SSRF token-exfiltration via forged
    // coordinator addresses on recovery).
    if !coordinator.is_empty() {
        let reg = {
            let guard = raft
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::sql::tx::nodes::parse_registry(&crate::state::raft_get(
                &guard,
                crate::sql::tx::nodes::SQL_NODES_KEY,
            ))
        };
        if !reg.is_empty() && !reg.values().any(|b| b.http == coordinator) {
            return Ok((Vote::No(format!(
                "error: unknown coordinator '{coordinator}'"
            )), None));
        }
    }
    // Validate physical key prefix & kind for every staged entry (both
    // slot-free OrderedNative 0x1F/0x1E keys and legacy `<slot>/` keys).
    for e in entries {
        let ok = match e.kind {
            EntryKind::RowPrepared => {
                if crate::storage_port::keyspace::parse_ordered_row_key_ref(&e.key).is_some() {
                    row::parse_version_key(&e.key).is_some()
                } else {
                    let Some(plen) = crate::ds::expire::slot_prefix_len(&e.key) else {
                        return Ok((Vote::No("error: invalid physical key prefix".into()), None));
                    };
                    e.key.get(plen).copied() == Some(crate::sql::storage::codec::KIND_SQL_ROW)
                }
            }
            EntryKind::UniquePut | EntryKind::UniqueDel => {
                if let Some((kind, ..)) = crate::sql::index::keys::parse_index_key(&e.key) {
                    kind == crate::sql::storage::codec::KIND_SQL_UNIQUE_INDEX
                } else {
                    let Some(plen) = crate::ds::expire::slot_prefix_len(&e.key) else {
                        return Ok((Vote::No("error: invalid physical key prefix".into()), None));
                    };
                    e.key.get(plen).copied()
                        == Some(crate::sql::storage::codec::KIND_SQL_UNIQUE_INDEX)
                }
            }
        };
        if !ok {
            return Ok((Vote::No("error: invalid entry kind for key".into()), None));
        }
    }
    // Columnar segments: the local catalog must agree (same table id
    // and columns, columnar engine) before any file is written.
    for seg in segments {
        let local = crate::sql::storage::catalog::lookup_raft(raft, &seg.schema.name)
            .map_err(|e| format!("error: catalog lookup failed: {e}"))?;
        let matches = local
            .map(|s| {
                s.engine.is_columnar() && s.id == seg.schema.id && s.columns == seg.schema.columns
            })
            .unwrap_or(false);
        if !matches {
            return Ok((Vote::No(format!(
                "schema mismatch for columnar table '{}'",
                seg.schema.name
            )), None));
        }
    }
    let mut batch = WriteBatch::default();
    let mut keys = Vec::with_capacity(entries.len() + segments.len());
    let mut delete_on_commit: Vec<Vec<u8>> = Vec::new();
    let mut restore_on_abort: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let put_keys: BTreeSet<&[u8]> = entries
        .iter()
        .filter(|e| e.kind == EntryKind::UniquePut)
        .map(|e| e.key.as_slice())
        .collect();
    for e in entries {
        match e.kind {
            EntryKind::UniqueDel => {
                // Defer live unique-key deletion to Decide(commit) so an Abort
                // leaves the surviving row's unique index entry intact.
                if !put_keys.contains(e.key.as_slice()) {
                    delete_on_commit.push(e.key.clone());
                }
            }
            EntryKind::UniquePut if vacated.contains(e.key.as_slice()) => {
                // Same-batch value swap: save prior disk owner so Abort restores
                // it instead of deleting the live unique key.
                if let Some(old_owner) = ops::get_physical(store, &e.key)? {
                    restore_on_abort.push((e.key.clone(), old_owner));
                } else {
                    keys.push(e.key.clone());
                }
                batch.put(&e.key, &e.value);
            }
            _ => {
                batch.put(&e.key, &e.value);
                keys.push(e.key.clone());
            }
        }
    }
    // Segment files are created BEFORE the marker write: a crash in
    // between leaves an orphan file (swept in M5), never a dangling
    // meta. Metas stage as Prepared; decide(commit) flips them Live.
    for seg in segments {
        let (file, columns, num_rows) = crate::sql::columnar::writer::write_segment_file(
            dir,
            &seg.schema,
            seg.segment_id,
            &seg.rows,
        )
        .map_err(|e| format!("error: columnar flush failed: {e}"))?;
        let meta = crate::sql::columnar::writer::build_meta(
            &seg.schema,
            seg.segment_id,
            seg.commit_ts,
            crate::sql::columnar::meta::SegmentState::Prepared,
            file,
            columns,
            num_rows,
        );
        let key = crate::sql::columnar::meta::meta_key(meta.table_id, meta.segment_id);
        let encoded = crate::sql::columnar::meta::encode_meta(&meta)
            .map_err(|e| format!("error: columnar flush failed: {e}"))?;
        batch.put(&key, encoded);
        keys.push(key);
    }
    let marker = serde_json::to_vec(&Marker {
        coordinator: coordinator.to_string(),
        read_ts,
        commit_ts,
        started_at: now_secs(),
        keys,
        delete_on_commit,
        restore_on_abort,
    })
    .map_err(|e| e.to_string())?;
    batch.put(marker_key(txn_id), marker);
    // Same-batch ts floor (restart clock fencing, see tx::floor): the
    // staged versions carry ts values up to the coordinator's
    // watermark; a crash between Prepare and Decide still leaves the
    // floor above every staged ts, so the recovery replay (or the
    // lease-expiry abort) can never rewind the clock past them. Only
    // stamped when something ts-bearing is staged: an index-ops-only
    // slice stamps nothing (0 would REGRESS the persisted floor).
    let hi = staged_max_ts(entries, segments);
    if hi > 0 {
        crate::sql::tx::floor::stamp(&mut batch, hi);
    }
    Ok((Vote::Yes, Some(batch)))
}

/// Highest ts any staged record in a Prepare batch carries: the max of
/// the row version keys' ts suffixes and the columnar segments' commit
/// ts (the coordinator's `commit_ts` argument is only the range START).
fn staged_max_ts(
    entries: &[Entry],
    segments: &[crate::sql::columnar::commit::PendingSegment],
) -> u64 {
    let mut hi = segments.iter().map(|s| s.commit_ts).max().unwrap_or(0);
    for e in entries {
        if e.kind == EntryKind::RowPrepared {
            if let Some((.., ts)) = row::parse_version_key(&e.key) {
                hi = hi.max(ts);
            }
        }
    }
    hi
}

/// DECIDE (and recovery's replay of one): apply the decision
/// atomically -- flips, segment-meta flips, index ops, marker removal
/// and the local outcome record share one batch. Idempotent. Returns
/// the highest version ts this decision made visible (0 when this node
/// had no marker or staged no rows): a participant raises its read
/// point to it, or snapshots taken below it would never see the
/// flipped rows.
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

/// TxnStatus answer from THIS node's records: a local outcome wins,
/// an in-doubt marker means Unknown, neither means the node never
/// heard of the txn (Unknown -- safe, the asker's lease timer runs).
/// A committed answer carries only the slice mapped for `node`.
pub fn status(store: &Store, txn_id: &str, node: &str) -> Outcome {
    match read_outcome(store, txn_id) {
        Some(rec) if rec.commit => Outcome::Committed {
            // Coordinator records map every participant, participant
            // records map their own bind; `own_ops` never crosses the
            // wire (this surface cannot verify the requester owns it).
            index_ops: rec.index_ops.get(node).cloned().unwrap_or_default(),
        },
        Some(_) => Outcome::Aborted,
        None => Outcome::Unknown,
    }
}

/// Outcome record a coordinator writes before disseminating its
/// decision (index ops keyed by participant RESP address).
pub fn coordinator_outcome(
    commit: bool,
    commit_ts: u64,
    index_ops: BTreeMap<String, Vec<WireOp>>,
) -> OutcomeRecord {
    OutcomeRecord {
        commit,
        commit_ts,
        written_at: now_secs(),
        index_ops,
        own_ops: Vec::new(),
    }
}

/// Every in-doubt marker on this store (recovery sweep input).
pub fn markers(store: &Store) -> Vec<(String, Marker)> {
    ops::prefix_iter_collect(store, MARKER_PREFIX.as_bytes(), 10_000)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| {
            let id = String::from_utf8_lossy(&k[MARKER_PREFIX.len()..]).into_owned();
            serde_json::from_slice(&v).ok().map(|m| (id, m))
        })
        .collect()
}

/// Every key referenced by any in-doubt marker (columnar GC sweep
/// input): these belong to a 2PC txn that has not decided yet and
/// must never be swept. Undecodable markers contribute nothing.
pub fn in_doubt_keys(store: &Store) -> Vec<Vec<u8>> {
    let mut keys: Vec<Vec<u8>> = markers(store)
        .into_iter()
        .flat_map(|(_, marker)| marker.keys)
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// Every outcome record on this store (GC sweep input).
pub fn outcomes(store: &Store) -> Vec<(String, OutcomeRecord)> {
    ops::prefix_iter_collect(store, OUTCOME_PREFIX.as_bytes(), 100_000)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| {
            let id = String::from_utf8_lossy(&k[OUTCOME_PREFIX.len()..]).into_owned();
            serde_json::from_slice(&v).ok().map(|m| (id, m))
        })
        .collect()
}

#[cfg(test)]
#[path = "participant_tests.rs"]
mod tests;
