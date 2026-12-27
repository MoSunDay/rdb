//! M3 distributed SQL writes: cross-slot two-phase commit (2PC).
//!
//! ## Why
//! SQL rows live in slot-prefixed physical keys; a cluster node owns
//! only its slot band. Any SQL write whose rows span more than the
//! local band must land on several nodes atomically, or a crash
//! mid-batch leaves half a transaction behind. When the cluster is NOT
//! ready (or every participant is this node) the write takes the exact
//! M1/M2 single-batch local path -- 2PC never touches single-node
//! deployments.
//!
//! ## Protocol (see [`proto`])
//! One dedicated TCP listener per node (`sql_rpc_bind`, empty =
//! disabled), u32-BE length-prefixed JSON frames -- the same framing
//! as the raft control plane. Three exchanges:
//!
//! 1. `Prepare { txn_id, coordinator, commit_ts, read_ts, entries }`
//!    -> `Vote { yes, reason }`. The coordinator allocates ONE
//!    cluster-global ts range, pre-encodes every row version (header
//!    0x02, final commit ts inside the key) and every unique-index
//!    reservation, then groups them by slot-owner and asks each
//!    remote owner. A participant validates (write-write conflict:
//!    newest version ts of the row > read_ts, except the txn's own
//!    re-prepared ts; unique value owned by a different pk) and on YES
//!    writes ONE atomic RocksDB batch: prepared rows + unique
//!    reservations + an in-doubt marker `sql2pc/<txn_id>`.
//! 2. `Decide { txn_id, commit, index_ops }` -> `Ack`. The coordinator
//!    durably records the outcome FIRST (`sql2pc_out/<txn_id>`, a
//!    plain key outside every slot prefix), then tells every
//!    participant. Commit flips the prepared header 0x02 -> 0x01/0x00
//!    in place (atomic visibility), applies the secondary-index ops
//!    and drops the marker; abort deletes the prepared keys, unique
//!    reservations and marker. Both are idempotent.
//! 3. `TxnStatus { txn_id, node }` -> `Status { Committed{ops} |
//!    Aborted | Unknown }` -- a participant asking any node what
//!    became of an in-doubt txn (mainly for tests; recovery uses
//!    HTTP below).
//!
//! ## In-doubt txns and the lease
//! A crash between the two phases leaves markers behind. Recovery
//! (see [`recover`]) runs at startup and every ~30s: for each marker
//! it asks the coordinator's HTTP control API
//! `/sql2pc/status?id=<txn_id>&node=<resp_addr>`:
//!
//! - Committed -> finish the commit locally (the response carries
//!   this participant's index ops, so a lost Decide is recoverable);
//! - Aborted -> run the abort batch;
//! - Unknown / unreachable AND the marker is older than the 60s
//!   lease -> abort locally. The outcome record is written durably
//!   BEFORE the first Decide, so "no outcome anywhere" means no
//!   participant was ever told to commit: aborting is always safe
//!   once the coordinator has had a full lease interval to surface an
//!   outcome and failed to.
//!
//! Outcome records older than ~5 minutes are garbage-collected; by
//! then every participant has either applied the decision or will
//! time out its own lease and abort.
//!
//! ## Visibility
//! Prepared versions carry header 0x02 and are skipped by every
//! snapshot reader (`row::is_prepared`), so an in-flight txn never
//! shadows older committed versions; the commit flip makes all its
//! rows visible at once.

pub mod bin_codec;
pub mod client;
pub mod conn_pool;
pub mod gather;
pub mod participant;
pub mod plan;
pub mod proto;
pub mod pushdown;
pub mod recover;
pub mod server;
pub mod twopc;

#[cfg(test)]
mod pushdown_tests;

use crate::router::{self, RouteDecision};
use crate::state::Shared;

/// Lease a prepared txn holds on its participants: past this age with
/// no reachable outcome, participants abort on their own.
pub const LEASE_SECS: u64 = 60;
/// Age at which settled outcome records are garbage-collected.
pub const OUTCOME_GC_SECS: u64 = 300;

/// Cluster routing snapshot for one write: slot bands plus this node's
/// RESP address (`stable_addrs` entries are RESP addresses), with the
/// raft-replicated per-slot ownership overrides (post-migration state)
/// that take precedence over the equal-split bands.
/// One ORkv native key-range Region ownership entry (`11-3`, zero Redis 16,384-slot coupling).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeRegionOwner {
    pub region_id: u64,
    pub slot_start: u16,
    pub slot_end: u16,
    pub owner: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Routing {
    pub addrs: Vec<String>,
    pub per_node_slots: usize,
    pub host: String,
    pub owner_map: std::collections::HashMap<u16, String>,
    /// Non-empty when backed by ORkv `RegionRouter` multi-Region placement (`11-3`).
    pub native_regions: Vec<NativeRegionOwner>,
}

