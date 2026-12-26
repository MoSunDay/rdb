//! Transactional DDL staging, overlay lookup, atomic COMMIT publish +
//! `SchemaCache` invalidation, and zero-residue ROLLBACK (`03-4`).

use std::collections::BTreeMap;

use crate::sql::exec::ddl::{catalog_txn, CatalogMutation, DdlPlan};
use crate::sql::exec::trigger::{trigger_key, triggers_for_table_state};
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::parse::ast::Statement;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{
    ColumnDef, ColumnDefault, IndexDef, TableSchema, TriggerDef, Value,
};
use crate::sql::storage::schema_cache;
use crate::sql::tx::Txn;
use crate::state::Shared;

/// One DDL operation buffered inside an open [`Txn`]; committed atomically
/// on `COMMIT` or discarded with zero catalog mutation on `ROLLBACK`.
#[derive(Debug, Clone, PartialEq)]
pub enum TxnDdlOp {
    CreateTable(TableSchema),
    DropTable(String),
    UpdateTable(TableSchema),
    RenameTable { from: String, schema: TableSchema },
    CreateTrigger(TriggerDef),
    DropTrigger(String),
}

/// Effective catalog lookup honoring an open transaction's staged schema overlay.
/// Zero-clone `Arc<TableSchema>` effective lookup honoring staged transactional DDL (`19-1`).
pub(crate) fn lookup_effective_arc(
    shared: &Shared,
    txn: Option<&Txn>,
    table: &str,
) -> SqlResult<Option<std::sync::Arc<TableSchema>>> {
    if let Some(t) = txn {
        if !t.staged_schemas.is_empty() {
            if let Some(entry) = t.staged_schemas.get(&table.to_ascii_lowercase()) {
                return Ok(entry.as_ref().map(|s| std::sync::Arc::new(s.clone())));
            }
        }
    }
    catalog::lookup_arc(shared, table).map_err(SqlError::from)
}

pub(crate) fn lookup_effective(
    shared: &Shared,
    txn: Option<&Txn>,
    table: &str,
) -> SqlResult<Option<TableSchema>> {
    lookup_effective_arc(shared, txn, table).map(|opt| opt.map(|a| (*a).clone()))
}

/// Effective table list merging an open transaction's staged DDL overlay over the live catalog.
pub(crate) fn list_effective_tables(shared: &Shared, txn: Option<&Txn>) -> Vec<TableSchema> {
    let mut map: BTreeMap<String, TableSchema> = catalog::list_tables(shared)
        .into_iter()
        .map(|s| (s.name.to_ascii_lowercase(), s))
        .collect();
    if let Some(t) = txn {
        for (k, v) in &t.staged_schemas {
            match v {
                Some(s) => {
                    map.insert(k.clone(), s.clone());
                }
                None => {
                    map.remove(k);
                }
            }
        }
    }
    map.into_values().collect()
}

