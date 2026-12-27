//! Catalog: table schemas replicated through the raft control plane.
//!
//! DDL is linearizable: `CREATE/DROP TABLE|INDEX` runs only on the raft
//! leader (`raft_apply_start` + await commit); every node then reads the
//! schema from its FSM `live_kv`, which converges with the log. Physical
//! rows are NOT replicated by raft -- they live in each node's RocksDB
//! under their slot, so a dropped table may leave orphaned row bytes on
//! non-leader nodes; the catalog tombstone makes them unreachable and a
//! recreated table gets a fresh `table_id`, never aliasing the orphans.
//! The name-keyed tombstone is id-less (empty value): a retired id
//! lives under `sql_dropped/<id>` instead, so a same-name recreate (or
//! TRUNCATE's fresh id under the same name) can no longer overwrite
//! the dropped-id record. That side set keeps id allocation monotone
//! AND is what the MVCC GC reads as the dropped tables; RENAME writes
//! only the id-less name tombstone, so the id stays live (and its rows
//! GC-safe) under the new name.

use std::sync::Arc;

use crate::rtypes::RaftLogEntryData;
use crate::sql::storage::schema::TableSchema;
use crate::state::{self, RaftState, Shared};

/// FSM key prefix under which schemas are stored.
pub const CATALOG_PREFIX: &str = "sql_catalog/";

/// FSM key prefix under which per-table AUTO_INCREMENT next-value
/// counters live (`sql_sequence/<table>` -> decimal next id). Kept out
/// of `sql_catalog/` so schema listing / tombstone id allocation never
/// see counter values.
pub const SEQUENCE_PREFIX: &str = "sql_sequence/";

/// FSM key prefix under which retired table ids live
/// (`sql_dropped/<id>` -> table name at drop time). Drop writes this
/// marker next to the id-less name tombstone: the side entry survives
/// a same-name recreate (which only overwrites `sql_catalog/<name>`)
/// and is what both id allocation and the MVCC GC read.
pub const DROPPED_PREFIX: &str = "sql_dropped/";

/// FSM key prefix under which explicit database objects live
/// (`sql_db/<name>` -> engine marker, currently "turso"). Only the
/// turso-engine `turso_*` libraries exist as explicit databases; the
/// host database `rdb` is implicit and has no entry. An empty value is
/// the standard tombstone (readers treat it as absent).
pub const SQL_DB_PREFIX: &str = "sql_db/";

/// The engine-marker value stored under [`SQL_DB_PREFIX`] for turso
/// libraries (kept as data so a future second engine extends rather
/// than rewrites the entries).
pub const SQL_DB_TURSO: &str = "turso";

pub fn db_key(name: &str) -> String {
    format!("{SQL_DB_PREFIX}{name}")
}

pub fn catalog_key(table: &str) -> String {
    format!("{CATALOG_PREFIX}{table}")
}

pub fn sequence_key(table: &str) -> String {
    format!("{SEQUENCE_PREFIX}{table}")
}

pub fn dropped_id_key(id: u32) -> String {
    format!("{DROPPED_PREFIX}{id}")
}

/// Next AUTO_INCREMENT value of a table: the persisted decimal counter,
/// or 1 for never-written / cleared (empty) entries. `i64` covers every
/// integer column width the engine stores (TINYINT..BIGINT all map to
/// `SqlType::Int`).
pub fn sequence_next_raft(raft: &std::sync::RwLock<RaftState>, table: &str) -> i64 {
    sequence_next_state(&raft.read().unwrap_or_else(std::sync::PoisonError::into_inner), table)
}

/// [`sequence_next_raft`] over a bare state handle (callers that
/// already hold the control-plane guard, e.g. the allocation RMW).
pub fn sequence_next_state(state: &RaftState, table: &str) -> i64 {
    state::raft_get(state, &sequence_key(table))
        .parse::<i64>()
        .unwrap_or(1)
        .max(1)
}

/// `Shared`-shaped [`sequence_next_raft`].
pub fn sequence_next(shared: &Shared, table: &str) -> i64 {
    sequence_next_raft(&shared.raft, table)
}

/// DDL mutex holder: serializes schema mutation + table-id allocation on
/// the leader (raft serializes applies, but two concurrent CREATEs could
/// both observe max_id and pick the same new id).
pub struct CatalogTxn<'a> {
    raft: &'a mut RaftState,
}