impl Routing {
    #[inline]
    pub fn is_native(&self) -> bool {
        !self.native_regions.is_empty()
    }
}

/// Routing for `shared` when multi-node distributed routing is active, else None
/// (keeping single-node & single-Leader replicated clusters on the fast local path).
pub fn routing(shared: &Shared) -> Option<Routing> {
    #[cfg(feature = "backend-orkv")]
    if let Some(cluster) = crate::state::lookup_orkv_cluster(&shared.store) {
        let snap = crate::cluster_port::orkv_cluster_topology_snapshot(&cluster);
        let metas = orkv_cluster::router_list_regions(&cluster.router);
        let mut addrs: Vec<String> = Vec::new();
        let mut native_regions = Vec::with_capacity(metas.len());
        for m in metas {
            let owner = snap
                .regions
                .iter()
                .find(|r| r.region_id == m.region_id)
                .map(|r| r.leader_addr.clone())
                .unwrap_or_else(|| shared.conf.bind.clone());
            if !addrs.contains(&owner) {
                addrs.push(owner.clone());
            }
            native_regions.push(NativeRegionOwner {
                region_id: m.region_id,
                slot_start: m.slot_start,
                slot_end: m.slot_end,
                owner,
            });
        }
        addrs.sort();
        if addrs.len() > 1 {
            return Some(Routing {
                addrs,
                per_node_slots: 0,
                host: shared.conf.bind.clone(),
                owner_map: std::collections::HashMap::new(),
                native_regions,
            });
        }
        return None;
    }
    let topo = shared.topology.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !topo.cluster_ready || topo.stable_addrs.is_empty() {
        return None;
    }
    Some(Routing {
        addrs: topo.stable_addrs.clone(),
        per_node_slots: topo.per_node_slots,
        host: shared.conf.bind.clone(),
        owner_map: topo.owner_map.clone(),
        native_regions: Vec::new(),
    })
}

/// Group native ORkv Regions by owning node address for scatter-gather (`11-3`).
pub fn native_owner_regions(r: &Routing) -> std::collections::BTreeMap<String, Vec<u64>> {
    let mut out: std::collections::BTreeMap<String, Vec<u64>> = std::collections::BTreeMap::new();
    for reg in &r.native_regions {
        out.entry(reg.owner.clone())
            .or_default()
            .push(reg.region_id);
    }
    out
}

/// Owning node (RESP address) of `slot`; `None` when no routing.
pub fn owner(r: &Routing, slot: u16) -> String {
    match router::route_with_owners(slot, &r.addrs, r.per_node_slots, &r.host, &r.owner_map) {
        RouteDecision::Local => r.host.clone(),
        RouteDecision::Moved { addr, .. } => addr,
    }
}

/// One owner's slice of the slot space for a scatter-gather read:
/// slots `[lo, hi]` (inclusive) belong to `owner` -- the SAME cut
/// `router::route` makes (`slot <= (i+1)*per` per node, the last node
/// absorbing the division remainder).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Band {
    pub lo: u16,
    pub hi: u16,
    /// Owner's RESP address (one entry of `Routing.addrs`).
    pub owner: String,
}

/// The disjoint per-owner slot bands covering 0..=16383. Without
/// overrides this is the equal-split cut (`route` binds node i, i <
/// last, to `[i*per + 1, (i+1)*per]`, node 0 starting at 0, the last
/// node absorbing the remainder); an `owner_map` entry wins for its
/// slot. Bands are built by assigning every slot its owner and merging
/// contiguous same-owner runs, so owner_map overrides never split the
/// scatter-gather incorrectly. Every pk maps to exactly one band.
pub fn bands(r: &Routing) -> Vec<Band> {
    let n = r.addrs.len();
    if n == 0 {
        return Vec::new();
    }
    if r.owner_map.is_empty() && r.per_node_slots > 0 {
        let mut out: Vec<Band> = Vec::with_capacity(n);
        for (i, addr) in r.addrs.iter().enumerate() {
            let lo = if i == 0 {
                0
            } else {
                (i * r.per_node_slots + 1) as u16
            };
            let hi = if i + 1 == n {
                16383
            } else {
                (((i + 1) * r.per_node_slots).min(16383)) as u16
            };
            if lo <= hi {
                match out.last_mut() {
                    Some(b) if b.owner == *addr && b.hi + 1 == lo => b.hi = hi,
                    _ => out.push(Band {
                        lo,
                        hi,
                        owner: addr.clone(),
                    }),
                }
            }
        }
        return out;
    }
    let mut out: Vec<Band> = Vec::with_capacity(n.max(1));
    for slot in 0..=16383u16 {
        let owner_ref: &str = if let Some(ov) = r.owner_map.get(&slot) {
            ov.as_str()
        } else if let Some(q) = (slot as usize).checked_div(r.per_node_slots) {
            let idx = q.min(n - 1);
            if slot > 0 && slot as usize == idx * r.per_node_slots {
                r.addrs[idx - 1].as_str()
            } else {
                r.addrs[idx].as_str()
            }
        } else {
            r.host.as_str()
        };
        match out.last_mut() {
            Some(b) if b.owner == owner_ref && b.hi + 1 == slot => b.hi = slot,
            _ => out.push(Band {
                lo: slot,
                hi: slot,
                owner: owner_ref.to_string(),
            }),
        }
    }
    out
}

