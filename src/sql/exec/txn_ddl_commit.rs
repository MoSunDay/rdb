//! Staged transactional DDL catalog commit & index backfill (split from `txn_ddl.rs` in `20-4`).

use super::*;

pub(crate) struct StagedDdlCommit {
    pub backfill_targets: Vec<(TableSchema, Vec<IndexDef>)>,
    pub added_index_ids: std::collections::HashSet<(u32, u32)>,
    pub dropped_table_ids: std::collections::HashSet<u32>,
}

/// Atomically publish all staged DDL operations into the Raft catalog and
/// invalidate `SchemaCache`, deferring index backfill until after `txn.writes` commit.
pub(crate) async fn commit_staged_ddl_catalog(
    shared: &Shared,
    ops: Vec<TxnDdlOp>,
) -> SqlResult<StagedDdlCommit> {
    if ops.is_empty() {
        return Ok(StagedDdlCommit {
            backfill_targets: Vec::new(),
            added_index_ids: std::collections::HashSet::new(),
            dropped_table_ids: std::collections::HashSet::new(),
        });
    }
    let mut final_schemas: std::collections::BTreeMap<String, TableSchema> =
        std::collections::BTreeMap::new();
    let mut dropped_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for op in &ops {
        match op {
            TxnDdlOp::CreateTable(s) | TxnDdlOp::UpdateTable(s) => {
                let k = s.name.to_ascii_lowercase();
                dropped_names.remove(&k);
                final_schemas.insert(k, s.clone());
            }
            TxnDdlOp::RenameTable { from, schema } => {
                final_schemas.remove(&from.to_ascii_lowercase());
                let k = schema.name.to_ascii_lowercase();
                dropped_names.remove(&k);
                final_schemas.insert(k, schema.clone());
            }
            TxnDdlOp::DropTable(n) => {
                let k = n.to_ascii_lowercase();
                final_schemas.remove(&k);
                dropped_names.insert(k);
            }
            TxnDdlOp::CreateTrigger(_) | TxnDdlOp::DropTrigger(_) => {}
        }
    }
    let mut dropped_table_ids = std::collections::HashSet::new();
    for name in &dropped_names {
        if let Ok(Some(old_s)) = catalog::lookup(shared, name) {
            dropped_table_ids.insert(old_s.id);
        }
    }
    for op in &ops {
        if let TxnDdlOp::CreateTable(s) = op {
            if dropped_names.contains(&s.name.to_ascii_lowercase()) {
                dropped_table_ids.insert(s.id);
            }
        }
    }
    let mut backfill_targets: Vec<(TableSchema, Vec<IndexDef>)> = Vec::new();
    let mut added_index_ids: std::collections::HashSet<(u32, u32)> =
        std::collections::HashSet::new();
    for new_s in final_schemas.into_values() {
        let old_ids: std::collections::HashSet<u32> = catalog::lookup(shared, &new_s.name)
            .ok()
            .flatten()
            .map(|old_s| old_s.indexes.iter().map(|i| i.id).collect())
            .unwrap_or_default();
        let added: Vec<IndexDef> = new_s
            .indexes
            .iter()
            .filter(|i| i.vector.is_none() && !old_ids.contains(&i.id))
            .cloned()
            .collect();
        if !added.is_empty() {
            for ix in &added {
                added_index_ids.insert((new_s.id, ix.id));
            }
            backfill_targets.push((new_s, added));
        }
    }
    let _ = catalog_txn(shared, move |raft| {
        let mut mutations = Vec::new();
        let mut staged_triggers: Vec<(String, String)> = Vec::new();
        for op in ops {
            match op {
                TxnDdlOp::CreateTable(schema) | TxnDdlOp::UpdateTable(schema) => {
                    if schema.auto_increment.is_some() {
                        let sk = catalog::sequence_key(&schema.name);
                        if crate::state::raft_get(raft, &sk).is_empty() {
                            mutations.push(CatalogMutation::Kv {
                                key: sk,
                                value: "1".to_string(),
                            });
                        }
                    }
                    mutations.push(CatalogMutation::Put(schema));
                }
                TxnDdlOp::RenameTable { from, schema } => {
                    let old_seq = crate::state::raft_get(raft, &catalog::sequence_key(&from));
                    mutations.push(CatalogMutation::Kv {
                        key: catalog::catalog_key(&from),
                        value: String::new(),
                    });
                    if !old_seq.is_empty() {
                        mutations.push(CatalogMutation::Kv {
                            key: catalog::sequence_key(&from),
                            value: String::new(),
                        });
                        mutations.push(CatalogMutation::Kv {
                            key: catalog::sequence_key(&schema.name),
                            value: old_seq,
                        });
                    }
                    mutations.push(CatalogMutation::Put(schema));
                }
                TxnDdlOp::DropTable(name) => {
                    if let Some(existing) = catalog::lookup_state(raft, &name)? {
                        mutations.push(CatalogMutation::Drop(existing));
                    }
                    for key in triggers_for_table_state(raft, &name) {
                        mutations.push(CatalogMutation::Kv {
                            key,
                            value: String::new(),
                        });
                    }
                    for (tkey, tbl) in &staged_triggers {
                        if tbl.eq_ignore_ascii_case(&name) {
                            mutations.push(CatalogMutation::Kv {
                                key: tkey.clone(),
                                value: String::new(),
                            });
                        }
                    }
                }
                TxnDdlOp::CreateTrigger(def) => {
                    let key = trigger_key(&def.name);
                    staged_triggers.push((key.clone(), def.table.clone()));
                    let value = serde_json::to_string(&def).map_err(|e| {
                        SqlError::new(ErrorCode::Unknown, format!("serialize trigger: {e}"))
                    })?;
                    mutations.push(CatalogMutation::Kv { key, value });
                }
                TxnDdlOp::DropTrigger(name) => {
                    mutations.push(CatalogMutation::Kv {
                        key: trigger_key(&name),
                        value: String::new(),
                    });
                }
            }
        }
        Ok(DdlPlan {
            mutations,
            schema: None,
            changed: true,
        })
    })
    .await?;
    schema_cache::invalidate_all();
    Ok(StagedDdlCommit {
        backfill_targets,
        added_index_ids,
        dropped_table_ids,
    })
}

