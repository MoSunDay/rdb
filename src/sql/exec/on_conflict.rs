//! SQLite `INSERT OR IGNORE` & `ON CONFLICT (...) DO NOTHING | DO UPDATE` executor (03-2).
//!
//! Atomicity & redline semantics:
//! - Single statement evaluates all conflict decisions against a rolling `ConflictView`
//!   (reusing `upsert.rs` snapshot & overlay machinery), then commits in one batch.
//! - Rows skipped by `INSERT OR IGNORE`, `DO NOTHING`, or `DO UPDATE WHERE false`
//!   emit ZERO writes and NEVER appear in `RETURNING`.

use crate::sql::exec::expr::{eval, truthy};
use crate::sql::exec::insert_common::{bad_field, subst_values};
use crate::sql::exec::returning::{project_returning, validate_returning};
use crate::sql::exec::scan;
use crate::sql::exec::upsert::{
    conflict_view, overlay_write, row_at, unique_indexes, unique_owner_row, ConflictView,
};
use crate::sql::exec::write::{
    apply_assignments, apply_writes, pk_dup_entry, pk_key_of, single_table_scope, RowWrite,
};
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index::dup_entry;
use crate::sql::parse::ast::{OnConflictClause, OnConflictDo, SelectItem};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{TableSchema, Value};
use crate::state::Shared;

#[derive(Debug, Clone, Copy)]
enum ConflictTargetKind {
    Any,
    PrimaryKey,
    UniqueIndex(usize),
}

/// Execute `INSERT OR IGNORE` (with optional `RETURNING`).
pub(crate) async fn run_ignore(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    incoming: Vec<Vec<Value>>,
    returning: &[SelectItem],
) -> SqlResult<ExecOutcome> {
    validate_returning(schema, returning)?;
    let mut view = conflict_view(shared, schema, sess.txn.as_ref(), &incoming)?;
    let read_ts = view.read_ts;
    let mut writes: Vec<RowWrite> = Vec::new();
    let mut returned: Vec<Vec<Value>> = Vec::new();
    for row in incoming {
        if find_target_conflict(&view, schema, &row, ConflictTargetKind::Any)?.is_some() {
            continue;
        }
        writes.push(RowWrite {
            deletes: Vec::new(),
            put: Some(row.clone()),
        });
        overlay_write(&mut view, schema, writes.last().expect("pushed"))?;
        if !returning.is_empty() {
            returned.push(row);
        }
    }
    let affected = writes.len() as u64;
    if !writes.is_empty() {
        let _ = apply_writes(shared, sess, schema, writes, read_ts, affected).await?;
    }
    if !returning.is_empty() {
        project_returning(schema, returning, &returned)
    } else {
        Ok(ExecOutcome::Affected(affected))
    }
}

/// Execute `INSERT ... ON CONFLICT [(cols)] DO NOTHING | DO UPDATE SET ... [WHERE ...] [RETURNING ...]`.
pub(crate) async fn run_on_conflict(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    incoming: Vec<Vec<Value>>,
    clause: &OnConflictClause,
    returning: &[SelectItem],
) -> SqlResult<ExecOutcome> {
    validate_returning(schema, returning)?;
    let target = resolve_target(schema, &clause.target_columns)?;
    let scope = single_table_scope(schema);

    if let OnConflictDo::DoUpdate {
        assignments,
        filter,
    } = &clause.action
    {
        for (col, expr) in assignments {
            schema.column_index(col).ok_or_else(|| bad_field(col))?;
            scan::check_expr(expr, &scope)?;
        }
        if let Some(f) = filter {
            scan::check_expr(f, &scope)?;
        }
    }

    let mut view = conflict_view(shared, schema, sess.txn.as_ref(), &incoming)?;
    let read_ts = view.read_ts;
    let mut writes: Vec<RowWrite> = Vec::new();
    let mut returned: Vec<Vec<Value>> = Vec::new();
    let mut affected = 0u64;

    for row in incoming {
        let target_hit = find_target_conflict(&view, schema, &row, target)?;
        let Some((cpk, crow)) = target_hit else {
            // No hit on the ON CONFLICT target: check non-target PK/unique constraints loudly.
            assert_no_other_conflict(shared, sess, &view, schema, &row, None)?;
            writes.push(RowWrite {
                deletes: Vec::new(),
                put: Some(row.clone()),
            });
            overlay_write(&mut view, schema, writes.last().expect("pushed"))?;
            if !returning.is_empty() {
                returned.push(row);
            }
            affected += 1;
            continue;
        };

        match &clause.action {
            OnConflictDo::DoNothing => continue,
            OnConflictDo::DoUpdate {
                assignments,
                filter,
            } => {
                if let Some(pred) = filter {
                    let bound_pred = subst_values(pred, schema, &row)?;
                    if !truthy(&eval(&bound_pred, &scope, &crow)?)? {
                        // DO UPDATE WHERE false -> skip row completely (excluded from RETURNING).
                        continue;
                    }
                }
                let mut bound_assigns = Vec::with_capacity(assignments.len());
                for (col, expr) in assignments {
                    bound_assigns.push((col.clone(), subst_values(expr, schema, &row)?));
                }
                let new = apply_assignments(schema, &scope, &crow, &bound_assigns)?;
                assert_no_other_conflict(shared, sess, &view, schema, &new, Some(&cpk))?;
                writes.push(RowWrite {
                    deletes: vec![(cpk, crow)],
                    put: Some(new.clone()),
                });
                overlay_write(&mut view, schema, writes.last().expect("pushed"))?;
                if !returning.is_empty() {
                    returned.push(new);
                }
                affected += 1;
            }
        }
    }

    if !writes.is_empty() {
        let _ = apply_writes(shared, sess, schema, writes, read_ts, affected).await?;
    }
    if !returning.is_empty() {
        project_returning(schema, returning, &returned)
    } else {
        Ok(ExecOutcome::Affected(affected))
    }
}