/// Owning node of one physical key: ORkv `RegionRouter` hash slot in
/// `NativeCluster` mode, or legacy `<slot>/` prefix otherwise.
pub fn owner_of_key(r: &Routing, key: &[u8]) -> Option<String> {
    #[cfg(feature = "backend-orkv")]
    if r.is_native() {
        let h = orkv_cluster::route_key_slot(key);
        return r
            .native_regions
            .iter()
            .find(|reg| h >= reg.slot_start && h < reg.slot_end)
            .or_else(|| r.native_regions.first())
            .map(|reg| reg.owner.clone());
    }
    slot_of_key(key).map(|s| owner(r, s))
}

/// Slot-prefixed probe key of one row write (raw table id + pk bytes,
/// the same crc16 `row::slot_of` every commit path hashes with). Only
/// the `"slot/"` prefix feeds [`owner_of_key`], so the probe needs no
/// schema and no ts.
pub fn row_probe(table_id: u32, pk: &[u8]) -> Vec<u8> {
    crate::store::rocksdb::slot_prefix(crate::sql::storage::row::slot_of(table_id, pk))
}

/// Would any of these physical (slot-prefixed) keys be written on a
/// REMOTE node? The pre-commit ts reserve uses this as its `strict`
/// predicate: a distributed commit fails fast (1213, retryable) when
/// the ts authority is unreachable instead of stamping GAP-fallback
/// versions; purely local write sets keep the degraded fallback (a
/// same-node refill re-anchors those).
pub fn any_remote_owner(shared: &Shared, keys: &[Vec<u8>]) -> bool {
    let Some(r) = routing(shared) else {
        return false; // single-node world: every write is local
    };
    keys.iter()
        .any(|k| owner_of_key(&r, k).is_some_and(|owner| owner != r.host))
}

/// Slot prefix of a physical key (`"1234/..."` -> 1234), if well formed.
pub fn slot_of_key(key: &[u8]) -> Option<u16> {
    let slash = key.iter().position(|&b| b == b'/')?;
    let slot: u16 = std::str::from_utf8(&key[..slash]).ok()?.parse().ok()?;
    Some(slot)
}