/// Backfill newly created indexes from post-commit live rows after `txn.writes` land.
pub(crate) async fn backfill_staged_indexes(
    shared: &Shared,
    backfill_targets: Vec<(TableSchema, Vec<IndexDef>)>,
) -> SqlResult<()> {
    for (schema, added_idxs) in backfill_targets {
        let now = shared.sql_ts.now();
        let live_rows = crate::sql::exec::scan::visible_rows(&shared.store, &schema, now)?;
        if live_rows.is_empty() {
            continue;
        }
        let mut batch_ops: crate::sql::index::IndexOps = Vec::new();
        for idx_def in &added_idxs {
            let iref = crate::sql::index::IndexRef::of(idx_def);
            for vals in &live_rows {
                let pk = crate::sql::storage::row::pk_encode_row(&schema, vals)
                    .map_err(SqlError::from)?;
                let ops = crate::sql::index::entries_for_row(
                    &schema,
                    &iref,
                    None,
                    Some(crate::sql::index::RowSide {
                        pk_key: &pk,
                        values: vals,
                    }),
                )
                .map_err(SqlError::from)?;
                batch_ops.extend(ops);
            }
        }
        if !batch_ops.is_empty() {
            let mut wb = crate::store::WriteBatch::default();
            crate::sql::index::maintain::apply_ops(&mut wb, batch_ops);
            crate::store::ops::batch_write_async(std::sync::Arc::clone(&shared.store), wb)
                .await
                .map_err(SqlError::from)?;
        }
    }
    Ok(())
}

pub(super) fn next_effective_table_id(shared: &Shared, txn: Option<&Txn>) -> u32 {
    let max_live = catalog::list_tables(shared)
        .into_iter()
        .map(|s| s.id)
        .max()
        .unwrap_or(0);
    let max_staged = txn
        .map(|t| {
            t.staged_schemas
                .values()
                .flatten()
                .map(|s| s.id)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    max_live.max(max_staged) + 1
}
