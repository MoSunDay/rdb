//! Commit application path for decided DML row writes (`INSERT` / `UPDATE` /
//! `DELETE` / `ON CONFLICT` / `REPLACE`): stages writes into an open MVCC
//! transaction or commits autocommit batches via striped latches + 2PC/local
//! write path.

use std::sync::Arc;

use crate::sql::dist;
use crate::sql::exec::write::pk_key_of;
use crate::sql::exec::write_probe;
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index::maintain::{self, Transition};
use crate::sql::index::RowSide;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::sql::tx;
use crate::state::Shared;
use crate::store::{ops, WriteBatch};

/// True when a ready cluster has any participant besides this node:
/// the exact condition under which a write becomes a 2PC.
pub(crate) fn cluster_spans_remote(shared: &Shared) -> bool {
    dist::routing(shared).is_some_and(|r| r.addrs.iter().any(|a| a != &r.host))
}

/// Index-entry ops of one autocommit batch (no-op for indexless tables):
/// unique constraints are validated BEFORE the caller writes any row,
/// and the returned ops go into the SAME batch as the rows.
fn index_ops(
    shared: &Shared,
    schema: &TableSchema,
    transitions: &[Transition<'_>],
) -> SqlResult<crate::sql::index::IndexOps> {
    maintain::batch_ops(&shared.store, schema, transitions)
}

/// Write one live row version at `ts` using a precomputed primary-key byte slice (`17-5`).
fn put_version_with_pk(
    batch: &mut WriteBatch,
    schema: &TableSchema,
    key: &[u8],
    values: &[Value],
    ts: u64,
) -> SqlResult<()> {
    let slot = row::row_slot(schema, key);
    let encoded = row::encode_row(schema, values).map_err(SqlError::from)?;
    crate::sql::storage::latest::put_version_and_shadow(batch, schema, slot, key, ts, encoded);
    Ok(())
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

fn sides_of(schema: &TableSchema, writes: Vec<RowWrite>) -> SqlResult<Vec<Sides>> {
    writes
        .into_iter()
        .map(|w| {
            let put = match w.put {
                Some(v) => {
                    let pk = pk_key_of(schema, &v)?;
                    Some((pk, v))
                }
                None => None,
            };
            let dels = w
                .deletes
                .into_iter()
                .map(|(pk, vals)| {
                    let tombstone = put.as_ref().map(|(ppk, _)| ppk != &pk).unwrap_or(true);
                    (pk, vals, tombstone)
                })
                .collect();
            Ok(Sides { dels, put })
        })
        .collect()
}

/// Apply one statement's decided row writes: an open txn stages them
/// into its write buffer; autocommit derives the index-entry ops
/// (unique constraints validated BEFORE anything lands), reserves the
/// write frontier, then either 2PCs to the slot owners (any remote
/// participant) or stamps one local batch.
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
    shared.sql_ts.invalidate_monotone_pk(schema.id);
    let sides = sides_of(schema, writes)?;
    let versions = sides
        .iter()
        .map(|s| s.dels.iter().filter(|(_, _, t)| *t).count() as u64 + u64::from(s.put.is_some()))
        .sum::<u64>();
    let trans: Vec<Transition<'_>> = sides
        .iter()
        .flat_map(|s| {
            let mut ts: Vec<Transition<'_>> = Vec::with_capacity(s.dels.len() + 1);
            for (pk, vals, tombstone) in &s.dels {
                if !*tombstone {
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
    let mut horizon_guard = if versions > 0 {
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
            if let Some((pk, vals)) = &s.put {
                put_version_with_pk(&mut batch, schema, pk, vals, next)?;
                next += 1;
            }
        }
        tx::floor::stamp_stripe(&mut batch, stripes.first().copied(), ts.end - 1);
        Some((guard, ts.start, ts.end - 1))
    } else {
        None
    };
    maintain::apply_ops(&mut batch, idx);
    let batch_bytes = batch.size_in_bytes();
    #[cfg(feature = "backend-orkv")]
    let can_elr = schema.ordered_native
        && sess.pragmas.synchronous >= 2
        && match &*shared.store {
            #[allow(irrefutable_let_patterns)]
            crate::store::Store::Orkv(orkv) => crate::store::orkv_store::supports_elr(orkv),
            #[allow(unreachable_patterns)]
            _ => false,
        };
    #[cfg(not(feature = "backend-orkv"))]
    let can_elr = false;

    let wave_sz = if can_elr {
        #[cfg(feature = "backend-orkv")]
        {
            let _ac_guard = crate::sql::tx::group_commit_elr::enter_autocommit_elr(&shared.store);
            #[allow(irrefutable_let_patterns)]
            let staged = if let crate::store::Store::Orkv(orkv) = &*shared.store {
                crate::store::orkv_store::stage_batch_elr(orkv, batch).map_err(SqlError::from)?
            } else {
                None
            };
            drop(_write_guard);
            if let Some(staged) = staged {
                if sess.defer_elr_sync {
                    let (start_opt, end_ts) = match horizon_guard.take() {
                        Some((hg, s, e)) => {
                            std::mem::forget(hg);
                            (Some(s), e)
                        }
                        None => (None, 0),
                    };
                    tx::pipeline_elr::defer_staged_write(sess, staged, start_opt, end_ts, batch_bytes);
                    1usize
                } else if let Some((hg, start_ts, end_ts)) = horizon_guard.take() {
                    std::mem::forget(hg);
                    let ws = crate::sql::tx::group_commit_elr::wait_elr_durable_with_horizon(
                        Arc::clone(&shared.store),
                        staged,
                        Arc::clone(&shared.sql_ts),
                        start_ts,
                    )
                    .await
                    .map_err(SqlError::from)?;
                    shared.sql_ts.await_visible(end_ts).await;
                    ws
                } else {
                    crate::sql::tx::group_commit_elr::wait_elr_durable(
                        Arc::clone(&shared.store),
                        staged,
                    )
                    .await
                    .map_err(SqlError::from)?
                }
            } else {
                1usize
            }
        }
        #[cfg(not(feature = "backend-orkv"))]
        {
            drop(_write_guard);
            1usize
        }
    } else {
        let ws = ops::batch_write_sql_async(
            Arc::clone(&shared.store),
            batch,
            sess.pragmas.synchronous,
        )
        .await
        .map_err(SqlError::from)?;
        drop(_write_guard);
        ws
    };
    if let Some((hg, _, _)) = horizon_guard {
        hg.finish_and_await_visible().await;
    }
    crate::sql::exec::select_htap::invalidate_table(&shared.store, schema.id);
    crate::monitor_sql::observe_group_commit(
        &shared.monitor.sql_storage,
        wave_sz.max(1),
        batch_bytes,
    );
    crate::monitor_sql::observe_commit(
        &shared.monitor.sql_storage,
        commit_t0.elapsed().as_secs_f64(),
    );
    Ok(ExecOutcome::Affected(affected))
}

/// Integer column mutation for zero-planner point-PK UPDATE fast path (`17-5`/`19-1`).
#[derive(Clone, Copy)]
pub(crate) enum FastIntOp {
    Set(i64),
    Add(i64),
    Sub(i64),
}

/// Apply 1..=4 validated non-PK, non-indexed integer column updates directly on `pk_id` (`19-1`).
pub(crate) async fn apply_fast_point_int_updates(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    pk_id: i64,
    ops: &[(usize, FastIntOp)],
) -> SqlResult<Option<ExecOutcome>> {
    if sess.pragmas.query_only {
        return Err(SqlError::new(
            crate::sql::parse::error::ErrorCode::Unknown,
            "attempt to write a readonly database (query_only)",
        ));
    }
    let mut pk = Vec::with_capacity(9);
    pk.push(0x02);
    pk.extend_from_slice(&((pk_id as u64) ^ (1u64 << 63)).to_be_bytes());

    if let Some(txn) = sess.txn.as_mut() {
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

    let read_ts = sess
        .txn
        .as_ref()
        .map_or_else(|| tx::pipeline_elr::session_read_ts(shared, sess), |t| t.read_ts);
    let old_opt = if let Some(txn) = sess.txn.as_ref() {
        if let Some(staged) = txn.writes.get(&(schema.id, pk.clone())) {
            match staged {
                tx::TxnWrite::Row(r) => Some(r.clone()),
                tx::TxnWrite::Tombstone => None,
            }
        } else {
            read_point_row_fast(shared, schema, &pk, read_ts)?
        }
    } else {
        read_point_row_fast(shared, schema, &pk, read_ts)?
    };
    let Some(old) = old_opt else {
        return Ok(Some(ExecOutcome::Affected(0)));
    };
    let mut new = old.clone();
    let mut changed = false;
    for &(col_idx, op) in ops {
        let next_val = match (op, &new[col_idx]) {
            (FastIntOp::Set(v), _) => v,
            (FastIntOp::Add(d), Value::Int(cur)) => match cur.checked_add(d) {
                Some(v) => v,
                None => return Ok(None),
            },
            (FastIntOp::Sub(d), Value::Int(cur)) => match cur.checked_sub(d) {
                Some(v) => v,
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        if !matches!(new[col_idx], Value::Int(cur) if cur == next_val) {
            new[col_idx] = Value::Int(next_val);
            changed = true;
        }
    }
    if !changed {
        let n = if sess.strict_pk { 1 } else { 0 };
        return Ok(Some(ExecOutcome::Affected(n)));
    }
    let writes = vec![RowWrite {
        deletes: vec![(pk, old)],
        put: Some(new),
    }];
    let out = apply_writes(shared, sess, schema, writes, read_ts, 1).await?;
    Ok(Some(out))
}

/// Zero-planner point-PK integer UPDATE fast path supporting 1..=4 columns (`17-5`/`19-1`).
pub(crate) async fn try_fast_point_int_update(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    assignments: &[(String, crate::sql::parse::ast::Expr)],
    filter: Option<&crate::sql::parse::ast::Expr>,
) -> SqlResult<Option<ExecOutcome>> {
    use crate::sql::parse::ast::{BinOp, Expr};
    use crate::sql::storage::schema::SqlType;

    if assignments.is_empty() || assignments.len() > 4 {
        return Ok(None);
    }
    let pk_indices = schema.pk_indices();
    if pk_indices.len() != 1 || schema.columns[pk_indices[0]].sql_type != SqlType::Int {
        return Ok(None);
    }
    let pk_col = &schema.columns[pk_indices[0]].name;
    let Some(Expr::BinaryOp { op: BinOp::Eq, left, right }) = filter else {
        return Ok(None);
    };
    let pk_id = match (left.as_ref(), right.as_ref()) {
        (Expr::Col { table: None, name }, Expr::Lit(Value::Int(id)))
            if name.eq_ignore_ascii_case(pk_col) => *id,
        (Expr::Lit(Value::Int(id)), Expr::Col { table: None, name })
            if name.eq_ignore_ascii_case(pk_col) => *id,
        _ => return Ok(None),
    };
    let mut ops = [(0usize, FastIntOp::Set(0)); 4];
    for (slot, (col_name_in, expr)) in ops.iter_mut().zip(assignments.iter()) {
        let Some(col_idx) = schema.column_index(col_name_in) else {
            return Ok(None);
        };
        if col_idx == pk_indices[0] || schema.columns[col_idx].sql_type != SqlType::Int {
            return Ok(None);
        }
        let col_name = &schema.columns[col_idx].name;
        if schema.indexes.iter().any(|ix| {
            ix.predicate.is_some()
                || ix.columns.iter().any(|c| c.expr_sql.is_some() || c.name.eq_ignore_ascii_case(col_name))
                || ix.column.eq_ignore_ascii_case(col_name)
        }) {
            return Ok(None);
        }
        let op = match expr {
            Expr::Lit(Value::Int(v)) => FastIntOp::Set(*v),
            Expr::BinaryOp { op, left, right } if matches!(op, BinOp::Add | BinOp::Sub) => {
                match (left.as_ref(), right.as_ref()) {
                    (Expr::Col { table: None, name }, Expr::Lit(Value::Int(d)))
                        if name.eq_ignore_ascii_case(col_name) =>
                    {
                        if matches!(op, BinOp::Add) { FastIntOp::Add(*d) } else { FastIntOp::Sub(*d) }
                    }
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        *slot = (col_idx, op);
    }
    apply_fast_point_int_updates(shared, sess, schema, pk_id, &ops[..assignments.len()]).await
}

pub(crate) fn read_point_row_fast(
    shared: &Shared,
    schema: &TableSchema,
    pk: &[u8],
    read_ts: u64,
) -> SqlResult<Option<Vec<Value>>> {
    let lkey = crate::sql::storage::latest::latest_key(schema.id, pk);
    if let Some(raw) = crate::store::ops::get_physical_published(&shared.store, &lkey)
        .map_err(SqlError::from)?
    {
        if let Some((ts, ver)) = crate::sql::storage::latest::decode_shadow(&raw) {
            if ts <= read_ts {
                if ver.first().copied() == Some(row::HEADER_TOMBSTONE) {
                    return Ok(None);
                }
                let (_, vals) = row::decode_version(schema, ver).map_err(SqlError::from)?;
                return Ok(Some(vals));
            }
        }
    } else if !shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id) {
        return Ok(None);
    }
    crate::sql::index::visible_row_at_pk(&shared.store, schema, pk, read_ts).map_err(SqlError::from)
}
