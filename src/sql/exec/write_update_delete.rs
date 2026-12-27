//! UPDATE and DELETE executors split from `sql::exec::write` (`26-4`).

use super::*;

pub async fn update(
    shared: &Shared,
    sess: &mut SqlSession,
    stmt: Statement,
) -> SqlResult<ExecOutcome> {
    let Statement::Update {
        table,
        assignments,
        filter,
        order_by,
        limit,
        returning,
        or_ignore,
    } = stmt
    else {
        unreachable!("dispatch maps only Update here");
    };
    let schema = lookup_txn(shared, sess.txn.as_mut(), &table)?;
    if schema.engine.is_columnar() {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!(
                "columnar table '{table}' is append-only in this version: UPDATE is not supported"
            ),
        ));
    }
    crate::sql::exec::returning::validate_returning(&schema, &returning)?;
    if order_by.is_empty()
        && limit.is_none()
        && returning.is_empty()
        && !or_ignore
        && !assignments.is_empty()
        && assignments.len() <= 4
        && schema.ordered_native
        && schema.checks.is_empty()
        && schema.foreign_keys.is_empty()
        && !cluster_spans_remote(shared)
        && !crate::sql::exec::trigger::has_triggers_for(
            shared,
            sess,
            &schema.name,
            crate::sql::storage::constraints_schema::TriggerEvent::Update,
        )
    {
        if let Some(out) = crate::sql::exec::write_apply::try_fast_point_int_update(
            shared,
            sess,
            &schema,
            &assignments,
            filter.as_ref(),
        )
        .await?
        {
            return Ok(out);
        }
    }
    let scope = single_table_scope(&schema);
    for (col, e) in &assignments {
        schema.column_index(col).ok_or_else(|| bad_field(col))?;
        scan::check_expr(e, &scope)?;
    }
    let filter =
        crate::sql::exec::returning::rewrite_dml_filter(shared, sess, &scope, filter).await?;
    if let Some(f) = &filter {
        scan::check_expr(f, &scope)?;
    }
    if let Some(fast_out) = crate::sql::exec::update_in_fast::try_fast_pk_in_update(
        shared,
        sess,
        &schema,
        &assignments,
        filter.as_ref(),
        &order_by,
        limit.as_ref(),
        &returning,
        or_ignore,
    )
    .await?
    {
        return Ok(fast_out);
    }
    if let Some(txn) = sess.txn.as_mut() {
        if !cluster_spans_remote(shared) {
            if let Some(pk) = tx::row_intent::extract_point_pk(&schema, filter.as_ref()) {
                let outcome = tx::row_intent::acquire_for_txn(
                    shared.sql_ts.row_intents(),
                    txn.id,
                    schema.id,
                    &pk,
                    tx::row_intent::DEFAULT_INTENT_TIMEOUT,
                )
                .await;
                if outcome != tx::row_intent::IntentOutcome::TimedOut {
                    tx::row_intent::refresh_snapshot_if_clean(shared, txn, sess.txn_had_read);
                }
            }
        }
    }
    let matched = matched_rows(
        shared,
        &schema,
        &scope,
        filter.as_ref(),
        &order_by,
        limit.as_ref(),
        sess,
    )
    .await?;
    let assignments =
        returning::rewrite_dml_assignments(shared, sess, &scope, &matched, assignments).await?;
    let mut writes: Vec<RowWrite> = Vec::new();
    let mut returned: Vec<Vec<Value>> = Vec::new();
    let mut any_moved = false;
    for old in &matched {
        let new = match apply_assignments(&schema, &scope, old, &assignments) {
            Ok(v) => v,
            Err(_) if or_ignore => continue,
            Err(e) => return Err(e),
        };
        if !returning.is_empty() {
            returned.push(new.clone());
        }
        if new == *old {
            continue;
        }
        let (opk, npk) = (pk_key_of(&schema, old)?, pk_key_of(&schema, &new)?);
        if npk != opk {
            any_moved = true;
        }
        writes.push(RowWrite {
            deletes: vec![(opk, old.clone())],
            put: Some(new),
        });
    }
    if writes.is_empty() {
        let n = if sess.strict_pk {
            matched.len() as u64
        } else {
            0
        };
        return if !returning.is_empty() {
            crate::sql::exec::returning::project_returning(&schema, &returning, &returned)
        } else {
            Ok(ExecOutcome::Affected(n))
        };
    }
    if or_ignore {
        let mut applied = 0u64;
        for w in writes {
            let one = vec![w];
            if any_moved {
                let live = visible_live_rows(shared, &schema, sess).await?;
                if crate::sql::exec::returning::check_moved_pks(&schema, &live, &one).is_err() {
                    continue;
                }
            }
            match apply_writes(shared, sess, &schema, one, crate::sql::tx::pipeline_elr::session_read_ts(shared, sess), 1).await {
                Ok(_) => applied += 1,
                Err(e)
                    if matches!(
                        e.code,
                        ErrorCode::DupEntry
                            | ErrorCode::BadNull
                            | ErrorCode::CheckConstraintViolated
                            | ErrorCode::RowIsReferenced
                            | ErrorCode::NoReferencedRow
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(e),
            }
        }
        return if !returning.is_empty() {
            crate::sql::exec::returning::project_returning(&schema, &returning, &returned)
        } else {
            Ok(ExecOutcome::Affected(applied))
        };
    }
    if any_moved {
        let live = visible_live_rows(shared, &schema, sess).await?;
        crate::sql::exec::returning::check_moved_pks(&schema, &live, &writes)?;
    }
    let affected = if sess.strict_pk {
        matched.len()
    } else {
        writes.len()
    } as u64;
    let out = apply_writes(shared, sess, &schema, writes, crate::sql::tx::pipeline_elr::session_read_ts(shared, sess), affected).await?;
    if !returning.is_empty() {
        crate::sql::exec::returning::project_returning(&schema, &returning, &returned)
    } else {
        Ok(out)
    }
}

