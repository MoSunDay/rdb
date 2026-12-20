//! Transactional DDL staging, overlay lookup, atomic COMMIT publish +
//! `SchemaCache` invalidation, and zero-residue ROLLBACK (`03-4`).

use std::collections::BTreeMap;

use crate::sql::exec::ddl::{catalog_txn, CatalogMutation, DdlPlan};
use crate::sql::exec::trigger::trigger_key;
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
    CreateTrigger(TriggerDef),
    DropTrigger(String),
}

/// Effective catalog lookup honoring an open transaction's staged schema overlay.
pub(crate) fn lookup_effective(
    shared: &Shared,
    txn: Option<&Txn>,
    table: &str,
) -> SqlResult<Option<TableSchema>> {
    if let Some(t) = txn {
        if let Some(entry) = t.staged_schemas.get(&table.to_ascii_lowercase()) {
            return Ok(entry.clone());
        }
    }
    catalog::lookup(shared, table).map_err(SqlError::from)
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
            for (next_idx_id, ix) in (1u32..).zip(indexes) {
                schema.indexes.push(IndexDef {
                    id: next_idx_id,
                    name: ix.name,
                    column: ix.column,
                    columns: ix.columns,
                    unique: ix.unique,
                    predicate: None,
                    vector: None,
                });
            }
            let txn = sess.txn.as_mut().expect("in txn");
            txn.staged_schemas
                .insert(name.to_ascii_lowercase(), Some(schema.clone()));
            txn.staged_ddl.push(TxnDdlOp::CreateTable(schema));
            Ok(ExecOutcome::Ok)
        }
        Statement::DropTable { name, if_exists } => {
            if lookup_effective(shared, sess.txn.as_ref(), &name)?.is_none() {
                if if_exists {
                    return Ok(ExecOutcome::Ok);
                }
                return Err(SqlError::no_such_table(&name));
            }
            let txn = sess.txn.as_mut().expect("in txn");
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
            let next_id = schema.indexes.iter().map(|i| i.id).max().unwrap_or(0) + 1;
            schema.indexes.push(IndexDef {
                id: next_id,
                name,
                column,
                columns,
                unique,
                predicate,
                vector: None,
            });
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
            let mut schema = lookup_effective(shared, sess.txn.as_ref(), &table)?
                .ok_or_else(|| SqlError::no_such_table(&table))?;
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
                    format!("index '{name}' does not exist on table '{table}'"),
                ));
            }
            let txn = sess.txn.as_mut().expect("in txn");
            txn.staged_schemas
                .insert(table.to_ascii_lowercase(), Some(schema.clone()));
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
            schema.columns.push(ColumnDef {
                name: column.name,
                sql_type: column.sql_type,
                nullable: column.nullable,
                default: column.default,
            });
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

/// Atomically publish all staged DDL operations into the Raft catalog and
/// invalidate the in-memory `SchemaCache`.
pub(crate) async fn commit_staged_ddl(shared: &Shared, ops: Vec<TxnDdlOp>) -> SqlResult<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let _ = catalog_txn(shared, move |raft| {
        let mut mutations = Vec::new();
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
                TxnDdlOp::DropTable(name) => {
                    if let Some(existing) = catalog::lookup_state(raft, &name)? {
                        mutations.push(CatalogMutation::Drop(existing));
                    }
                }
                TxnDdlOp::CreateTrigger(def) => {
                    let key = trigger_key(&def.name);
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