/// One catalog mutation handed to raft: the (key, value) pair plus the
/// ticket whose await commits it. Built under the raft write guard;
/// awaited strictly AFTER the guard is dropped (holding the guard
/// across `raft_apply_await` deadlocks the leader: apply progress, ts
/// refill and the raft/HTTP serve paths all take the same RwLock).
pub struct QueuedApply {
    pub key: String,
    pub value: String,
    pub ticket: state::ApplyTicket,
}

impl CatalogTxn<'_> {
    /// The FSM view behind the held write guard: DDL decisions
    /// (lookups, id allocation) read through it so they see exactly the
    /// state their mutations land on.
    pub fn state(&self) -> &RaftState {
        self.raft
    }

    /// Queue a schema upsert. Commit by awaiting the ticket AFTER the
    /// guard is released (callers then rebuild their own applied list
    /// for the replication barrier, see `exec::ddl`).
    pub fn queue_put(&mut self, schema: &TableSchema) -> Result<QueuedApply, String> {
        let value = serde_json::to_string(schema).map_err(|e| e.to_string())?;
        self.queue_entry(&catalog_key(&schema.name), value)
    }

    /// Queue a schema drop as TWO entries: (a) an id-less tombstone
    /// (empty value) at the table's name key -- readers treat empty
    /// values as absent; (b) a marker at `sql_dropped/<id>` whose
    /// value is the table name. The id-keyed side entry -- not the
    /// name tombstone -- keeps id allocation monotone across
    /// drop+recreate cycles and is what the MVCC GC reads; because it
    /// lives under its own key, a same-name Put (TRUNCATE's fresh id,
    /// DROP + recreate) can no longer erase the dropped-id record.
    pub fn queue_drop(&mut self, table: &str, id: u32) -> Result<Vec<QueuedApply>, String> {
        let entries = vec![
            (catalog_key(table), String::new()),
            (dropped_id_key(id), table.to_string()),
        ];
        self.queue_entries_atomic(&entries)
    }

    /// Commit multiple control-plane KV entries in ONE atomic Single-WAL
    /// `WriteBatch` under `OrkvNativeCluster`/`Standalone` (zero split-batch
    /// crash window), falling back to sequential `raft_apply_start` under legacy Raft.
    pub fn queue_entries_atomic(
        &mut self,
        entries: &[(String, String)],
    ) -> Result<Vec<QueuedApply>, String> {
        if self.raft.apply_tx.is_none() && self.raft.local_sink.is_some() {
            state::raft_apply_batch_local(self.raft, entries)?;
            return Ok(entries
                .iter()
                .map(|(k, v)| QueuedApply {
                    key: k.clone(),
                    value: v.clone(),
                    ticket: state::ready_ticket(),
                })
                .collect());
        }
        let mut out = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            out.push(self.queue_entry(k, v.clone())?);
        }
        Ok(out)
    }

    /// Queue one raw FSM entry (used for the AUTO_INCREMENT next-value
    /// counter under `sql_sequence/`).
    pub fn queue_put_kv(&mut self, key: &str, value: &str) -> Result<QueuedApply, String> {
        self.queue_entry(key, value.to_string())
    }

    /// Queue one replicated entry: `raft_apply_start` only, so the
    /// raft write guard is never held across an await. Callers await
    /// the ticket after dropping the guard and rebuild their own
    /// applied list for the replication barrier (see `exec::ddl`).
    fn queue_entry(&mut self, key: &str, value: String) -> Result<QueuedApply, String> {
        let entry = RaftLogEntryData {
            key: key.to_string(),
            value: value.clone(),
        };
        let ticket = state::raft_apply_start(self.raft, &entry)?;
        Ok(QueuedApply {
            key: key.to_string(),
            value,
            ticket,
        })
    }
}

/// Begin a catalog mutation; fails fast on non-leaders, mirroring the RESP
/// control-plane behavior ("not leader"). `what` names the operation for
/// the error message ("DDL", "AUTO_INCREMENT allocation", ...).
pub fn begin<'a>(raft: &'a mut RaftState, what: &str) -> Result<CatalogTxn<'a>, String> {
    if !raft.is_leader {
        let hint = if raft.leader_addr.is_empty() {
            String::new()
        } else {
            format!(" (leader: {})", raft.leader_addr)
        };
        return Err(format!("{what} requires the raft leader{hint}"));
    }
    Ok(CatalogTxn { raft })
}

/// Read one table's schema from the FSM view (leader and followers alike).
pub fn lookup(shared: &Shared, table: &str) -> Result<Option<TableSchema>, String> {
    lookup_raft(&shared.raft, table)
}

