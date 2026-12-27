//! Fast index-driven & PK-`IN (...)` bulk DELETE paths (`15-1`, `30-3`).
//!
//! 1. `DELETE FROM tbl WHERE <pk_col> IN (lit1, lit2, ...)` (and `WHERE <pk_col> = lit`):
//!    deduplicates & encodes PKs directly, skips full-table scan via batched `mget`,
//!    and commits tombstones + all secondary/unique index deletes in ONE `WriteBatch`
//!    (`1x fdatasync`, `RPO=0`).
//! 2. `DELETE FROM tbl WHERE idx_col = <literal>`: scans only the matching secondary/unique
//!    index prefix, decodes projected indexed columns via batched `mget`, and commits in
//!    ONE `WriteBatch` (or deferred `txn.bulk_deletes` inside explicit transactions).

use std::collections::{HashMap, HashSet};

use crate::sql::exec::expr::coerce;
use crate::sql::exec::update_in_fast::extract_pk_in_keys;
use crate::sql::exec::write_apply::cluster_spans_remote;
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index::{self, keys, IndexRef};
use crate::sql::parse::ast::{BinOp, Expr, LimitValue, OrderKey, SelectItem};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::latest;
use crate::sql::storage::row;
use crate::sql::storage::row_proj;
use crate::sql::storage::schema::{IndexDef, TableSchema, Value};
use crate::sql::tx::{self, TxnWrite};
use crate::state::Shared;
use crate::store::{self, ops, WriteBatch};

const MGET_CHUNK: usize = 512;

