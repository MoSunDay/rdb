//! Atomic DML integrity orchestrator (`03-4`): coordinates `CHECK`,
//! `FOREIGN KEY` validation & O(log N) `ON DELETE CASCADE/SET NULL/RESTRICT`,
//! and `BEFORE`/`AFTER` trigger execution inside a single atomic transaction.

use crate::sql::exec::constraints::{
    cascade_deletes, validate_checks_batch, validate_fks_on_put, validate_parent_updates,
};
use crate::sql::exec::constraints_io::apply_multi_table_writes;
use crate::sql::exec::trigger::{fire_triggers, has_triggers_for};
use crate::sql::exec::write::{apply_writes_raw, pk_key_of, RowWrite};
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::parse::error::SqlResult;
use crate::sql::storage::schema::{TableSchema, TriggerEvent, TriggerTiming};
use crate::sql::tx;
use crate::state::Shared;

pub(crate) async fn apply_with_integrity_and_triggers(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    writes: &[RowWrite],
    read_ts: u64,
    affected: u64,
) -> SqlResult<Option<ExecOutcome>> {
    if writes.is_empty() {
        return Ok(None);
    }
    let event = classify_event(writes);
    let has_trigs = has_triggers_for(shared, sess, &schema.name, event);

    if has_trigs && sess.txn.is_none() {
        shared.sql_ts.sync_cursor_frontier();
        let implicit_txn = tx::begin(&shared.sql_ts);
        let imp_ts = implicit_txn.read_ts;
        sess.txn = Some(implicit_txn);
        let run = run_inside_txn(shared, sess, schema, writes, imp_ts, affected, event, true).await;
        match run {
            Ok(out) => {
                if let Some(t) = sess.txn.take() {
                    tx::commit_with_sync(shared, t, sess.pragmas.synchronous).await?;
                }
                return Ok(Some(out));
            }
            Err(e) => {
                if let Some(t) = sess.txn.take() {
                    tx::rollback(&shared.sql_ts, t);
                }
                return Err(e);
            }
        }
    }

    if has_trigs {
        let out =
            run_inside_txn(shared, sess, schema, writes, read_ts, affected, event, true).await?;
        return Ok(Some(out));
    }

    validate_all_constraints(shared, sess, schema, writes, read_ts)?;
    let cascades = cascade_deletes(shared, sess, schema, writes, read_ts)?;
    if cascades.is_empty() {
        return Ok(None);
    }

    if sess.txn.is_some() {
        stage_writes_into_txn(sess, schema, writes)?;
        for (cschema, cwrites) in &cascades {
            stage_writes_into_txn(sess, cschema, cwrites)?;
        }
        return Ok(Some(ExecOutcome::Affected(affected)));
    }

    let mut batches = Vec::with_capacity(1 + cascades.len());
    batches.push((schema.clone(), clone_writes(writes)));
    batches.extend(cascades);
    apply_multi_table_writes(shared, read_ts, batches).await?;
    Ok(Some(ExecOutcome::Affected(affected)))
}

#[allow(clippy::too_many_arguments)]
async fn run_inside_txn(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    writes: &[RowWrite],
    read_ts: u64,
    affected: u64,
    event: TriggerEvent,
    fire_trigs: bool,
) -> SqlResult<ExecOutcome> {
    if fire_trigs {
        for w in writes {
            let old_r = w.deletes.first().map(|(_, r)| r.as_slice());
            let new_r = w.put.as_deref();
            fire_triggers(
                shared,
                sess,
                schema,
                TriggerTiming::Before,
                event,
                old_r,
                new_r,
            )
            .await?;
        }
    }
    validate_all_constraints(shared, sess, schema, writes, read_ts)?;
    let cascades = cascade_deletes(shared, sess, schema, writes, read_ts)?;
    let _ = apply_writes_raw(
        shared,
        sess,
        schema,
        clone_writes(writes),
        read_ts,
        affected,
    )
    .await?;
    for (cschema, cwrites) in &cascades {
        stage_writes_into_txn(sess, cschema, cwrites)?;
    }
    if fire_trigs {
        for w in writes {
            let old_r = w.deletes.first().map(|(_, r)| r.as_slice());
            let new_r = w.put.as_deref();
            fire_triggers(
                shared,
                sess,
                schema,
                TriggerTiming::After,
                event,
                old_r,
                new_r,
            )
            .await?;
        }
    }
    Ok(ExecOutcome::Affected(affected))
}

fn validate_all_constraints(
    shared: &Shared,
    sess: &SqlSession,
    schema: &TableSchema,
    writes: &[RowWrite],
    read_ts: u64,
) -> SqlResult<()> {
    validate_checks_batch(shared, schema, writes)?;
    validate_fks_on_put(shared, sess, schema, writes, read_ts)?;
    validate_parent_updates(shared, sess, schema, writes, read_ts)?;
    Ok(())
}

fn stage_writes_into_txn(
    sess: &mut SqlSession,
    schema: &TableSchema,
    writes: &[RowWrite],
) -> SqlResult<()> {
    let Some(txn) = sess.txn.as_mut() else {
        return Err(crate::sql::parse::error::SqlError::new(crate::sql::parse::error::ErrorCode::Unknown, "missing active transaction"));
    };
    for w in writes {
        let put_pk = match &w.put {
            Some(vals) => Some(pk_key_of(schema, vals)?),
            None => None,
        };
        let mut put_old = None;
        for (pk, old_vals) in &w.deletes {
            if put_pk.as_ref() == Some(pk) {
                put_old = Some(old_vals.clone());
            } else {
                tx::stage_delete_with_old(txn, schema, pk.clone(), Some(old_vals.clone()))?;
            }
        }
        if let Some(vals) = &w.put {
            tx::stage_upsert_with_old(txn, schema, vals.clone(), put_old)?;
        }
    }
    Ok(())
}

fn clone_writes(writes: &[RowWrite]) -> Vec<RowWrite> {
    writes
        .iter()
        .map(|w| RowWrite {
            deletes: w.deletes.clone(),
            put: w.put.clone(),
        })
        .collect()
}

fn classify_event(writes: &[RowWrite]) -> TriggerEvent {
    let any_put = writes.iter().any(|w| w.put.is_some());
    let any_del = writes.iter().any(|w| !w.deletes.is_empty());
    match (any_del, any_put) {
        (false, true) => TriggerEvent::Insert,
        (true, false) => TriggerEvent::Delete,
        _ => TriggerEvent::Update,
    }
}
