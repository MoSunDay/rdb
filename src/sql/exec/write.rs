//! INSERT / UPDATE / DELETE: autocommitted single-batch writes, or --
//! from M2 on -- staged into the session's open transaction.
//!
//! Every statement first decides its writes PURELY (reading a snapshot
//! that merges the txn's own staged writes). Autocommit mode then stamps
//! the rows from one freshly allocated timestamp range and commits them
//! through the fsync write path; an open transaction instead overlays
//! the decisions onto its write buffer (`tx::stage_*`), flushed once at
//! COMMIT. Reads inside a transaction run at its pinned `read_ts`.
//!
//! The INSERT family (plain / ODKU / REPLACE / INSERT ... SELECT) is
//! decided here and in `exec::upsert` + `exec::insert_select`; every
//! decided statement converges on [`apply_writes`], the one row-batch
//! sink (versions + index ops + write-frontier probe + 2PC-or-local
//! commit).

use crate::sql::exec::returning;

use crate::sql::exec::expr::{coerce, eval};
use crate::sql::exec::insert_common::{bad_field, check_not_null, eval_cells};
use crate::sql::exec::scan::{self, FromScope};
use crate::sql::exec::upsert;
use crate::sql::exec::write_match::{matched_rows, visible_live_rows};
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index;
use crate::sql::parse::ast::{ConflictAction, Expr, InsertSource, Statement};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::schema::{KeyModel, TableSchema, Value};
use crate::sql::tx;
use crate::state::Shared;

