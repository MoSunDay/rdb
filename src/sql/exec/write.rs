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
use std::sync::Arc;

use crate::store::WriteBatch;

use crate::sql::dist;
use crate::sql::exec::expr::{coerce, eval};
use crate::sql::exec::insert_common::{bad_field, check_not_null, eval_cells};
use crate::sql::exec::scan::{self, FromScope};
use crate::sql::exec::upsert;
use crate::sql::exec::write_match::{matched_rows, visible_live_rows};
use crate::sql::exec::write_probe;
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index::maintain::{self, Transition};
use crate::sql::index::{self, RowSide};
use crate::sql::parse::ast::{ConflictAction, Expr, InsertSource, Statement};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::schema::{KeyModel, TableSchema, Value};
use crate::sql::tx;
use crate::state::Shared;
use crate::store::ops;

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
    let schema = lookup_txn(shared, sess.txn.as_ref(), &table)?;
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
    let cell_rows: Vec<Vec<Value>> = match &source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for exprs in rows {
                out.push(eval_cells(&schema, exprs)?);
            }
            out
        }
        InsertSource::Select(cq) => {
            crate::sql::exec::insert_select::materialize(shared, sess, cq, &columns, &schema)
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

/// True when a ready cluster has any participant besides this node:
/// the exact condition under which a write becomes a 2PC.
fn cluster_spans_remote(shared: &Shared) -> bool {
    dist::routing(shared).is_some_and(|r| r.addrs.iter().any(|a| a != &r.host))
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
    let schema = lookup_txn(shared, sess.txn.as_ref(), &table)?;
    if schema.engine.is_columnar() {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!(
                "columnar table '{table}' is append-only in this version: UPDATE is not supported"
            ),
        ));
    }
    crate::sql::exec::returning::validate_returning(&schema, &returning)?;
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
    let schema = lookup_txn(shared, sess.txn.as_ref(), &table)?;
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

