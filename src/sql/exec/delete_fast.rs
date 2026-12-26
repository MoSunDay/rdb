//! Fast covering-index bulk DELETE path (`15-1`).
//!
//! For `DELETE FROM tbl WHERE idx_col = <literal>` on `ordered_native` tables
//! without `ORDER BY`, `LIMIT`, `RETURNING`, triggers, or child-table foreign
//! keys, bypasses `MAX_INDEX_PKS = 1000` SeqScan fallback:
//! 1. Scans ONLY the matching secondary/unique index key prefix to collect exact
//!    candidate PKs (`O(matches)` instead of `O(table_size)`).
//! 2. Fetches those rows in batched `multi_get_physical` chunks of 512 using
//!    `row_proj::decode_version_projected`, decoding ONLY PK + filter + indexed
//!    columns (skipping wide non-indexed payload columns).
//! 3. Stages directly into an open `Txn` (preserving all indexed columns in
//!    `txn.olds` so `COMMIT` removes every secondary index accurately) or commits
//!    autocommit tombstones + index deletes in ONE pre-sized `WriteBatch`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::sql::exec::expr::coerce;
use crate::sql::exec::write::pk_key_of;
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

/// Attempt the fast index-driven bulk DELETE path.
/// Returns `Ok(Some(ExecOutcome))` if handled, or `Ok(None)` to fall back to the
/// general `delete()` path with 100% identical semantics.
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
    let Some(filter) = filter else {
        return Ok(None);
    };
    let Some((col_name, lit)) = extract_simple_col_eq_lit(filter) else {
        return Ok(None);
    };
    let Some(col_idx) = schema.column_index(col_name) else {
        return Ok(None);
    };
    let Some(idx_def) = find_plain_single_col_index(schema, col_name) else {
        return Ok(None);
    };
    // Any trigger or child-table FK constraint falls back to general delete path.
    if crate::sql::exec::trigger::has_triggers_for(shared, sess, &schema.name, crate::sql::storage::constraints_schema::TriggerEvent::Delete) {
        return Ok(None);
    }
    if sess.pragmas.foreign_keys && has_any_referencing_fk(shared, sess.txn.as_ref(), &schema.name)
    {
        return Ok(None);
    }
    // Vector indexes need special posting-list locking/cleanup via general path.
    if schema.indexes.iter().any(|ix| ix.vector.is_some()) {
        return Ok(None);
    }

    let target_val = coerce(lit.clone(), schema.columns[col_idx].sql_type)?;
    if matches!(target_val, Value::Null) {
        return Ok(Some(ExecOutcome::Affected(0)));
    }
    let col_key = keys::col_key_of(&target_val).map_err(SqlError::from)?;
    let read_ts = sess.txn.as_ref().map(|t| t.read_ts).unwrap_or_else(|| {
        shared.sql_ts.sync_cursor_frontier();
        shared.sql_ts.now()
    });

    // 1. Collect candidate PKs strictly from the matching index prefix (already sorted).
    let mut disk_pks: Vec<Vec<u8>> = Vec::new();
    let mut sec_bulk_prefix: Option<Vec<u8>> = None;
    if idx_def.unique {
        let uk = keys::unique_key_for(schema, col_idx as u32, &col_key);
        if let Some(pk) = ops::get_physical(&shared.store, &uk).map_err(SqlError::from)? {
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

    // Ultra-fast deferred bulk indexed DELETE inside explicit Txn (`15-1`):
    // When >= 256 PKs match a non-unique secondary index on a plain-secondary-only
    // ordered_native table with no active concurrent snapshots, no savepoints, and
    // no prior writes to this table in the txn, stage PKs directly onto
    // `txn.bulk_deletes` (ZERO `mget`, ZERO `decode`, ZERO `BTreeMap` inserts!).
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

    // Include any intra-transaction staged writes for this table.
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

    // 2. Build minimal column projection mask (PK + filter col + all indexed cols).
    let needed = build_delete_projection_mask(schema, col_idx);
    let mut matched: Vec<(Vec<u8>, Vec<Value>)> =
        Vec::with_capacity(disk_pks.len() + staged_matches.len());

    for chunk in disk_pks.chunks(MGET_CHUNK) {
        let shadow_keys: Vec<Vec<u8>> = chunk
            .iter()
            .map(|pk| latest::latest_key(schema.id, pk))
            .collect();
        let fetched =
            store::multi_get_physical_bytes(&shared.store, &shadow_keys).map_err(SqlError::from)?;
        for (pk, raw_opt) in chunk.iter().zip(fetched) {
            let row_opt = match raw_opt {
                Some(raw) => match latest::decode_shadow(&raw) {
                    Some((ts, ver)) if ts <= read_ts => {
                        let (hdr, vals) = row_proj::decode_version_projected(schema, ver, &needed)
                            .map_err(SqlError::from)?;
                        if hdr == row::HEADER_TOMBSTONE {
                            None
                        } else {
                            Some(vals)
                        }
                    }
                    _ => index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                        .map_err(SqlError::from)?,
                },
                None => index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                    .map_err(SqlError::from)?,
            };
            if let Some(vals) = row_opt {
                if vals.get(col_idx) == Some(&target_val) {
                    matched.push((pk.clone(), vals));
                }
            }
        }
    }
    for (pk, vals) in staged_matches {
        matched.push((pk, vals));
    }

    let n = matched.len() as u64;
    if n == 0 {
        return Ok(Some(ExecOutcome::Affected(0)));
    }

    // 4. Latch conflict check (zero-alloc shortcut when no FOR UPDATE/SHARE latches exist).
    if tx::latch::has_active_latches() {
        let owner = sess.txn.as_ref().map(|t| t.id).unwrap_or(0);
        let latch_keys: Vec<tx::latch::LatchKey> =
            matched.iter().map(|(pk, _)| (schema.id, pk.clone())).collect();
        tx::latch::check_write_conflict(owner, &latch_keys)?;
    }

    // 5a. Inside an explicit transaction: stage deletes with projected `olds` (all indexed cols populated).
    if let Some(txn) = sess.txn.as_mut() {
        if let Some(pfx) = sec_bulk_prefix {
            if txn.savepoints.is_empty() {
                txn.bulk_idx_deletes.push((schema.id, col_idx as u32, pfx));
            }
        }
        for (pk, old_vals) in matched {
            tx::stage_delete_with_old(txn, schema, pk, Some(old_vals))?;
        }
        return Ok(Some(ExecOutcome::Affected(n)));
    }

    // 5b. Autocommit: single pre-sized WriteBatch with tombstones + latest shadows + index deletes.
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
        let side = index::RowSide {
            pk_key: pk,
            values: old_vals,
        };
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
    let _ = ops::batch_write_sql_async(Arc::clone(&shared.store), batch, sess.pragmas.synchronous)
        .await
        .map_err(SqlError::from)?;
    drop(_write_guard);
    horizon_guard.finish_and_await_visible().await;
    crate::sql::exec::select_htap::invalidate_table(&shared.store, schema.id);
    Ok(Some(ExecOutcome::Affected(n)))
}

fn extract_simple_col_eq_lit(expr: &Expr) -> Option<(&str, &Value)> {
    let Expr::BinaryOp {
        op: BinOp::Eq,
        left,
        right,
    } = expr
    else {
        return None;
    };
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

fn has_any_referencing_fk(
    shared: &Shared,
    txn: Option<&tx::Txn>,
    parent_table: &str,
) -> bool {
    let tables = crate::sql::exec::txn_ddl::list_effective_tables(shared, txn);
    tables.iter().any(|t| {
        t.foreign_keys
            .iter()
            .any(|fk| fk.ref_table.eq_ignore_ascii_case(parent_table))
    })
}

fn build_delete_projection_mask(schema: &TableSchema, filter_col_idx: usize) -> Vec<bool> {
    let mut needed = vec![false; schema.columns.len()];
    if filter_col_idx < needed.len() {
        needed[filter_col_idx] = true;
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

#[allow(dead_code)]
fn _assert_pk_key_used(schema: &TableSchema, vals: &[Value]) -> SqlResult<Vec<u8>> {
    pk_key_of(schema, vals)
}