/// Same as [`lookup`] but over a bare raft-state handle: the 2PC
/// participant code runs inside `spawn_blocking` with no `Shared`.
pub fn lookup_raft(
    raft: &std::sync::RwLock<RaftState>,
    table: &str,
) -> Result<Option<TableSchema>, String> {
    lookup_state(&raft.read().unwrap_or_else(std::sync::PoisonError::into_inner), table)
}

/// [`lookup_raft`] over an already-borrowed state (a DDL critical
/// section reads through its held write guard).
/// Zero-clone `Arc<TableSchema>` catalog lookup (`19-1`).
pub fn lookup_arc(shared: &Shared, table: &str) -> Result<Option<std::sync::Arc<TableSchema>>, String> {
    lookup_raft_arc(&shared.raft, table)
}

pub fn lookup_raft_arc(
    raft: &std::sync::RwLock<RaftState>,
    table: &str,
) -> Result<Option<std::sync::Arc<TableSchema>>, String> {
    let guard = raft.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    lookup_state_arc(&guard, table)
}

pub fn lookup_state_arc(
    raft: &RaftState,
    table: &str,
) -> Result<Option<std::sync::Arc<TableSchema>>, String> {
    // Stack-build `sql_catalog/<table>` verbatim for <= 84-byte table names (zero heap alloc).
    let mut stack = [0u8; 96];
    let key_owned: String;
    let pfx = CATALOG_PREFIX.as_bytes();
    let key: &str = if pfx.len() + table.len() <= stack.len() {
        stack[..pfx.len()].copy_from_slice(pfx);
        stack[pfx.len()..pfx.len() + table.len()].copy_from_slice(table.as_bytes());
        std::str::from_utf8(&stack[..pfx.len() + table.len()]).unwrap_or("")
    } else {
        key_owned = catalog_key(table);
        &key_owned
    };
    state::raft_with_val(raft, key, |raw_opt| {
        let Some(raw) = raw_opt else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        if let Ok(schema) = super::schema_cache::parse_cached_arc(raw) {
            return Ok(Some(schema));
        }
        if raw.parse::<u32>().is_ok() {
            return Ok(None);
        }
        Err(format!("corrupt catalog entry for {table}"))
    })
}

pub fn lookup_state(raft: &RaftState, table: &str) -> Result<Option<TableSchema>, String> {
    lookup_state_arc(raft, table).map(|opt| opt.map(|a| (*a).clone()))
}

fn id_name_cache() -> &'static dashmap::DashMap<(usize, u32), String> {
    static CACHE: std::sync::OnceLock<dashmap::DashMap<(usize, u32), String>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(dashmap::DashMap::new)
}

/// O(1) schema lookup by numeric `table_id` (`20-2`), validated against the live
/// catalog entry on every hit so `DROP`/`ALTER`/`RENAME` never return stale schemas.
pub fn lookup_by_id_arc(shared: &Shared, table_id: u32) -> Option<Arc<TableSchema>> {
    let key = ((Arc::as_ptr(&shared.raft)) as usize, table_id);
    if let Some(cached_name) = id_name_cache().get(&key).map(|e| e.value().clone()) {
        if let Ok(Some(schema)) = lookup_arc(shared, &cached_name) {
            if schema.id == table_id {
                return Some(schema);
            }
        }
        id_name_cache().remove(&key);
    }
    let found = list_tables(shared).into_iter().find(|s| s.id == table_id)?;
    let name = found.name.clone();
    let arc = lookup_arc(shared, &name).ok().flatten().unwrap_or_else(|| Arc::new(found));
    if id_name_cache().len() < 4096 {
        id_name_cache().insert(key, name);
    }
    Some(arc)
}

/// All live schemas, ordered by name. `Shared`-shaped wrapper over
/// [`list_tables_raft`].
pub fn list_tables(shared: &Shared) -> Vec<TableSchema> {
    list_tables_raft(&shared.raft)
}

/// Raft-handle shaped schema listing for call sites that run with no
/// `Shared` (the columnar GC sweep parks on the blocking pool).
pub fn list_tables_raft(raft: &std::sync::RwLock<RaftState>) -> Vec<TableSchema> {
    list_tables_state(&raft.read().unwrap_or_else(std::sync::PoisonError::into_inner))
}