/// Attempt fast PK-`IN`/PK-`=` or covering-index bulk DELETE.
/// Returns `Ok(Some(ExecOutcome))` if handled, or `Ok(None)` for lossless general fallback.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_fast_indexed_delete(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    filter: Option<&Expr>,
    order_by: &[OrderKey],
    limit: Option<&LimitValue>,
    returning: &[SelectItem],
) -> SqlResult<Option<ExecOutcome>> {
    if !order_by.is_empty()
        || limit.is_some()
        || !returning.is_empty()
        || !schema.ordered_native
        || schema.engine.is_columnar()
        || cluster_spans_remote(shared)
    {
        return Ok(None);
    }
    let Some(filter) = filter else { return Ok(None) };
    if crate::sql::exec::trigger::has_triggers_for(
        shared,
        sess,
        &schema.name,
        crate::sql::storage::constraints_schema::TriggerEvent::Delete,
    ) {
        return Ok(None);
    }
    if sess.pragmas.foreign_keys && has_any_referencing_fk(shared, sess.txn.as_ref(), &schema.name) {
        return Ok(None);
    }
    if schema.indexes.iter().any(|ix| ix.vector.is_some()) {
        return Ok(None);
    }

    // Fast Path A (`30-3`): WHERE <pk_col> IN (lit1, ...) or WHERE <pk_col> = lit
    if let Some(pk_keys) = extract_pk_in_keys(schema, filter)? {
        return run_fast_pk_in_delete(shared, sess, schema, pk_keys).await;
    }

    // Fast Path B (`15-1`): WHERE <plain_indexed_col> = lit
    let Some((col_name, lit)) = extract_simple_col_eq_lit(filter) else { return Ok(None) };
    let Some(col_idx) = schema.column_index(col_name) else { return Ok(None) };
    let Some(idx_def) = find_plain_single_col_index(schema, col_name) else { return Ok(None) };

    let target_val = coerce(lit.clone(), schema.columns[col_idx].sql_type)?;
    if matches!(target_val, Value::Null) {
        return Ok(Some(ExecOutcome::Affected(0)));
    }
    let col_key = keys::col_key_of(&target_val).map_err(SqlError::from)?;
    let read_ts = sess.txn.as_ref().map(|t| t.read_ts).unwrap_or_else(|| {
        shared.sql_ts.sync_cursor_frontier();
        crate::sql::tx::pipeline_elr::session_read_ts(shared, sess)
    });

    let mut disk_pks: Vec<Vec<u8>> = Vec::new();
    let mut sec_bulk_prefix: Option<Vec<u8>> = None;
    if idx_def.unique {
        let uk = keys::unique_key_for(schema, col_idx as u32, &col_key);
        if let Some(pk) = ops::get_physical_published(&shared.store, &uk).map_err(SqlError::from)? {
            disk_pks.push(pk);
        }
    } else {
        let prefix = keys::secondary_value_prefix_for(schema, col_idx as u32, &col_key);
        let p_len = prefix.len();
        ops::for_each_prefix(&shared.store, std::slice::from_ref(&prefix), &mut |k, _| {
            if k.len() > p_len {
                disk_pks.push(k[p_len..].to_vec());
            }
            true
        })
        .map_err(SqlError::from)?;
        if disk_pks.len() >= 64 {
            sec_bulk_prefix = Some(prefix);
        }
    }

    if !idx_def.unique && disk_pks.len() >= 256 && shared.sql_ts.active_snapshot_count() <= 1 {
        if let Some(txn) = sess.txn.as_mut() {
            let plain_sec_only = schema.indexes.iter().all(|ix| {
                !ix.unique
                    && ix.vector.is_none()
                    && ix.predicate.is_none()
                    && !ix.force_index_id_ns
                    && ix.columns.len() <= 1
                    && ix.columns.iter().all(|c| c.asc && c.expr_sql.is_none())
            });
            let no_prior_writes = !txn.writes.keys().any(|(tid, _)| *tid == schema.id)
                && !txn.bulk_deletes.iter().any(|b| b.schema.id == schema.id);
            if plain_sec_only
                && txn.savepoints.is_empty()
                && no_prior_writes
                && !shared.sql_ts.is_index_dirty(&shared.store, schema.id, col_idx as u32)
            {
                if tx::latch::has_active_latches() {
                    let lkeys: Vec<tx::latch::LatchKey> =
                        disk_pks.iter().map(|pk| (schema.id, pk.clone())).collect();
                    tx::latch::check_write_conflict(txn.id, &lkeys)?;
                }
                let mut other_sec_cols = Vec::new();
                for ix in &schema.indexes {
                    if let Ok(cp) = index::column_pos(schema, &IndexRef::of(ix)) {
                        if cp != col_idx {
                            other_sec_cols.push(cp as u32);
                        }
                    }
                }
                let n = disk_pks.len() as u64;
                if let Some(pfx) = sec_bulk_prefix {
                    txn.bulk_deletes.push(tx::BulkIndexDelete {
                        schema: schema.clone(),
                        filter_col_pos: col_idx as u32,
                        filter_prefix: pfx,
                        other_sec_cols,
                        pks: disk_pks,
                    });
                    return Ok(Some(ExecOutcome::Affected(n)));
                }
            }
        }
    }

    let mut staged_matches: HashMap<Vec<u8>, Vec<Value>> = HashMap::new();
    if let Some(txn) = sess.txn.as_ref() {
        let lo = (schema.id, Vec::new());
        let hi = (schema.id.saturating_add(1), Vec::new());
        let mut shadowed: HashSet<&[u8]> = HashSet::new();
        for (k, w) in txn.writes.range(lo..hi) {
            shadowed.insert(k.1.as_slice());
            if let TxnWrite::Row(vals) = w {
                if vals.get(col_idx) == Some(&target_val) {
                    staged_matches.insert(k.1.clone(), vals.clone());
                }
            }
        }
        if !shadowed.is_empty() {
            disk_pks.retain(|pk| !shadowed.contains(pk.as_slice()));
        }
    }

    let needed = build_delete_projection_mask(schema, Some(col_idx));
    let mut matched = fetch_projected_rows(shared, schema, &disk_pks, read_ts, &needed, Some((col_idx, &target_val)))?;
    for (pk, vals) in staged_matches {
        matched.push((pk, vals));
    }
    commit_fast_delete_matched(shared, sess, schema, matched, read_ts, sec_bulk_prefix.map(|p| (col_idx as u32, p))).await
}