pub async fn delete(
    shared: &Shared,
    sess: &mut SqlSession,
    stmt: Statement,
) -> SqlResult<ExecOutcome> {
    let Statement::Delete {
        table,
        filter,
        order_by,
        limit,
        returning,
    } = stmt
    else {
        unreachable!("dispatch maps only Delete here");
    };
    let schema = lookup_txn(shared, sess.txn.as_mut(), &table)?;
    if schema.engine.is_columnar() {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!(
                "columnar table '{table}' is append-only in this version: DELETE is not supported"
            ),
        ));
    }
    crate::sql::exec::returning::validate_returning(&schema, &returning)?;
    let scope = single_table_scope(&schema);
    let filter =
        crate::sql::exec::returning::rewrite_dml_filter(shared, sess, &scope, filter).await?;
    if let Some(f) = &filter {
        scan::check_expr(f, &scope)?;
    }
    if let Some(fast_out) = crate::sql::exec::delete_fast::try_fast_indexed_delete(
        shared,
        sess,
        &schema,
        filter.as_ref(),
        &order_by,
        limit.as_ref(),
        &returning,
    )
    .await?
    {
        return Ok(fast_out);
    }
    let matched = matched_rows(
        shared,
        &schema,
        &scope,
        filter.as_ref(),
        &order_by,
        limit.as_ref(),
        sess,
    )
    .await?;
    let n = matched.len() as u64;
    if n == 0 {
        return if !returning.is_empty() {
            crate::sql::exec::returning::project_returning(&schema, &returning, &[])
        } else {
            Ok(ExecOutcome::Affected(0))
        };
    }
    let returned = if returning.is_empty() {
        Vec::new()
    } else {
        matched.clone()
    };
    let mut writes: Vec<RowWrite> = Vec::with_capacity(matched.len());
    for r in matched {
        writes.push(RowWrite {
            deletes: vec![(pk_key_of(&schema, &r)?, r)],
            put: None,
        });
    }
    let out = apply_writes(shared, sess, &schema, writes, crate::sql::tx::pipeline_elr::session_read_ts(shared, sess), n).await?;
    if !returning.is_empty() {
        crate::sql::exec::returning::project_returning(&schema, &returning, &returned)
    } else {
        Ok(out)
    }
}

pub(super) fn lookup_txn(
    shared: &Shared,
    txn: Option<&mut tx::Txn>,
    table: &str,
) -> SqlResult<std::sync::Arc<TableSchema>> {
    let schema = crate::sql::exec::txn_ddl::lookup_effective_arc(shared, txn.as_deref(), table)?
        .ok_or_else(|| SqlError::no_such_table(table))?;
    if let Some(t) = txn {
        tx::session::cache_schema(t, &schema);
    }
    Ok(schema)
}