/// [`list_tables_raft`] over an already-borrowed state (a DDL critical
/// section reads through its held write guard).
/// Scan all catalog KV entries starting with `prefix` (live FSM view or stub map).
pub fn scan_prefix(raft: &RaftState, prefix: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match &raft.live_kv {
        Some(kv) => {
            if let Ok(map) = kv.read() {
                for (k, v) in map.iter() {
                    if k.starts_with(prefix) {
                        out.push((k.clone(), v.clone()));
                    }
                }
            }
        }
        None => {
            for (k, v) in &raft.kv {
                if k.starts_with(prefix) {
                    out.push((k.clone(), v.clone()));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub fn list_tables_state(raft: &RaftState) -> Vec<TableSchema> {
    let mut out = Vec::new();
    // live_kv is the FSM view on a real node; the leader-local `kv` map
    // is the stub/apply-time source and stands in when there is no FSM
    // handle yet (unit tests, fresh leader before the first sync).
    match &raft.live_kv {
        Some(kv) => {
            if let Ok(map) = kv.read() {
                collect_tables(map.iter().map(|(k, v)| (k.as_str(), v.as_str())), &mut out);
            }
        }
        None => collect_tables(
            raft.kv.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            &mut out,
        ),
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn collect_tables<'a, I>(entries: I, out: &mut Vec<TableSchema>)
where
    I: Iterator<Item = (&'a str, &'a str)>,
{
    for (k, v) in entries {
        if let Some(name) = k.strip_prefix(CATALOG_PREFIX) {
            if v.is_empty() || name.is_empty() {
                continue; // tombstone
            }
            if let Ok(s) = super::schema_cache::parse_cached(v) {
                out.push(s);
            }
        }
    }
}

/// Next free table id: max of the live and dropped (tombstoned) ids
/// plus one, so ids stay monotone across drop+recreate cycles even
/// after restarts. Callers hold the DDL serialization.
pub fn next_table_id(shared: &Arc<Shared>) -> u32 {
    let live_max = list_tables(shared).iter().map(|s| s.id).max().unwrap_or(0);
    let dropped_max = dropped_ids(shared).into_iter().max().unwrap_or(0);
    live_max.max(dropped_max) + 1
}

/// Next free index id within a table.
pub fn next_index_id(schema: &TableSchema) -> u32 {
    schema.indexes.iter().map(|i| i.id).max().unwrap_or(0) + 1
}

/// Ids of every dropped table: (a) markers under `sql_dropped/<id>`
/// (the current shape, written by every Drop) and (b) legacy
/// decimal-valued tombstones under `sql_catalog/` (pre-upgrade FSM
/// entries; empty values never count). Together with the live set they
/// keep id allocation monotone: an id is either live, dropped, or
/// never issued.
pub fn dropped_ids_raft(raft: &std::sync::RwLock<RaftState>) -> Vec<u32> {
    dropped_ids_state(&raft.read().unwrap_or_else(std::sync::PoisonError::into_inner))
}

/// [`dropped_ids_raft`] over an already-borrowed state (a DDL critical
/// section reads through its held write guard).
pub fn dropped_ids_state(raft: &RaftState) -> Vec<u32> {
    let mut out = Vec::new();
    let entries: Vec<(String, String)> = match &raft.live_kv {
        Some(kv) => {
            if let Ok(map) = kv.read() {
                map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            } else {
                Vec::new()
            }
        }
        None => raft
            .kv
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    for (k, v) in entries {
        // Current shape: the id-keyed marker written next to every
        // name tombstone (its value, the table name, is informational).
        if let Some(id) = k
            .strip_prefix(DROPPED_PREFIX)
            .and_then(|suffix| suffix.parse::<u32>().ok())
        {
            out.push(id);
            continue;
        }
        // Legacy shape: decimal-valued tombstones under the name key.
        if !k.starts_with(CATALOG_PREFIX) || v.is_empty() {
            continue;
        }
        if serde_json::from_str::<TableSchema>(&v).is_ok() {
            continue; // live schema
        }
        if let Ok(id) = v.parse::<u32>() {
            out.push(id);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// `Shared`-shaped wrapper over [`dropped_ids_raft`].
pub fn dropped_ids(shared: &Shared) -> Vec<u32> {
    dropped_ids_raft(&shared.raft)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType};
    use crate::state::testutil;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn catalog_key_shape() {
        assert_eq!(catalog_key("users"), "sql_catalog/users");
    }

    fn schema_json(id: u32, name: &str) -> String {
        serde_json::to_string(&TableSchema {
            id,
            name: name.to_string(),
            columns: vec![ColumnDef {
                name: "id".to_string(),
                sql_type: SqlType::Int,
                nullable: false,
                default: None,
            }],
            pk: vec!["id".to_string()],
            auto_increment: None,
            engine: Engine::Row,
            indexes: Vec::new(),
            key_model: KeyModel::MySql,
            distribution: None,
            ordered_native: false,
            base_column_count: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        })
        .unwrap()
    }

    fn shared_with_kv(entries: Vec<(String, String)>) -> Arc<Shared> {
        let shared = Arc::new(testutil::shared_with(testutil::test_config()));
        {
            let mut raft = shared.raft.write().unwrap();
            for (k, v) in entries {
                raft.kv.insert(k, v);
            }
        }
        shared
    }

    /// Id allocation is monotone over BOTH id sources on the stub kv
    /// view: live schemas and decimal drop tombstones. Empty values
    /// (pre-upgrade "" tombstones) and non-catalog keys never feed it.
    #[test]
    fn next_table_id_is_monotone_over_stub_kv_tombstones() {
        let shared = shared_with_kv(vec![
            (catalog_key("live"), schema_json(5, "live")),
            (catalog_key("gone"), "3".to_string()),
            (catalog_key("gone_hi"), "9".to_string()),
            (catalog_key("legacy"), String::new()),
            ("other/42".to_string(), "42".to_string()),
        ]);
        let mut dropped = dropped_ids(&shared);
        dropped.sort_unstable();
        assert_eq!(dropped, vec![3, 9]);
        assert_eq!(next_table_id(&shared), 10, "max(live=5, dropped=9) + 1");
        assert_eq!(next_table_id(&shared_with_kv(Vec::new())), 1);
    }

    /// Real nodes (and any restart) read the FSM `live_kv` map, not the
    /// stub kv: tombstones must stay visible to id allocation there.
    #[test]
    fn dropped_ids_reads_the_fsm_live_kv_view() {
        let map: crate::rpc_util::KvMap = Arc::new(std::sync::RwLock::new(HashMap::new()));
        {
            let mut m = map.write().unwrap();
            m.insert(catalog_key("t"), schema_json(2, "t"));
            m.insert(catalog_key("dropped"), "7".to_string());
            m.insert("unrelated".to_string(), "99".to_string());
        }
        let raft = std::sync::RwLock::new(RaftState {
            live_kv: Some(map),
            ..Default::default()
        });
        assert_eq!(dropped_ids_raft(&raft), vec![7]);
        assert_eq!(list_tables_raft(&raft).len(), 1, "live schema still listed");
    }

    /// `queue_drop` writes the id-less name tombstone AND the
    /// `sql_dropped/<id>` marker; a later same-name Put (recreate /
    /// TRUNCATE's fresh id) overwrites only the name entry, so the id
    /// STAYS in the dropped set and GC still reclaims its bytes.
    #[test]
    fn queue_drop_side_entry_survives_same_name_put() {
        let shared = shared_with_kv(vec![(catalog_key("t"), schema_json(4, "t"))]);
        let queued = {
            let mut guard = shared.raft.write().unwrap();
            let mut txn = begin(&mut guard, "DDL").unwrap();
            txn.queue_drop("t", 4).unwrap()
        };
        assert_eq!(queued.len(), 2, "name tombstone + id marker");
        assert_eq!(
            (queued[0].key.as_str(), queued[0].value.as_str()),
            (catalog_key("t").as_str(), ""),
            "name tombstone is id-less"
        );
        assert_eq!(
            (queued[1].key.as_str(), queued[1].value.as_str()),
            (dropped_id_key(4).as_str(), "t")
        );
        // The stub kv applies eagerly: the id already reads as dropped.
        assert_eq!(dropped_ids(&shared), vec![4]);
        // ... and survives the same-name Put that follows a recreate.
        {
            let mut guard = shared.raft.write().unwrap();
            let mut txn = begin(&mut guard, "DDL").unwrap();
            let schema = serde_json::from_str::<TableSchema>(&schema_json(9, "t")).unwrap();
            txn.queue_put(&schema).unwrap();
        }
        assert_eq!(
            dropped_ids(&shared),
            vec![4],
            "same-name put must not erase the dropped-id record"
        );
    }

    /// The RENAME shape -- id-less `""` tombstone at the old name, NO
    /// side entry, the id live under the new name -- never reads as
    /// dropped: GC leaves the renamed table's rows alone and id
    /// allocation still counts the live id.
    #[test]
    fn rename_shape_tombstone_is_not_a_dropped_id() {
        let shared = shared_with_kv(vec![
            (catalog_key("old"), String::new()),
            (catalog_key("new"), schema_json(6, "new")),
        ]);
        assert!(dropped_ids(&shared).is_empty());
        assert_eq!(
            next_table_id(&shared),
            7,
            "the live id 6 still bounds allocation"
        );
    }
}