pub async fn insert(
    shared: &Shared,
    sess: &mut SqlSession,
    stmt: Statement,
) -> SqlResult<ExecOutcome> {
    let Statement::Insert {
        table,
        columns,
        source,
        conflict,
        returning,
    } = stmt
    else {
        unreachable!("dispatch maps only Insert here");
    };
    let schema = lookup_txn(shared, sess.txn.as_mut(), &table)?;
    if schema.engine.is_columnar() {
        // The explicit conflict paths need the row engine (unique-index
        // reads/migration), and INSERT ... SELECT needs the pre-write
        // materialization semantics; the columnar engine is append-only
        // (ER 1235, same gating family as UPDATE/DELETE below).
        if !matches!(conflict, ConflictAction::Error) || matches!(source, InsertSource::Select(_)) {
            return Err(SqlError::new(
                ErrorCode::NotSupported,
                format!(
                    "columnar table '{table}' is append-only in this version: \
                     {kind} is not supported",
                    kind = crate::sql::exec::returning::conflict_label(&conflict, &source)
                ),
            ));
        }
    }
    // Cluster veto (plan `m2-dml-conflicts` decision point 1, choice
    // (b)): ODKU/REPLACE need the CONFLICTING EXISTING ROW at decide
    // time, and the conflict read runs on the coordinator's local
    // snapshot -- in a multi-node cluster the conflicting row (or its
    // unique-index entry) usually lives on another slot owner, so the
    // decision would silently miss it. A correct cluster conflict read
    // is a per-key gather ahead of the 2PC (>= 1 RPC per probed pk and
    // unique value), over the plan's "<= 2-RPC point read" bar for
    // choice (a). Fails fast here (the forwarding boundary) with
    // ER 1235; standalone / single-band clusters keep full support and
    // e2e asserts this message.
    if !matches!(conflict, ConflictAction::Error) && cluster_spans_remote(shared) {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!(
                "{} is not supported in cluster mode (m2-dml-conflicts decision 1b)",
                crate::sql::exec::returning::conflict_label(&conflict, &source)
            ),
        ));
    }
    // Row sources converge on evaluated cell values first: VALUES
    // tuples evaluate here, a SELECT source materializes to completion
    // BEFORE any write (pre-statement snapshot for same-table reads).
    let cell_rows: Vec<Vec<Value>> = match source {
        InsertSource::LiteralValues(rows) => rows,
        InsertSource::Values(rows) => {
            let all_lits = rows
                .iter()
                .all(|r| r.iter().all(|e| matches!(e, crate::sql::parse::ast::Expr::Lit(_))));
            let mut out = Vec::with_capacity(rows.len());
            if all_lits {
                for exprs in rows {
                    let mut row = Vec::with_capacity(exprs.len());
                    for e in exprs {
                        if let crate::sql::parse::ast::Expr::Lit(v) = e {
                            row.push(v);
                        }
                    }
                    out.push(row);
                }
            } else {
                for exprs in &rows {
                    out.push(eval_cells(&schema, exprs)?);
                }
            }
            out
        }
        InsertSource::Select(cq) => {
            crate::sql::exec::insert_select::materialize(shared, sess, &cq, &columns, &schema)
                .await?
        }
    };
    crate::sql::exec::returning::validate_returning(&schema, &returning)?;
    if cell_rows.is_empty() {
        return if !returning.is_empty() {
            crate::sql::exec::returning::project_returning(&schema, &returning, &[])
        } else {
            Ok(ExecOutcome::Affected(0))
        };
    }
    // AUTO_INCREMENT: the slot survives row building as NULL (the NOT
    // NULL check defers to the allocator); allocation then rewrites it
    // under the raft-replicated counter (see exec/sequence.rs). Ids are
    // allocated for EVERY incoming row before conflict decisions, so an
    // ODKU row that takes the update branch burns its reserved id --
    // same gap semantics as MySQL's ODKU.
    let full_rows = crate::sql::exec::insert_common::build_and_allocate(
        shared, sess, &schema, &columns, cell_rows,
    )
    .await?;
    let n = full_rows.len() as u64;
    if schema.engine.is_columnar() {
        return insert_columnar(shared, sess, &schema, full_rows).await;
    }
    match conflict {
        ConflictAction::Ignore => {
            crate::sql::exec::on_conflict::run_ignore(shared, sess, &schema, full_rows, &returning)
                .await
        }
        ConflictAction::OnConflict(c) => {
            crate::sql::exec::on_conflict::run_on_conflict(
                shared, sess, &schema, full_rows, &c, &returning,
            )
            .await
        }
        ConflictAction::OnDuplicate(a) => {
            upsert::run_odku(shared, sess, &schema, full_rows, &a, &returning).await
        }
        ConflictAction::Replace => {
            upsert::run_replace(shared, sess, &schema, full_rows, &returning).await
        }
        ConflictAction::Error => {
            let ret = if returning.is_empty() {
                Vec::new()
            } else {
                full_rows.clone()
            };
            let out = plain_insert(shared, sess, &schema, full_rows, n).await?;
            if !returning.is_empty() {
                crate::sql::exec::returning::project_returning(&schema, &returning, &ret)
            } else {
                Ok(out)
            }
        }
    }
}

/// Direct zero-parse bulk INSERT bypassing SQL string formatting, `sqlparser`,
/// placeholder rewriting, and expression evaluation (`10-5` T17).
pub async fn insert_rows_direct(
    shared: &Shared,
    sess: &mut SqlSession,
    table: &str,
    cols: &[String],
    rows: Vec<Vec<Value>>,
) -> SqlResult<u64> {
    if rows.is_empty() {
        return Ok(0);
    }
    let schema = lookup_txn(shared, sess.txn.as_mut(), table)?;
    let col_positions: Vec<usize> = if cols.is_empty() {
        (0..schema.columns.len()).collect()
    } else {
        let mut pos = Vec::with_capacity(cols.len());
        for c in cols {
            pos.push(schema.column_index(c).ok_or_else(|| bad_field(c))?);
        }
        pos
    };
    let ncols = schema.columns.len();
    let n = rows.len() as u64;
    let mut full_rows = Vec::with_capacity(rows.len());
    for raw in rows {
        if raw.len() != col_positions.len() {
            return Err(SqlError::new(
                ErrorCode::WrongValueCount,
                format!(
                    "Column count doesn't match value count ({} != {})",
                    col_positions.len(),
                    raw.len()
                ),
            ));
        }
        let mut out = vec![Value::Null; ncols];
        for (&pos, val) in col_positions.iter().zip(raw) {
            let def = &schema.columns[pos];
            let coerced = coerce(val, def.sql_type)?;
            check_not_null(&coerced, &def.name, def.nullable)?;
            out[pos] = coerced;
        }
        for (idx, def) in schema.columns.iter().enumerate() {
            if matches!(out[idx], Value::Null) {
                if let Some(d) = crate::sql::storage::schema::eval_column_default(def) {
                    out[idx] = coerce(d, def.sql_type)?;
                } else {
                    check_not_null(&out[idx], &def.name, def.nullable)?;
                }
            }
        }
        full_rows.push(out);
    }
    let _ = plain_insert(shared, sess, &schema, full_rows, n).await?;
    Ok(n)
}

