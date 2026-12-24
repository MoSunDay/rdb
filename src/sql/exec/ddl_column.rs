//! `ALTER TABLE t DROP COLUMN` & `RENAME COLUMN` execution helpers.

use std::sync::Arc;

use crate::sql::exec::ddl::{catalog_txn, CatalogMutation, DdlPlan};
use crate::sql::exec::{scan, ExecOutcome};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::{catalog, row};
use crate::state::Shared;
use crate::store::{ops, WriteBatch};

/// `ALTER TABLE t DROP COLUMN [IF EXISTS] c`: remove column metadata and rewrite live rows.
pub(crate) async fn drop_column(
    shared: &Shared,
    table: &str,
    column: &str,
    if_exists: bool,
) -> SqlResult<ExecOutcome> {
    let Some(old_schema) = catalog::lookup(shared, table).map_err(SqlError::from)? else {
        return Err(SqlError::no_such_table(table));
    };
    let Some(pos) = old_schema.column_index(column) else {
        if if_exists {
            return Ok(ExecOutcome::Ok);
        }
        return Err(SqlError::new(
            ErrorCode::BadField,
            format!("unknown column '{column}' in '{table}'"),
        ));
    };
    if old_schema.pk.iter().any(|p| p.eq_ignore_ascii_case(column)) {
        return Err(SqlError::unsupported(format!(
            "DROP PRIMARY KEY column '{column}'"
        )));
    }
    if let Some(ix) = old_schema.indexes.iter().find(|ix| {
        ix.column.eq_ignore_ascii_case(column)
            || ix.columns.iter().any(|c| {
                c.name.eq_ignore_ascii_case(column)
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
    let now = shared.sql_ts.now();
    let live_rows = scan::visible_rows(&shared.store, &old_schema, now)?;
    let (table_s, col_s) = (table.to_string(), column.to_string());
    let plan = catalog_txn(shared, move |raft| {
        let mut schema = catalog::lookup_state(raft, &table_s)?
            .ok_or_else(|| SqlError::no_such_table(&table_s))?;
        let Some(p) = schema.column_index(&col_s) else {
            return Ok(DdlPlan::noop());
        };
        schema.columns.remove(p);
        schema.base_column_count = None;
        schema.raw_sql = None;
        Ok(DdlPlan {
            mutations: vec![CatalogMutation::Put(schema.clone())],
            schema: Some(schema),
            changed: true,
        })
    })
    .await?;
    if let Some(new_schema) = plan.schema {
        if !live_rows.is_empty() {
            let (ts, _guard) = shared.sql_ts.begin_commit(live_rows.len() as u64, now);
            let mut batch = WriteBatch::default();
            for (next_ts, mut vals) in (ts.start..).zip(live_rows) {
                if pos < vals.len() {
                    vals.remove(pos);
                }
                let pk = row::pk_encode_row(&new_schema, &vals).map_err(SqlError::from)?;
                let slot = row::row_slot(&new_schema, &pk);
                let val = row::encode_row(&new_schema, &vals).map_err(SqlError::from)?;
                crate::sql::storage::latest::put_version_and_shadow(
                    &mut batch,
                    &new_schema,
                    slot,
                    &pk,
                    next_ts,
                    val,
                );
            }
            ops::batch_write_async(Arc::clone(&shared.store), batch)
                .await
                .map_err(SqlError::from)?;
        }
    }
    Ok(ExecOutcome::Ok)
}

/// `ALTER TABLE t RENAME COLUMN old TO new`: O(1) metadata rename (physical rows are positional).
pub(crate) async fn rename_column(
    shared: &Shared,
    table: &str,
    old_name: &str,
    new_name: &str,
) -> SqlResult<ExecOutcome> {
    let (table_s, old_s, new_s) = (
        table.to_string(),
        old_name.to_string(),
        new_name.to_string(),
    );
    catalog_txn(shared, move |raft| {
        let mut schema = catalog::lookup_state(raft, &table_s)?
            .ok_or_else(|| SqlError::no_such_table(&table_s))?;
        let Some(pos) = schema.column_index(&old_s) else {
            return Err(SqlError::new(
                ErrorCode::BadField,
                format!("unknown column '{old_s}' in '{table_s}'"),
            ));
        };
        if schema.column_index(&new_s).is_some() && !old_s.eq_ignore_ascii_case(&new_s) {
            return Err(SqlError::new(
                ErrorCode::DupEntry,
                format!("duplicate column '{new_s}' in '{table_s}'"),
            ));
        }
        schema.columns[pos].name = new_s.clone();
        for pk in &mut schema.pk {
            if pk.eq_ignore_ascii_case(&old_s) {
                *pk = new_s.clone();
            }
        }
        if schema
            .auto_increment
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(&old_s))
        {
            schema.auto_increment = Some(new_s.clone());
        }
        for idx in &mut schema.indexes {
            if idx.column.eq_ignore_ascii_case(&old_s) {
                idx.column = new_s.clone();
            }
            for ic in &mut idx.columns {
                if ic.expr_sql.is_none() && ic.name.eq_ignore_ascii_case(&old_s) {
                    ic.name = new_s.clone();
                }
            }
        }
        schema.raw_sql = None;
        Ok(DdlPlan {
            mutations: vec![CatalogMutation::Put(schema.clone())],
            schema: Some(schema),
            changed: true,
        })
    })
    .await?;
    Ok(ExecOutcome::Ok)
}