fn lookup_txn(shared: &Shared, txn: Option<&tx::Txn>, table: &str) -> SqlResult<TableSchema> {
    crate::sql::exec::txn_ddl::lookup_effective(shared, txn, table)?
        .ok_or_else(|| SqlError::no_such_table(table))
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

/// Index-entry ops of one autocommit batch (no-op for indexless tables):
/// unique constraints are validated BEFORE the caller writes any row,
/// and the returned ops go into the SAME RocksDB batch as the rows.
fn index_ops(
    shared: &Shared,
    schema: &TableSchema,
    transitions: &[Transition<'_>],
) -> SqlResult<crate::sql::index::IndexOps> {
    maintain::batch_ops(&shared.store, schema, transitions)
}

/// Write one live row version at `ts`.
fn put_version(
    batch: &mut WriteBatch,
    schema: &TableSchema,
    values: &[Value],
    ts: u64,
) -> SqlResult<()> {
    let key = pk_key_of(schema, values)?;
    let slot = row::row_slot(schema, &key);
    let encoded = row::encode_row(schema, values).map_err(SqlError::from)?;
    crate::sql::storage::latest::put_version_and_shadow(batch, schema, slot, &key, ts, encoded);
    Ok(())
}

/// Single-table FROM scope used by UPDATE/DELETE (and assignment eval).
pub(crate) fn single_table_scope(schema: &TableSchema) -> FromScope {
    FromScope {
        sides: vec![scan::table_side(schema, &None)],
    }
}

/// One decided row write of a DML batch, the unit every write path
/// (plain INSERT / UPDATE / DELETE / ODKU / REPLACE) converges on:
/// the old rows leaving the table (physical pk + full values, feeding
/// index maintenance and -- when their pk differs from the put's --
/// tombstones) and optionally the new full-width row landing.
pub(crate) struct RowWrite {
    pub deletes: Vec<(Vec<u8>, Vec<Value>)>,
    pub put: Option<Vec<Value>>,
}

/// Normalized [`RowWrite`]: put pk precomputed, tombstone verdict per
/// delete (a delete whose pk equals the put pk is an in-place replace
/// and stamps no tombstone).
struct Sides {
    dels: Vec<(Vec<u8>, Vec<Value>, bool)>,
    put: Option<(Vec<u8>, Vec<Value>)>,
}

fn sides_of(schema: &TableSchema, writes: &[RowWrite]) -> SqlResult<Vec<Sides>> {
    writes
        .iter()
        .map(|w| {
            let put = match &w.put {
                Some(v) => Some((pk_key_of(schema, v)?, v.clone())),
                None => None,
            };
            Ok(Sides {
                dels: w
                    .deletes
                    .iter()
                    .map(|(pk, vals)| {
                        let tombstone = put.as_ref().map(|(ppk, _)| ppk != pk).unwrap_or(true);
                        (pk.clone(), vals.clone(), tombstone)
                    })
                    .collect(),
                put,
            })
        })
        .collect()
}

/// Apply one statement's decided row writes: an open txn stages them
/// into its write buffer; autocommit derives the index-entry ops
/// (unique constraints validated BEFORE anything lands), reserves the
/// write frontier, then either 2PCs to the slot owners (any remote
/// participant) or stamps one local batch. `affected` is the caller's
/// statement-level affected-rows count (INSERT/UPDATE/DELETE/ODKU/REPLACE
/// each count differently); every physical version consumes one ts of
/// the allocated range, in batch order.
pub(crate) async fn apply_writes(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    writes: Vec<RowWrite>,
    read_ts: u64,
    affected: u64,
) -> SqlResult<ExecOutcome> {
    if let Some(out) = crate::sql::exec::write_integrity::apply_with_integrity_and_triggers(
        shared, sess, schema, &writes, read_ts, affected,
    )
    .await?
    {
        return Ok(out);
    }
    apply_writes_raw(shared, sess, schema, writes, read_ts, affected).await
}

pub(crate) async fn apply_writes_raw(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    writes: Vec<RowWrite>,
    read_ts: u64,
    affected: u64,
) -> SqlResult<ExecOutcome> {
    {
        let owner = sess.txn.as_ref().map(|t| t.id).unwrap_or(0);
        let mut latch_keys: Vec<tx::latch::LatchKey> = Vec::with_capacity(writes.len() * 2);
        for w in &writes {
            for (pk, _) in &w.deletes {
                latch_keys.push((schema.id, pk.clone()));
            }
            if let Some(vals) = &w.put {
                latch_keys.push((schema.id, pk_key_of(schema, vals)?));
            }
        }
        tx::latch::check_write_conflict(owner, &latch_keys)?;
    }
    if let Some(txn) = sess.txn.as_mut() {
        for w in &writes {
            let put_pk = match &w.put {
                Some(vals) => Some(pk_key_of(schema, vals)?),
                None => None,
            };
            let mut put_old: Option<Vec<Value>> = None;
            for (pk, old_vals) in &w.deletes {
                if put_pk.as_ref() == Some(pk) {
                    put_old = Some(old_vals.clone());
                } else {
                    tx::stage_delete_with_old(txn, schema, pk.clone(), Some(old_vals.clone()))?;
                }
            }
            if let Some(values) = &w.put {
                tx::stage_upsert_with_old(txn, schema, values.clone(), put_old)?;
            }
        }
        return Ok(ExecOutcome::Affected(affected));
    }
    let sides = sides_of(schema, &writes)?;
    let versions = sides
        .iter()
        .map(|s| s.dels.iter().filter(|(_, _, t)| *t).count() as u64 + u64::from(s.put.is_some()))
        .sum::<u64>();
    // Index transitions BEFORE any row write: each delete carries its
    // old row side (stale entries leave), each put its new side, and a
    // delete whose pk equals the put pk folds into ONE replace
    // transition so unique entries move instead of flickering.
    let trans: Vec<Transition<'_>> = sides
        .iter()
        .flat_map(|s| {
            let mut ts: Vec<Transition<'_>> = Vec::with_capacity(s.dels.len() + 1);
            for (pk, vals, tombstone) in &s.dels {
                if !*tombstone {
                    // in-place replace: old+new in one transition
                    if let Some((ppk, pvals)) = &s.put {
                        ts.push(Transition {
                            old: Some(RowSide {
                                pk_key: pk,
                                values: vals,
                            }),
                            new: Some(RowSide {
                                pk_key: ppk,
                                values: pvals,
                            }),
                        });
                    }
                } else {
                    ts.push(Transition::delete(RowSide {
                        pk_key: pk,
                        values: vals,
                    }));
                }
            }
            if let Some((ppk, pvals)) = &s.put {
                // a put whose pk matched no delete is a pure insert
                if s.dels.iter().all(|(dpk, _, _)| dpk != ppk) {
                    ts.push(Transition::insert(RowSide {
                        pk_key: ppk,
                        values: pvals,
                    }));
                }
            }
            ts
        })
        .collect();
    // Vector postings are read-modify-write state: hold the per-index
    // latch from the posting read (inside index_ops) until this batch
    // lands, so two concurrent statements cannot drop each other's
    // appended entries.
    let _vec_guards = crate::sql::index::vector::lock_schema_indexes(&shared.latch, schema).await;
    if cluster_spans_remote(shared) {
        let idx = index_ops(shared, schema, &trans)?;
        if versions == 0 && idx.is_empty() {
            return Ok(ExecOutcome::Affected(affected));
        }
        let mut dist_writes: dist::plan::SimpleWrites = Vec::with_capacity(sides.len());
        for s in &sides {
            for (pk, _, tombstone) in &s.dels {
                if *tombstone {
                    dist_writes.push((pk.clone(), None));
                }
            }
            if let Some((ppk, pvals)) = &s.put {
                dist_writes.push((ppk.clone(), Some(pvals)));
            }
        }
        write_probe::reserve(
            shared,
            schema.id,
            read_ts,
            versions.max(1),
            dist_writes.iter().map(|(pk, _)| pk.as_slice()),
            &idx,
        )
        .await?;
        if let Some(plan) =
            dist::plan::try_plan_simple(shared, read_ts, schema, &dist_writes, &idx)?
        {
            return dist::twopc::run(shared, &plan)
                .await
                .map(|_| ExecOutcome::Affected(affected));
        }
    }
    // Collect row PK + old/new unique-index stripes so disjoint writes run
    // concurrently while conflicting PK/unique writes serialize deterministically.
    let mut pks: Vec<&[u8]> = Vec::with_capacity(sides.len() * 2);
    let mut rows_for_uq: Vec<&[Value]> = Vec::with_capacity(sides.len() * 2);
    for s in &sides {
        for (pk, vals, _) in &s.dels {
            pks.push(pk.as_slice());
            rows_for_uq.push(vals.as_slice());
        }
        if let Some((ppk, pvals)) = &s.put {
            pks.push(ppk.as_slice());
            rows_for_uq.push(pvals.as_slice());
        }
    }
    let stripes = tx::commit_latch::stripes_for_table_batch(schema, &pks, &rows_for_uq);
    let commit_t0 = std::time::Instant::now();
    let _write_guard =
        tx::commit_latch::acquire_stripes(shared.sql_ts.commit_latches(), &stripes).await;
    crate::monitor_sql::observe_lock_wait(
        &shared.monitor.sql_storage,
        commit_t0.elapsed().as_secs_f64(),
    );
    let idx = index_ops(shared, schema, &trans)?;
    if versions == 0 && idx.is_empty() {
        return Ok(ExecOutcome::Affected(affected));
    }
    let mut batch = WriteBatch::default();
    let horizon_guard = if versions > 0 {
        let (ts, guard) = shared.sql_ts.begin_commit(versions, read_ts);
        let mut next = ts.start;
        for s in &sides {
            for (pk, _, tombstone) in &s.dels {
                if *tombstone {
                    let slot = row::row_slot(schema, pk);
                    crate::sql::storage::latest::put_version_and_shadow(
                        &mut batch,
                        schema,
                        slot,
                        pk,
                        next,
                        row::encode_tombstone(),
                    );
                    next += 1;
                }
            }
            if let Some((_, vals)) = &s.put {
                put_version(&mut batch, schema, vals, next)?;
                next += 1;
            }
        }
        tx::floor::stamp_stripe(&mut batch, stripes.first().copied(), ts.end - 1);
        Some(guard)
    } else {
        None
    };
    maintain::apply_ops(&mut batch, idx);
    let batch_bytes = batch.size_in_bytes();
    ops::batch_write_async(Arc::clone(&shared.store), batch)
        .await
        .map_err(SqlError::from)?;
    drop(_write_guard);
    if let Some(hg) = horizon_guard {
        hg.finish_and_await_visible().await;
    }
    crate::monitor_sql::observe_group_commit(&shared.monitor.sql_storage, 1, batch_bytes);
    crate::monitor_sql::observe_commit(
        &shared.monitor.sql_storage,
        commit_t0.elapsed().as_secs_f64(),
    );
    Ok(ExecOutcome::Affected(affected))
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