/// Execute supported DDL statements transactionally inside an open `sess.txn`,
/// buffering schema changes in `txn.staged_ddl` + `txn.staged_schemas` until `COMMIT`.
pub(crate) fn stage_ddl(
    shared: &Shared,
    sess: &mut SqlSession,
    stmt: Statement,
) -> SqlResult<ExecOutcome> {
    match stmt {
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            pk,
            engine,
            starrocks,
            indexes,
            checks,
            foreign_keys,
            raw_sql,
        } => {
            if lookup_effective(shared, sess.txn.as_ref(), &name)?.is_some() {
                if if_not_exists {
                    return Ok(ExecOutcome::Ok);
                }
                return Err(SqlError::new(
                    ErrorCode::TableExists,
                    format!("table '{name}' already exists"),
                ));
            }
            let next_id = next_effective_table_id(shared, sess.txn.as_ref());
            let mut schema = crate::sql::exec::ddl::build_table_schema(
                next_id,
                &name,
                &columns,
                pk,
                engine,
                starrocks.as_ref(),
                checks,
                foreign_keys,
            )?;
            schema.ordered_native = shared.conf.keyspace_layout.is_ordered_native();
            schema.raw_sql = raw_sql;
            for (next_idx_id, ix) in (1u32..).zip(indexes) {
                schema.indexes.push(IndexDef {
                    id: next_idx_id,
                    name: ix.name,
                    column: ix.column,
                    columns: ix.columns,
                    unique: ix.unique,
                    predicate: None,
                    vector: None,
                    raw_sql: None,
                    force_index_id_ns: false,
                });
            }
            let txn = sess.txn.as_mut().expect("in txn");
            txn.staged_schemas
                .insert(name.to_ascii_lowercase(), Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::CreateTable(schema));
            Ok(ExecOutcome::Ok)
        }
        Statement::DropTable { name, if_exists } => {
            let Some(existing) = lookup_effective(shared, sess.txn.as_ref(), &name)? else {
                if if_exists {
                    return Ok(ExecOutcome::Ok);
                }
                return Err(SqlError::no_such_table(&name));
            };
            let dropped_id = existing.id;
            let txn = sess.txn.as_mut().expect("in txn");
            txn.writes.retain(|(tid, _), _| *tid != dropped_id);
            txn.olds.retain(|(tid, _), _| *tid != dropped_id);
            txn.staged_schemas.insert(name.to_ascii_lowercase(), None);
            txn.staged_ddl.push(TxnDdlOp::DropTable(name));
            Ok(ExecOutcome::Ok)
        }
        Statement::CreateIndex {
            name,
            table,
            column,
            columns,
            unique,
            predicate,
            if_not_exists,
            raw_sql,
        } => {
            let mut schema = lookup_effective(shared, sess.txn.as_ref(), &table)?
                .ok_or_else(|| SqlError::no_such_table(&table))?;
            if schema
                .indexes
                .iter()
                .any(|i| i.name.eq_ignore_ascii_case(&name))
            {
                if if_not_exists {
                    return Ok(ExecOutcome::Ok);
                }
                return Err(SqlError::new(
                    ErrorCode::DupEntry,
                    format!("duplicate index '{name}' on table '{table}'"),
                ));
            }
            for col in &columns {
                if let Some(expr_sql) = &col.expr_sql {
                    crate::sql::index::partial::validate_index_expr(&schema, expr_sql)?;
                } else if schema.column_index(&col.name).is_none() {
                    return Err(SqlError::new(
                        ErrorCode::BadField,
                        format!("unknown column '{}' in '{table}'", col.name),
                    ));
                }
            }
            if let Some(pred) = &predicate {
                crate::sql::index::partial::validate_predicate(&schema, pred)?;
            }
            let live_max = catalog::lookup(shared, &table)
                .ok()
                .flatten()
                .map(|s| s.indexes.iter().map(|i| i.id).max().unwrap_or(0))
                .unwrap_or(0);
            let cur_max = schema.indexes.iter().map(|i| i.id).max().unwrap_or(0);
            let next_id = live_max.max(cur_max) + 1;
            let stored_cols =
                if columns.len() == 1 && columns[0].asc && columns[0].expr_sql.is_none() {
                    Vec::new()
                } else {
                    columns
                };
            let mut new_def = IndexDef {
                id: next_id,
                name,
                column: column.clone(),
                columns: stored_cols,
                unique,
                predicate,
                vector: None,
                raw_sql,
                force_index_id_ns: false,
            };
            if !new_def.uses_index_id_ns()
                && schema.indexes.iter().any(|d| {
                    d.vector.is_none()
                        && !d.uses_index_id_ns()
                        && d.unique == unique
                        && d.column.eq_ignore_ascii_case(&column)
                })
            {
                new_def.force_index_id_ns = true;
            }
            if unique {
                let read_ts = sess.txn.as_ref().unwrap().read_ts;
                let live = crate::sql::exec::scan::visible_rows(&shared.store, &schema, read_ts)?;
                let merged = crate::sql::tx::merge_rows(&schema, live, sess.txn.as_ref().unwrap())?;
                let iref = crate::sql::index::IndexRef::of(&new_def);
                crate::sql::index::maintain::assert_no_duplicates(&schema, &iref, &merged)?;
            }
            schema.indexes.push(new_def);
            let txn = sess.txn.as_mut().expect("in txn");
            txn.staged_schemas
                .insert(table.to_ascii_lowercase(), Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::UpdateTable(schema));
            Ok(ExecOutcome::Ok)
        }
        Statement::DropIndex {
            name,
            table,
            if_exists,
        } => {
            let mut schema = if table.is_empty() {
                let found = list_effective_tables(shared, sess.txn.as_ref())
                    .into_iter()
                    .find(|s| s.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(&name)));
                match found {
                    Some(s) => s,
                    None if if_exists => return Ok(ExecOutcome::Ok),
                    None => {
                        return Err(SqlError::new(
                            ErrorCode::BadField,
                            format!("index '{name}' does not exist"),
                        ))
                    }
                }
            } else {
                lookup_effective(shared, sess.txn.as_ref(), &table)?
                    .ok_or_else(|| SqlError::no_such_table(&table))?
            };
            let tbl_key = schema.name.to_ascii_lowercase();
            let before = schema.indexes.len();
            schema
                .indexes
                .retain(|i| !i.name.eq_ignore_ascii_case(&name));
            if schema.indexes.len() == before {
                if if_exists {
                    return Ok(ExecOutcome::Ok);
                }
                return Err(SqlError::new(
                    ErrorCode::BadField,
                    format!("index '{name}' does not exist on table '{}'", schema.name),
                ));
            }
            let txn = sess.txn.as_mut().expect("in txn");
            txn.staged_schemas.insert(tbl_key, Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::UpdateTable(schema));
            Ok(ExecOutcome::Ok)
        }
        Statement::AddColumn {
            table,
            column,
            if_not_exists,
        } => {
            let mut schema = lookup_effective(shared, sess.txn.as_ref(), &table)?
                .ok_or_else(|| SqlError::no_such_table(&table))?;
            if schema.column_index(&column.name).is_some() {
                if if_not_exists {
                    return Ok(ExecOutcome::Ok);
                }
                return Err(SqlError::new(
                    ErrorCode::DupEntry,
                    format!("duplicate column '{}'", column.name),
                ));
            }
            if !column.nullable
                && matches!(
                    column.default,
                    None | Some(ColumnDefault::Literal(Value::Null))
                )
            {
                return Err(SqlError::new(
                    ErrorCode::BadNull,
                    format!(
                        "Cannot add a NOT NULL column '{}' with default value NULL",
                        column.name
                    ),
                ));
            }
            if schema.base_column_count.is_none() {
                schema.base_column_count = Some(schema.columns.len());
            }
            let pad_val = match &column.default {
                Some(ColumnDefault::Literal(v)) => v.clone(),
                Some(ColumnDefault::DatetimeNow) => {
                    Value::Str(crate::sql::temporal::format_datetime(
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_micros() as i64)
                            .unwrap_or(0),
                    ))
                }
                None => Value::Null,
            };
            schema.columns.push(ColumnDef {
                name: column.name,
                sql_type: column.sql_type,
                nullable: column.nullable,
                default: column.default,
            });
            let txn = sess.txn.as_mut().expect("in txn");
            let target_len = schema.columns.len();
            for ((tid, _), w) in txn.writes.iter_mut() {
                if *tid == schema.id {
                    if let crate::sql::tx::TxnWrite::Row(vals) = w {
                        while vals.len() < target_len {
                            vals.push(pad_val.clone());
                        }
                    }
                }
            }
            txn.staged_schemas
                .insert(table.to_ascii_lowercase(), Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::UpdateTable(schema));
            Ok(ExecOutcome::Ok)
        }
        Statement::RenameTable { from, to } => {
            let mut schema = lookup_effective(shared, sess.txn.as_ref(), &from)?
                .ok_or_else(|| SqlError::no_such_table(&from))?;
            if !from.eq_ignore_ascii_case(&to)
                && lookup_effective(shared, sess.txn.as_ref(), &to)?.is_some()
            {
                return Err(SqlError::new(
                    ErrorCode::TableExists,
                    format!("table '{to}' already exists"),
                ));
            }
            let old_name = schema.name.clone();
            schema.name = to.clone();
            let txn = sess.txn.as_mut().expect("in txn");
            txn.staged_schemas
                .insert(old_name.to_ascii_lowercase(), None);
            txn.staged_schemas
                .insert(to.to_ascii_lowercase(), Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::RenameTable {
                from: old_name,
                schema,
            });
            Ok(ExecOutcome::Ok)
        }
        Statement::DropColumn {
            table,
            column,
            if_exists,
        } => {
            let mut schema = lookup_effective(shared, sess.txn.as_ref(), &table)?
                .ok_or_else(|| SqlError::no_such_table(&table))?;
            let Some(pos) = schema.column_index(&column) else {
                if if_exists {
                    return Ok(ExecOutcome::Ok);
                }
                return Err(SqlError::new(
                    ErrorCode::BadField,
                    format!("unknown column '{column}' in '{table}'"),
                ));
            };
            if schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&column)) {
                return Err(SqlError::unsupported(format!(
                    "DROP PRIMARY KEY column '{column}'"
                )));
            }
            if let Some(ix) = schema.indexes.iter().find(|ix| {
                ix.column.eq_ignore_ascii_case(&column)
                    || ix.columns.iter().any(|c| {
                        c.name.eq_ignore_ascii_case(&column)
                            || c.expr_sql.as_deref().is_some_and(|e| {
                                e.to_ascii_lowercase()
                                    .contains(&column.to_ascii_lowercase())
                            })
                    })
            }) {
                return Err(SqlError::unsupported(format!(
                    "error in index '{}' after drop column: no such column: {column}",
                    ix.name
                )));
            }
            let read_ts = sess.txn.as_ref().unwrap().read_ts;
            let live = crate::sql::exec::scan::visible_rows(&shared.store, &schema, read_ts)?;
            let merged = crate::sql::tx::merge_rows(&schema, live, sess.txn.as_ref().unwrap())?;
            let old_schema = schema.clone();
            schema.columns.remove(pos);
            schema.base_column_count = None;
            schema.raw_sql = None;
            let txn = sess.txn.as_mut().expect("in txn");
            for mut vals in merged {
                let pk = crate::sql::storage::row::pk_encode_row(&old_schema, &vals)
                    .map_err(SqlError::from)?;
                if pos < vals.len() {
                    vals.remove(pos);
                }
                txn.writes
                    .insert((schema.id, pk), crate::sql::tx::TxnWrite::Row(vals));
            }
            txn.staged_schemas
                .insert(table.to_ascii_lowercase(), Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::UpdateTable(schema));
            Ok(ExecOutcome::Ok)
        }
        Statement::RenameColumn {
            table,
            old_name,
            new_name,
        } => {
            let mut schema = lookup_effective(shared, sess.txn.as_ref(), &table)?
                .ok_or_else(|| SqlError::no_such_table(&table))?;
            let Some(pos) = schema.column_index(&old_name) else {
                return Err(SqlError::new(
                    ErrorCode::BadField,
                    format!("unknown column '{old_name}' in '{table}'"),
                ));
            };
            if schema.column_index(&new_name).is_some() && !old_name.eq_ignore_ascii_case(&new_name)
            {
                return Err(SqlError::new(
                    ErrorCode::DupEntry,
                    format!("duplicate column '{new_name}' in '{table}'"),
                ));
            }
            schema.columns[pos].name = new_name.clone();
            for pk in &mut schema.pk {
                if pk.eq_ignore_ascii_case(&old_name) {
                    *pk = new_name.clone();
                }
            }
            if schema
                .auto_increment
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&old_name))
            {
                schema.auto_increment = Some(new_name.clone());
            }
            for idx in &mut schema.indexes {
                if idx.column.eq_ignore_ascii_case(&old_name) {
                    idx.column = new_name.clone();
                }
                for ic in &mut idx.columns {
                    if ic.expr_sql.is_none() && ic.name.eq_ignore_ascii_case(&old_name) {
                        ic.name = new_name.clone();
                    }
                }
            }
            schema.raw_sql = None;
            let txn = sess.txn.as_mut().expect("in txn");
            txn.staged_schemas
                .insert(table.to_ascii_lowercase(), Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::UpdateTable(schema));
            Ok(ExecOutcome::Ok)
        }
        _ => Err(SqlError::new(
            ErrorCode::TxnDdl,
            "DDL not allowed inside a transaction".to_string(),
        )),
    }
}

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

fn next_effective_table_id(shared: &Shared, txn: Option<&Txn>) -> u32 {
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
