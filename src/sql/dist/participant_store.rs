//! Persistent 2PC marker & outcome record types and store queries (`23-4` split from `participant.rs`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::proto::{Outcome, WireOp};
use super::super::{now_secs, LEASE_SECS};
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