/// Plain INSERT (no explicit conflict clause; `strict_pk` rejects PK collisions).
async fn plain_insert(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    full_rows: Vec<Vec<Value>>,
    n: u64,
) -> SqlResult<ExecOutcome> {
    let strict = sess.strict_pk && schema.key_model != KeyModel::PrimaryKey;
    if sess.txn.is_some() {
        let read_ts = sess.txn.as_ref().unwrap().read_ts;
        if strict {
            crate::sql::exec::returning::check_strict_pk_insert(
                shared,
                schema,
                sess.txn.as_ref(),
                &full_rows,
                read_ts,
            )?;
        }
        let writes: Vec<RowWrite> = full_rows
            .into_iter()
            .map(|v| RowWrite {
                deletes: Vec::new(),
                put: Some(v),
            })
            .collect();
        return apply_writes(shared, sess, schema, writes, read_ts, n).await;
    }
    if let Some(fast_out) = crate::sql::exec::insert_common::try_fast_autocommit_insert(
        shared, sess, schema, &full_rows, strict,
    )
    .await?
    {
        return Ok(fast_out);
    }
    let read_ts = shared.sql_ts.now();
    if strict {
        crate::sql::exec::returning::check_strict_pk_insert(
            shared, schema, None, &full_rows, read_ts,
        )?;
    }
    let mut writes: Vec<RowWrite> = Vec::with_capacity(full_rows.len());
    for values in full_rows {
        let pk = pk_key_of(schema, &values)?;
        // StarRocks PRIMARY KEY model treats INSERT as UPSERT.
        let old = if schema.key_model == KeyModel::PrimaryKey {
            index::visible_row_at_pk(&shared.store, schema, &pk, read_ts).map_err(SqlError::from)?
        } else {
            None
        };
        writes.push(RowWrite {
            deletes: old.map(|o| vec![(pk.clone(), o)]).unwrap_or_default(),
            put: Some(values),
        });
    }
    apply_writes(shared, sess, schema, writes, read_ts, n).await
}

