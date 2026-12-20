//! Durable consumer group metadata persistence in `StoragePort` `CF_MQ_META` (04-3).
//!
//! Persists group `generation`, `protocol_type`, `protocol_name`, `leader`, and
//! last member snapshots so restarts preserve group identity and generation
//! monotonicity without losing metadata or regressing into pre-restart fences.

use serde::{Deserialize, Serialize};

use super::state::{GroupStage, GroupState};
use super::CoordRuntime;
use crate::storage_port::multimodel::{mq_meta_delete, mq_meta_get, mq_meta_put, mq_meta_scan};
use crate::storage_port::StoragePort;

const GROUP_META_NS: &str = "kafka_group_meta";

/// Persisted snapshot of one consumer group member.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PersistedMemberMeta {
    pub member_id: String,
    pub client_id: String,
    pub client_host: String,
    pub instance_id: Option<String>,
    pub protocol_name: String,
    pub metadata: Vec<u8>,
    pub assignment: Vec<u8>,
}

/// Persisted consumer group metadata row in `CF_MQ_META`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PersistedGroupMeta {
    pub group_id: String,
    pub generation: i32,
    pub protocol_type: String,
    pub protocol_name: Option<String>,
    pub leader: String,
    pub members: Vec<PersistedMemberMeta>,
    pub updated_ms: i64,
}

/// Snapshot `GroupState` into a serializable `PersistedGroupMeta`.
pub fn snapshot_from_state(group_id: &str, st: &GroupState, now_ms: i64) -> PersistedGroupMeta {
    let members = st
        .order
        .iter()
        .filter_map(|id| {
            st.members.get(id).map(|m| PersistedMemberMeta {
                member_id: id.clone(),
                client_id: m.client_id.clone(),
                client_host: m.client_host.clone(),
                instance_id: m.instance_id.clone(),
                protocol_name: m.protocol_name.clone(),
                metadata: m.metadata.clone(),
                assignment: m.assignment.clone(),
            })
        })
        .collect();
    PersistedGroupMeta {
        group_id: group_id.to_string(),
        generation: st.generation,
        protocol_type: st.protocol_type.clone(),
        protocol_name: st.protocol_name.clone(),
        leader: st.leader.clone(),
        members,
        updated_ms: now_ms,
    }
}

/// Save one group's metadata into `StoragePort` `CF_MQ_META`.
pub fn save_group(port: &StoragePort, group_id: &str, st: &GroupState, now_ms: i64) {
    if group_id.is_empty() {
        return;
    }
    let snap = snapshot_from_state(group_id, st, now_ms);
    if let Ok(raw) = serde_json::to_vec(&snap) {
        let _ = mq_meta_put(port, GROUP_META_NS, group_id.as_bytes(), &raw);
    }
}

/// Persist the current runtime state of `group_id` (no-op if absent).
pub fn persist_runtime_group(port: &StoragePort, rt: &CoordRuntime, group_id: &str, now_ms: i64) {
    let st = rt
        .groups
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(group_id)
        .cloned();
    if let Some(st) = st {
        save_group(port, group_id, &st, now_ms);
    }
}

/// Load persisted metadata for one group, if any.
pub fn load_group(port: &StoragePort, group_id: &str) -> Option<PersistedGroupMeta> {
    mq_meta_get(port, GROUP_META_NS, group_id.as_bytes())
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice::<PersistedGroupMeta>(&raw).ok())
}

/// Load every persisted group metadata row.
pub fn load_all_groups(port: &StoragePort) -> Vec<PersistedGroupMeta> {
    let Ok(rows) = mq_meta_scan(port, GROUP_META_NS) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|(_, v)| serde_json::from_slice::<PersistedGroupMeta>(&v).ok())
        .collect()
}

/// Remove persisted metadata for one group (`DeleteGroups`).
pub fn delete_group(port: &StoragePort, group_id: &str) -> bool {
    let existed = load_group(port, group_id).is_some();
    let _ = mq_meta_delete(port, GROUP_META_NS, group_id.as_bytes());
    existed
}

/// Wipe every persisted group metadata row (`FLUSHDB`).
pub fn clear_all(port: &StoragePort) {
    if let Ok(rows) = mq_meta_scan(port, GROUP_META_NS) {
        for (k, _) in rows {
            let _ = mq_meta_delete(port, GROUP_META_NS, &k);
        }
    }
}

/// Restore persisted groups into a fresh `CoordRuntime` on broker startup.
///
/// Restored groups enter `GroupStage::Empty` with their durable `generation`,
/// `protocol_type`, and `protocol_name` intact (no live members yet, so
/// returning clients smoothly trigger a fresh rebalance at `generation + 1`
/// while pre-restart stale generations remain fenced).
pub fn restore_into_runtime(port: &StoragePort, rt: &CoordRuntime) -> usize {
    let saved = load_all_groups(port);
    if saved.is_empty() {
        return 0;
    }
    let mut groups = rt
        .groups
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut restored = 0usize;
    for meta in saved {
        groups.entry(meta.group_id).or_insert_with(|| GroupState {
            stage: GroupStage::Empty,
            generation: meta.generation,
            protocol_type: meta.protocol_type,
            protocol_name: meta.protocol_name,
            leader: String::new(),
            members: std::collections::HashMap::new(),
            order: Vec::new(),
        });
        restored += 1;
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kafka::coordinator::state;
    use crate::state::testutil::{shared_with, test_config};

    #[test]
    fn save_restore_and_delete_roundtrip() {
        let sh = shared_with(test_config());
        let port = crate::state::storage_port(&sh);
        let a = state::JoinArgs {
            member_id: "m1",
            instance_id: Some("inst-1"),
            client_id: "c1",
            client_host: "127.0.0.1",
            session_timeout_ms: 30_000,
            rebalance_timeout_ms: 60_000,
            protocol_type: "consumer",
            protocol_name: "range",
            metadata: b"sub[t0]",
            now_ms: 100,
        };
        let (st, _, _) = state::join(state::new_group_seeded("consumer", 4), &a);
        let (st, _, _) = state::sync(st, "m1", 5, &[("m1".into(), b"assign0".to_vec())], 101);
        save_group(&port, "grp-persist", &st, 102);

        let loaded = load_group(&port, "grp-persist").expect("persisted");
        assert_eq!(loaded.generation, 5);
        assert_eq!(loaded.protocol_type, "consumer");
        assert_eq!(loaded.protocol_name.as_deref(), Some("range"));
        assert_eq!(loaded.members.len(), 1);
        assert_eq!(loaded.members[0].assignment, b"assign0");

        let rt = CoordRuntime::new();
        assert_eq!(restore_into_runtime(&port, &rt), 1);
        let g = rt
            .groups
            .read()
            .unwrap()
            .get("grp-persist")
            .cloned()
            .unwrap();
        assert_eq!(g.stage, GroupStage::Empty);
        assert_eq!(g.generation, 5);
        assert_eq!(g.protocol_type, "consumer");
        assert!(g.members.is_empty());

        assert!(delete_group(&port, "grp-persist"));
        assert!(load_group(&port, "grp-persist").is_none());
    }
}
