//! TRUNCATE / RENAME TABLE / ADD COLUMN DDL ops split from `ddl_alter.rs` (`26-4`).

use super::*;

/// `TRUNCATE TABLE t`: swap the table id (see the module doc), reset
/// the AUTO_INCREMENT counter, purge columnar segments of the old id.
pub(crate) async fn truncate_table(shared: &Shared, name: &str) -> SqlResult<ExecOutcome> {
    let table = name.to_string();
    // `plan.schema` echoes the PRE-swap schema: the old table_id is
    // what the columnar segments are keyed by.
    let plan = catalog_txn(shared, move |raft| {
        let mut schema =
            catalog::lookup_state(raft, &table)?.ok_or_else(|| SqlError::no_such_table(&table))?;
        let old = schema.clone();
        // Same definition, fresh id: Drop queues the id-less name
        // tombstone PLUS the `sql_dropped/<old id>` marker -- the side
        // entry is what makes every physical key of the old id
        // unreachable-and-collectable, and it lives under its own key,
        // so the same-name Put below cannot erase it (GC reclaims the
        // old id's bytes in the background).
        schema.id = alloc_table_id(raft);
        let mut mutations = vec![
            CatalogMutation::Drop(old.clone()),
            CatalogMutation::Put(schema),
        ];
        if old.auto_increment.is_some() {
            mutations.push(CatalogMutation::Kv {
                key: catalog::sequence_key(&table),
                value: "1".to_string(),
            });
        }
        Ok(DdlPlan {
            mutations,
            schema: Some(old),
            changed: true,
        })
    })
    .await?;
    let Some(old) = plan.schema else {
        return Ok(ExecOutcome::Ok);
    };
    if old.engine.is_columnar() {
        crate::sql::columnar::commit::drop_table_segments(shared, old.id).await?;
    }
    Ok(ExecOutcome::Ok)
}

/// `RENAME TABLE a TO b`: catalog swap at a new name, same table_id,
/// sequence counter key moved verbatim (batch reservations survive).
pub(crate) async fn rename_table(shared: &Shared, from: &str, to: &str) -> SqlResult<ExecOutcome> {
    let (from, to) = (from.to_string(), to.to_string());
    catalog_txn(shared, move |raft| {
        let mut schema =
            catalog::lookup_state(raft, &from)?.ok_or_else(|| SqlError::no_such_table(&from))?;
        // Target must be free: case-insensitive over the live tables
        // (identifier lookups are case-insensitive engine-wide); a
        // case-only rename of the same table is allowed.
        if let Some(clash) = catalog::list_tables_state(raft)
            .into_iter()
            .find(|s| s.name.eq_ignore_ascii_case(&to) && !s.name.eq_ignore_ascii_case(&from))
        {
            return Err(SqlError::new(
                ErrorCode::TableExists,
                format!("table '{}' already exists", clash.name),
            ));
        }
        // Counter moves by raw value: reservations (persisted batches
        // ahead of the handed-out ids) must not regress on rename.
        let old_seq = state::raft_get(raft, &catalog::sequence_key(&from));
        let old_name = schema.name.clone();
        schema.name = to.clone();
        // RENAME must NOT emit `CatalogMutation::Drop`: the id stays
        // live under the new name, and a Drop would ALSO queue the
        // `sql_dropped/<id>` marker, sending the MVCC GC after every
        // row of the renamed table. The old name only needs the
        // id-less tombstone (empty value: readers treat it as absent);
        // ids retire solely via the side entry on a real DROP/TRUNCATE.
        let mut mutations = vec![
            CatalogMutation::Kv {
                key: catalog::catalog_key(&old_name),
                value: String::new(),
            },
            CatalogMutation::Put(schema),
        ];
        if !old_seq.is_empty() {
            mutations.push(CatalogMutation::Kv {
                key: catalog::sequence_key(&to),
                value: old_seq,
            });
        }
        mutations.push(CatalogMutation::Kv {
            key: catalog::sequence_key(&old_name),
            value: String::new(),
        });
        Ok(DdlPlan {
            mutations,
            schema: None,
            changed: true,
        })
    })
    .await?;
    Ok(ExecOutcome::Ok)
}

/// `ALTER TABLE <table> ADD [COLUMN] [IF NOT EXISTS] <col_def>` (03-2).
pub(crate) async fn add_column(
    shared: &Shared,
    table: &str,
    column: crate::sql::parse::ast::ColumnSpec,
    if_not_exists: bool,
) -> SqlResult<ExecOutcome> {
    let table_name = table.to_string();
    let _plan = catalog_txn(shared, move |raft| {
        let mut schema = catalog::lookup_state(raft, &table_name)?
            .ok_or_else(|| SqlError::no_such_table(&table_name))?;
        if schema.engine.is_columnar() {
            return Err(SqlError::unsupported(format!(
                "ALTER TABLE ADD COLUMN on columnar table '{table_name}'"
            )));
        }
        if schema.column_index(&column.name).is_some() {
            if if_not_exists {
                return Ok(DdlPlan::noop());
            }
            return Err(SqlError::new(
                ErrorCode::DupEntry,
                format!("duplicate column '{}'", column.name),
            ));
        }
        if !column.nullable
            && matches!(
                column.default,
                None | Some(crate::sql::storage::schema::ColumnDefault::Literal(
                    crate::sql::storage::schema::Value::Null
                ))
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
        schema.columns.push(crate::sql::storage::schema::ColumnDef {
            name: column.name.clone(),
            sql_type: column.sql_type,
            nullable: column.nullable,
            default: column.default.clone(),
        });
        schema.raw_sql = None;
        Ok(DdlPlan {
            mutations: vec![CatalogMutation::Put(schema)],
            schema: None,
            changed: true,
        })
    })
    .await?;
    crate::sql::exec::select_htap::invalidate_store(&shared.store);
    Ok(ExecOutcome::Ok)
}