/// Columnar INSERT: append-only, no pk dedup, no index maintenance.
/// Autocommit flushes one LIVE segment per statement; an open txn
/// stages the rows into its append buffer (flushed once at COMMIT).
/// Per-statement and cumulative staged sizes are bounded by
/// `columnar_flush_rows` / `columnar_flush_bytes` (one segment per
/// flush by design, so an oversized batch cannot be split silently).
async fn insert_columnar(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    rows: Vec<Vec<Value>>,
) -> SqlResult<ExecOutcome> {
    use crate::sql::columnar::writer as cw;
    let row_limit = cw::flush_rows_limit(&shared.conf);
    let byte_limit = cw::flush_bytes_limit(&shared.conf);
    let stmt_bytes: u64 = rows.iter().map(|r| cw::estimate_row_bytes(r) as u64).sum();
    if rows.len() as u64 > row_limit {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!(
                "columnar INSERT of {} rows exceeds columnar_flush_rows ({row_limit}); \
                 split the statement",
                rows.len()
            ),
        ));
    }
    if stmt_bytes > byte_limit {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!(
                "columnar INSERT of {stmt_bytes} bytes exceeds columnar_flush_bytes \
                 ({byte_limit}); split the statement"
            ),
        ));
    }
    let n = rows.len() as u64;
    if let Some(txn) = sess.txn.as_mut() {
        // Cumulative per-table limits for the staged buffer: one
        // segment per table at COMMIT, so the buffer itself must stay
        // within the flush limits.
        let (staged_rows, staged_bytes) = txn
            .appends
            .get(&schema.name)
            .map(|v| {
                (
                    v.len() as u64,
                    v.iter().map(|r| cw::estimate_row_bytes(r) as u64).sum(),
                )
            })
            .unwrap_or((0, 0));
        if staged_rows + rows.len() as u64 > row_limit || staged_bytes + stmt_bytes > byte_limit {
            return Err(SqlError::new(
                ErrorCode::NotSupported,
                format!(
                    "columnar append buffer for '{}' would exceed columnar_flush_rows/\
                     columnar_flush_bytes",
                    schema.name
                ),
            ));
        }
        for values in rows {
            tx::stage_append(txn, &schema.name, values)?;
        }
        return Ok(ExecOutcome::Affected(n));
    }
    let commit_ts = shared.sql_ts.alloc();
    let segment_id = cw::local_segment_id(shared, schema.id, commit_ts)
        .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
    cw::commit_segment(shared, schema, segment_id, commit_ts, &rows).await?;
    Ok(ExecOutcome::Affected(n))
}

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
        sess.txn.as_ref(),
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
                let live = visible_live_rows(shared, &schema, sess.txn.as_ref()).await?;
                if crate::sql::exec::returning::check_moved_pks(&schema, &live, &one).is_err() {
                    continue;
                }
            }
            match apply_writes(shared, sess, &schema, one, shared.sql_ts.now(), 1).await {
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
        let live = visible_live_rows(shared, &schema, sess.txn.as_ref()).await?;
        crate::sql::exec::returning::check_moved_pks(&schema, &live, &writes)?;
    }
    let affected = if sess.strict_pk {
        matched.len()
    } else {
        writes.len()
    } as u64;
    let out = apply_writes(shared, sess, &schema, writes, shared.sql_ts.now(), affected).await?;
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
        sess.txn.as_ref(),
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
    let out = apply_writes(shared, sess, &schema, writes, shared.sql_ts.now(), n).await?;
    if !returning.is_empty() {
        crate::sql::exec::returning::project_returning(&schema, &returning, &returned)
    } else {
        Ok(out)
    }
}

fn lookup_txn(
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

/// Apply SET assignments: every expression evaluates against the
/// CURRENT row (all of them, then applied), coerced to the column type;
/// NOT NULL is re-checked on the result.
pub(crate) fn apply_assignments(
    schema: &TableSchema,
    scope: &FromScope,
    old: &[Value],
    assignments: &[(String, Expr)],
) -> SqlResult<Vec<Value>> {
    let mut sets: Vec<(usize, Value)> = Vec::with_capacity(assignments.len());
    for (col, e) in assignments {
        let idx = schema.column_index(col).ok_or_else(|| bad_field(col))?;
        let v = coerce(eval(e, scope, old)?, schema.columns[idx].sql_type)?;
        sets.push((idx, v));
    }
    let mut new = old.to_vec();
    for (idx, v) in sets {
        new[idx] = v;
    }
    for (i, col) in schema.columns.iter().enumerate() {
        check_not_null(&new[i], &col.name, col.nullable)?;
    }
    Ok(new)
}

/// Encoded primary key of a full-width row (all pk columns, in pk
/// order; one component for single-column pks).
pub(crate) fn pk_key_of(schema: &TableSchema, values: &[Value]) -> SqlResult<Vec<u8>> {
    row::pk_encode_row(schema, values).map_err(SqlError::from)
}

pub(crate) use crate::sql::exec::returning::pk_dup_entry;

pub(crate) use crate::sql::exec::write_apply::{
    apply_writes, apply_writes_raw, cluster_spans_remote, RowWrite,
};

/// Single-table FROM scope used by UPDATE/DELETE (and assignment eval).
pub(crate) fn single_table_scope(schema: &TableSchema) -> FromScope {
    FromScope {
        sides: vec![scan::table_side(schema, &None)],
    }
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