async fn run_fast_pk_in_delete(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    mut pk_keys: Vec<Vec<u8>>,
) -> SqlResult<Option<ExecOutcome>> {
    if pk_keys.is_empty() {
        return Ok(Some(ExecOutcome::Affected(0)));
    }
    let read_ts = sess.txn.as_ref().map(|t| t.read_ts).unwrap_or_else(|| {
        shared.sql_ts.sync_cursor_frontier();
        crate::sql::tx::pipeline_elr::session_read_ts(shared, sess)
    });
    let mut staged_matches: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
    if let Some(txn) = sess.txn.as_ref() {
        let mut keep = Vec::with_capacity(pk_keys.len());
        for pk in pk_keys {
            if let Some(w) = txn.writes.get(&(schema.id, pk.clone())) {
                if let TxnWrite::Row(vals) = w {
                    staged_matches.push((pk, vals.clone()));
                }
            } else {
                keep.push(pk);
            }
        }
        pk_keys = keep;
    }
    let needed = build_delete_projection_mask(schema, None);
    let mut matched = fetch_projected_rows(shared, schema, &pk_keys, read_ts, &needed, None)?;
    matched.extend(staged_matches);
    commit_fast_delete_matched(shared, sess, schema, matched, read_ts, None).await
}

fn fetch_projected_rows(
    shared: &Shared,
    schema: &TableSchema,
    disk_pks: &[Vec<u8>],
    read_ts: u64,
    needed: &[bool],
    filter_eq: Option<(usize, &Value)>,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let shadow_ok = !shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id);
    let mut matched: Vec<(Vec<u8>, Vec<Value>)> = Vec::with_capacity(disk_pks.len());
    for chunk in disk_pks.chunks(MGET_CHUNK) {
        let shadow_keys: Vec<Vec<u8>> =
            chunk.iter().map(|pk| latest::latest_key(schema.id, pk)).collect();
        let fetched =
            store::multi_get_physical_published_bytes(&shared.store, &shadow_keys).map_err(SqlError::from)?;
        for (pk, raw_opt) in chunk.iter().zip(fetched) {
            let row_opt = match raw_opt {
                Some(raw) => match latest::decode_shadow(&raw) {
                    Some((ts, ver)) if ts <= read_ts => {
                        let (hdr, vals) = row_proj::decode_version_projected(schema, ver, needed)
                            .map_err(SqlError::from)?;
                        if hdr == row::HEADER_TOMBSTONE { None } else { Some(vals) }
                    }
                    _ => index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                        .map_err(SqlError::from)?,
                },
                None if shadow_ok => None,
                None => index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                    .map_err(SqlError::from)?,
            };
            if let Some(vals) = row_opt {
                if filter_eq.is_none_or(|(ci, tv)| vals.get(ci) == Some(tv)) {
                    matched.push((pk.clone(), vals));
                }
            }
        }
    }
    Ok(matched)
}