/// Wall-clock seconds since the unix epoch (marker/outcome bookkeeping).
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::SLOT_NUMBER;

    fn routing3(host: &str) -> Routing {
        Routing {
            addrs: ["a:1", "b:2", host].iter().map(|s| s.to_string()).collect(),
            per_node_slots: SLOT_NUMBER / 3,
            host: host.to_string(),
            owner_map: Default::default(),
            native_regions: Vec::new(),
        }
    }

    #[test]
    fn owner_covers_slot_bands_and_remainder() {
        let r = routing3("c:3");
        assert_eq!(owner(&r, 0), "a:1");
        assert_eq!(owner(&r, SLOT_NUMBER as u16 - 1), "c:3");
        // Bands are inclusive: node0 keeps slot 5461, node1 starts at 5462.
        assert_eq!(owner(&r, 5461), "a:1");
        assert_eq!(owner(&r, 5462), "b:2");
        assert_eq!(owner(&r, 10922), "b:2");
        assert_eq!(owner(&r, 10923), "c:3");
    }

    #[test]
    fn slot_of_key_parses_prefix() {
        assert_eq!(slot_of_key(b"12/x"), Some(12));
        assert_eq!(slot_of_key(b"16383/"), Some(16383));
        assert_eq!(slot_of_key(b"x"), None);
        assert_eq!(slot_of_key(b"nonslot/"), None);
    }

    #[test]
    fn owner_of_key_uses_key_slot() {
        let r = routing3("c:3");
        let mut key = b"0/".to_vec();
        key.extend_from_slice(&[0x20]);
        assert_eq!(owner_of_key(&r, &key), Some("a:1".to_string()));
    }

    #[test]
    fn any_remote_owner_flags_only_foreign_slots() {
        // Not cluster-ready: every write counts as local (the local
        // fast path never enters 2PC, so no fail-fast either).
        let mut shared = crate::state::testutil::shared_with(crate::state::testutil::test_config());
        assert!(!any_remote_owner(
            &shared,
            &[b"0/x".to_vec(), b"16383/x".to_vec()]
        ));
        // Ready 3-node topology, this node = "b:2": slots 0..=5461 sit
        // on a:1, 5462..=10922 on b:2 (local), 10923.. on c:3.
        *shared.topology.write().unwrap() = crate::topology::refresh("a:1,b:2,c:3");
        shared.conf.bind = "b:2".to_string();
        assert!(!any_remote_owner(
            &shared,
            &[b"5462/x".to_vec(), b"10922/x".to_vec()]
        ));
        assert!(any_remote_owner(
            &shared,
            &[b"5462/x".to_vec(), b"0/x".to_vec()]
        ));
        assert!(any_remote_owner(&shared, &[b"10923/x".to_vec()]));
    }

    #[test]
    fn row_probe_carries_the_row_plane_slot() {
        // The probe is the same "<slot>/" prefix `row::version_key`
        // stamps, so ownership matches the plan's participant routing.
        let table_id = 7u32;
        let pk = b"pk-bytes";
        let slot = crate::sql::storage::row::slot_of(table_id, pk);
        assert_eq!(
            row_probe(table_id, pk),
            crate::store::rocksdb::slot_prefix(slot)
        );
        assert_eq!(slot_of_key(&row_probe(table_id, pk)), Some(slot));
    }

    #[test]
    fn bands_partition_slots_with_remainder_on_last_owner() {
        // host "b:2" also appears as addrs[1], so the two b:2 runs merge
        // into one band (contiguous same-owner runs always collapse).
        let r = routing3("b:2");
        let bs = bands(&r);
        assert_eq!(bs.len(), 2);
        assert_eq!(
            bs.iter().map(|b| (b.lo, b.hi)).collect::<Vec<_>>(),
            vec![(0, 5461), (5462, 16383)],
            "inclusive bounds, remainder rides the last band"
        );
        assert_eq!(bs[0].owner, "a:1");
        assert_eq!(bs[1].owner, "b:2");
        // Every band's owner is what router::route says for both ends.
        for b in &bs {
            assert_eq!(owner(&r, b.lo), b.owner);
            assert_eq!(owner(&r, b.hi), b.owner);
        }
        // Disjoint and complete: concatenating covers 0..=16383 once.
        let mut all: Vec<u16> = bs.iter().flat_map(|b| b.lo..=b.hi).collect();
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n);
        assert_eq!(all.first(), Some(&0));
        assert_eq!(all.last(), Some(&16383));
    }

    #[test]
    fn owner_map_overrides_win_and_bands_merge() {
        let mut r = routing3("c:3");
        // Slot 0 is band-a (a:1) by default; migration moved it to c:3.
        r.owner_map.insert(0, "c:3".to_string());
        r.owner_map.insert(16383, "a:1".to_string());
        assert_eq!(owner(&r, 0), "c:3");
        assert_eq!(owner(&r, 16383), "a:1");
        let bs = bands(&r);
        // Disjoint + complete, and no band mixes owners.
        let mut all: Vec<u16> = bs.iter().flat_map(|b| b.lo..=b.hi).collect();
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n);
        assert_eq!(all.first(), Some(&0));
        assert_eq!(all.last(), Some(&16383));
        assert_eq!(bs.iter().find(|b| b.lo == 0).unwrap().owner, "c:3");
        assert_eq!(bs.iter().find(|b| b.hi == 16383).unwrap().owner, "a:1");
        for b in &bs {
            assert_eq!(owner(&r, b.lo), b.owner);
            assert_eq!(owner(&r, b.hi), b.owner);
        }
    }

    #[test]
    fn bands_single_owner_covers_everything() {
        let r = Routing {
            addrs: vec!["solo:1".to_string()],
            per_node_slots: SLOT_NUMBER,
            host: "solo:1".to_string(),
            owner_map: Default::default(),
            native_regions: Vec::new(),
        };
        assert_eq!(
            bands(&r),
            vec![Band {
                lo: 0,
                hi: 16383,
                owner: "solo:1".to_string()
            }]
        );
    }
}