fn resolve_target(schema: &TableSchema, target_cols: &[String]) -> SqlResult<ConflictTargetKind> {
    if target_cols.is_empty() {
        return Ok(ConflictTargetKind::Any);
    }
    if cols_match_set(&schema.pk, target_cols) {
        return Ok(ConflictTargetKind::PrimaryKey);
    }
    for (uidx, (_, def)) in unique_indexes(schema).into_iter().enumerate() {
        let idx_cols: Vec<String> = def
            .effective_columns()
            .into_iter()
            .map(|c| c.name)
            .collect();
        if cols_match_set(&idx_cols, target_cols) {
            return Ok(ConflictTargetKind::UniqueIndex(uidx));
        }
    }
    Err(SqlError::new(
        ErrorCode::Parse,
        format!(
            "ON CONFLICT clause ({}) does not match any PRIMARY KEY or UNIQUE constraint",
            target_cols.join(", ")
        ),
    ))
}

fn cols_match_set(a: &[String], b: &[String]) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|x| b.iter().any(|y| x.eq_ignore_ascii_case(y)))
}

fn find_target_conflict(
    view: &ConflictView,
    schema: &TableSchema,
    incoming: &[Value],
    target: ConflictTargetKind,
) -> SqlResult<Option<(Vec<u8>, Vec<Value>)>> {
    let pk = pk_key_of(schema, incoming)?;
    if matches!(
        target,
        ConflictTargetKind::Any | ConflictTargetKind::PrimaryKey
    ) {
        if let Some(r) = row_at(view, &pk) {
            return Ok(Some((pk, r.clone())));
        }
    }
    if matches!(target, ConflictTargetKind::PrimaryKey) {
        return Ok(None);
    }
    let uqs = unique_indexes(schema);
    for (uidx, (_, def)) in uqs.into_iter().enumerate() {
        if let ConflictTargetKind::UniqueIndex(want) = target {
            if uidx != want {
                continue;
            }
        }
        let Some(owner) = unique_owner_row(view, schema, uidx, def, incoming)? else {
            continue;
        };
        if let Some(r) = row_at(view, &owner) {
            return Ok(Some((owner, r.clone())));
        }
    }
    Ok(None)
}

fn assert_no_other_conflict(
    shared: &Shared,
    sess: &SqlSession,
    view: &ConflictView,
    schema: &TableSchema,
    candidate: &[Value],
    self_pk: Option<&[u8]>,
) -> SqlResult<()> {
    let new_pk = pk_key_of(schema, candidate)?;
    if self_pk != Some(new_pk.as_slice()) {
        let occupied = row_at(view, &new_pk).is_some()
            || (sess.txn.is_none()
                && !view.overlay.contains_key(&new_pk)
                && crate::sql::index::visible_row_at_pk(
                    &shared.store,
                    schema,
                    &new_pk,
                    view.read_ts,
                )
                .map_err(SqlError::from)?
                .is_some());
        if occupied {
            return Err(pk_dup_entry(schema, candidate));
        }
    }
    for (uidx, (pos, def)) in unique_indexes(schema).into_iter().enumerate() {
        let mut owner = unique_owner_row(view, schema, uidx, def, candidate)?;
        if owner.is_none() && sess.txn.is_none() {
            let iref = crate::sql::index::IndexRef::of(def);
            if let Some(disk_owner) =
                crate::sql::index::unique_owner_for_row(&shared.store, schema, &iref, candidate)
                    .map_err(SqlError::from)?
            {
                if !view.overlay.contains_key(&disk_owner) {
                    owner = Some(disk_owner);
                }
            }
        }
        if let Some(o) = owner {
            if self_pk != Some(o.as_slice()) && o != new_pk {
                return Err(dup_entry(&candidate[pos], &def.name));
            }
        }
    }
    Ok(())
}