async fn commit_fast_delete_matched(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    matched: Vec<(Vec<u8>, Vec<Value>)>,
    read_ts: u64,
    sec_bulk_prefix: Option<(u32, Vec<u8>)>,
) -> SqlResult<Option<ExecOutcome>> {
    let n = matched.len() as u64;
    if n == 0 {
        return Ok(Some(ExecOutcome::Affected(0)));
    }
    if tx::latch::has_active_latches() {
        let owner = sess.txn.as_ref().map(|t| t.id).unwrap_or(0);
        let latch_keys: Vec<tx::latch::LatchKey> =
            matched.iter().map(|(pk, _)| (schema.id, pk.clone())).collect();
        tx::latch::check_write_conflict(owner, &latch_keys)?;
    }
    if let Some(txn) = sess.txn.as_mut() {
        if let Some((cpos, pfx)) = sec_bulk_prefix {
            if txn.savepoints.is_empty() {
                txn.bulk_idx_deletes.push((schema.id, cpos, pfx));
            }
        }
        for (pk, old_vals) in matched {
            tx::stage_delete_with_old(txn, schema, pk, Some(old_vals))?;
        }
        return Ok(Some(ExecOutcome::Affected(n)));
    }

    let pk_refs: Vec<&[u8]> = matched.iter().map(|(pk, _)| pk.as_slice()).collect();
    let row_refs: Vec<&[Value]> = matched.iter().map(|(_, v)| v.as_slice()).collect();
    let stripes = tx::commit_latch::stripes_for_table_batch(schema, &pk_refs, &row_refs);
    let _write_guard =
        tx::commit_latch::acquire_stripes(shared.sql_ts.commit_latches(), &stripes).await;

    let idx_refs: Vec<IndexRef> = schema.indexes.iter().map(IndexRef::of).collect();
    let mut batch = WriteBatch::default();
    let tomb = row::encode_tombstone();
    let (ts, horizon_guard) = shared.sql_ts.begin_commit(n, read_ts);
    for (next_ts, (pk, old_vals)) in (ts.start..).zip(matched.iter()) {
        let slot = row::row_slot(schema, pk);
        latest::put_version_and_shadow(&mut batch, schema, slot, pk, next_ts, tomb.clone());
        let side = index::RowSide { pk_key: pk, values: old_vals };
        for ix in &idx_refs {
            let ops = index::entries_for_row(schema, ix, Some(side), None).map_err(SqlError::from)?;
            for (k, v) in ops {
                match v {
                    Some(val) => batch.put(k, val),
                    None => batch.delete(k),
                }
            }
        }
    }
    tx::floor::stamp_stripe(&mut batch, stripes.first().copied(), ts.end - 1);
    let _ = tx::pipeline_elr::commit_or_defer_sql_batch(
        shared,
        sess,
        schema.ordered_native,
        batch,
        _write_guard,
        horizon_guard,
        ts.start,
        ts.end - 1,
    )
    .await?;
    crate::sql::exec::select_htap::invalidate_table(&shared.store, schema.id);
    Ok(Some(ExecOutcome::Affected(n)))
}

fn extract_simple_col_eq_lit(expr: &Expr) -> Option<(&str, &Value)> {
    let Expr::BinaryOp { op: BinOp::Eq, left, right } = expr else { return None };
    match (left.as_ref(), right.as_ref()) {
        (Expr::Col { name, .. }, Expr::Lit(v)) => Some((name.as_str(), v)),
        (Expr::Lit(v), Expr::Col { name, .. }) => Some((name.as_str(), v)),
        _ => None,
    }
}

fn find_plain_single_col_index<'a>(schema: &'a TableSchema, col: &str) -> Option<&'a IndexDef> {
    schema.indexes.iter().find(|ix| {
        ix.vector.is_none()
            && ix.predicate.is_none()
            && !ix.force_index_id_ns
            && ix.columns.len() <= 1
            && ix.columns.iter().all(|c| c.asc && c.expr_sql.is_none())
            && ix.column.eq_ignore_ascii_case(col)
    })
}

pub(crate) fn has_any_referencing_fk(
    shared: &Shared,
    txn: Option<&tx::Txn>,
    parent_table: &str,
) -> bool {
    let tables = crate::sql::exec::txn_ddl::list_effective_tables(shared, txn);
    tables.iter().any(|t| {
        t.foreign_keys.iter().any(|fk| fk.ref_table.eq_ignore_ascii_case(parent_table))
    })
}

fn build_delete_projection_mask(schema: &TableSchema, filter_col_idx: Option<usize>) -> Vec<bool> {
    let mut needed = vec![false; schema.columns.len()];
    if let Some(fi) = filter_col_idx {
        if fi < needed.len() {
            needed[fi] = true;
        }
    }
    for pk_col in &schema.pk {
        if let Some(i) = schema.column_index(pk_col) {
            needed[i] = true;
        }
    }
    for ix in &schema.indexes {
        if ix.predicate.is_some() || ix.columns.iter().any(|c| c.expr_sql.is_some()) {
            needed.fill(true);
            return needed;
        }
        if let Some(i) = schema.column_index(&ix.column) {
            needed[i] = true;
        }
        for c in &ix.columns {
            if let Some(i) = schema.column_index(&c.name) {
                needed[i] = true;
            }
        }
    }
    needed
}
