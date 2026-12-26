//! Index-accelerated O(log N) FK row lookup and atomic multi-table RocksDB batch
//! commit shared by `exec::constraints` (`03-4`).

use std::collections::{BTreeMap, BTreeSet};

use crate::store::WriteBatch;

use crate::sql::exec::expr::eq_values;
use crate::sql::exec::scan;
use crate::sql::exec::write::{pk_key_of, RowWrite};
use std::sync::Arc;

use crate::sql::exec::SqlSession;
use crate::sql::index::maintain::{self, Transition};
use crate::sql::index::{self, composite, keys, IndexRef, RowSide};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::schema::{IndexDef, TableSchema, Value};
use crate::sql::tx::{self, Txn, TxnWrite};
use crate::state::Shared;
use crate::store::ops;

/// Locate all visible rows in `child_schema` where `fk_cols` match any tuple in
/// `parent_tuples`, preferring an O(log N) secondary or composite index scan
/// when one covers the leading FK column(s). Falls back to `visible_rows` only
/// when no matching index exists.
pub(crate) fn find_matching_child_rows(
    shared: &Shared,
    txn: Option<&Txn>,
    child_schema: &TableSchema,
    fk_col_indices: &[usize],
    parent_tuples: &[Vec<Value>],
    read_ts: u64,
    skip_pks: Option<&std::collections::HashSet<(u32, Vec<u8>)>>,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    if parent_tuples.is_empty() || child_schema.engine.is_columnar() {
        return Ok(Vec::new());
    }
    let best_idx = find_fk_index(child_schema, fk_col_indices);
    if let Some((idx_def, prefix_len)) = best_idx {
        let mut pks: BTreeSet<Vec<u8>> = BTreeSet::new();
        if parent_tuples.len() > 1
            && !idx_def.unique
            && !idx_def.uses_composite_codec()
            && prefix_len == 1
        {
            if let Some(col_pos) = child_schema.column_index(&idx_def.column) {
                let col_ty = child_schema.columns[col_pos].sql_type;
                let mut prefixes: Vec<Vec<u8>> = Vec::with_capacity(parent_tuples.len());
                for tuple in parent_tuples {
                    if !matches!(tuple[0], Value::Null) {
                        let ck = keys::col_key_of(&tuple[0]).map_err(SqlError::from)?;
                        prefixes.push(keys::secondary_value_prefix_for(
                            child_schema,
                            col_pos as u32,
                            &ck,
                        ));
                    }
                }
                prefixes.sort();
                prefixes.dedup();
                if let (Some(first), Some(last)) = (prefixes.first(), prefixes.last()) {
                    let upper = crate::store::key_upper_bound(last).unwrap_or_default();
                    let wanted: std::collections::HashSet<Vec<u8>> = parent_tuples
                        .iter()
                        .filter(|t| !matches!(t[0], Value::Null))
                        .filter_map(|t| keys::col_key_of(&t[0]).ok())
                        .collect();
                    ops::for_each_range(&shared.store, first, &upper, &mut |k, _| {
                        if let Some((_, _, _, tail)) = keys::parse_index_key(k) {
                            if let Some((ck, pk)) = keys::split_tail(&tail, col_ty) {
                                if wanted.contains(ck) {
                                    pks.insert(pk.to_vec());
                                }
                            }
                        }
                        true
                    })
                    .map_err(SqlError::from)?;
                }
            }
        } else {
            for tuple in parent_tuples {
                let prefix_vals = &tuple[..prefix_len];
                for pk in lookup_pks_by_prefix(&shared.store, child_schema, idx_def, prefix_vals)? {
                    pks.insert(pk);
                }
            }
        }
        let mut by_pk: BTreeMap<Vec<u8>, Vec<Value>> = BTreeMap::new();
        let pk_vec: Vec<Vec<u8>> = match skip_pks {
            Some(sk) => pks
                .into_iter()
                .filter(|pk| !sk.contains(&(child_schema.id, pk.clone())))
                .collect(),
            None => pks.into_iter().collect(),
        };
        let tuple_set = build_parent_tuple_set(parent_tuples);
        if !pk_vec.is_empty() {
            for r in scan::rows_by_pks(&shared.store, child_schema, &pk_vec, read_ts)? {
                let pk = pk_key_of(child_schema, &r)?;
                if row_matches_parent_fast(&r, fk_col_indices, parent_tuples, tuple_set.as_ref())? {
                    by_pk.insert(pk, r);
                }
            }
        }
        if let Some(t) = txn {
            for ((tid, pk), w) in &t.writes {
                if *tid != child_schema.id {
                    continue;
                }
                if skip_pks.is_some_and(|sk| sk.contains(&(child_schema.id, pk.clone()))) {
                    continue;
                }
                match w {
                    tx::TxnWrite::Tombstone => {
                        by_pk.remove(pk);
                    }
                    tx::TxnWrite::Row(r) => {
                        if row_matches_parent_fast(
                            r,
                            fk_col_indices,
                            parent_tuples,
                            tuple_set.as_ref(),
                        )? {
                            by_pk.insert(pk.clone(), r.clone());
                        } else {
                            by_pk.remove(pk);
                        }
                    }
                }
            }
        }
        return Ok(by_pk.into_iter().collect());
    }

    let tuple_set = build_parent_tuple_set(parent_tuples);
    let mut rows = scan::visible_rows(&shared.store, child_schema, read_ts)?;
    if let Some(t) = txn {
        rows = tx::merge_rows(child_schema, rows, t)?;
    }
    let mut matched = Vec::new();
    for r in rows {
        let pk = pk_key_of(child_schema, &r)?;
        if skip_pks.is_some_and(|sk| sk.contains(&(child_schema.id, pk.clone()))) {
            continue;
        }
        if row_matches_parent_fast(&r, fk_col_indices, parent_tuples, tuple_set.as_ref())? {
            matched.push((pk, r));
        }
    }
    Ok(matched)
}

fn find_fk_index<'a>(
    schema: &'a TableSchema,
    fk_col_indices: &[usize],
) -> Option<(&'a IndexDef, usize)> {
    let mut best: Option<(&'a IndexDef, usize)> = None;
    for idx in &schema.indexes {
        if idx.predicate.is_some() || idx.vector.is_some() {
            continue;
        }
        let cols = idx.effective_columns();
        let mut matched = 0usize;
        for (i, &fk_pos) in fk_col_indices.iter().enumerate() {
            let Some(ic) = cols.get(i) else { break };
            if schema.column_index(&ic.name) == Some(fk_pos) {
                matched += 1;
            } else {
                break;
            }
        }
        if matched > 0 && best.is_none_or(|(_, b)| matched > b) {
            best = Some((idx, matched));
        }
    }
    best
}

/// O(log N) RocksDB prefix seek for single-column OR composite secondary/unique indexes.
pub(crate) fn lookup_pks_by_prefix(
    store: &crate::store::Store,
    schema: &TableSchema,
    def: &IndexDef,
    prefix_vals: &[Value],
) -> SqlResult<Vec<Vec<u8>>> {
    if prefix_vals.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Vec::new());
    }
    let iref = IndexRef::of(def);
    if !def.uses_composite_codec() {
        return index::lookup_pks(store, schema, &iref, &prefix_vals[0]).map_err(SqlError::from);
    }
    let cols = def.effective_columns();
    let ns_id = composite::index_ns_id(schema, def);
    let mut encoded = Vec::new();
    for (v, c) in prefix_vals.iter().zip(cols.iter()) {
        encoded.extend_from_slice(&composite::encode_col_part(v, c.asc).map_err(SqlError::from)?);
    }
    let mut pks = Vec::new();
    if def.unique {
        let prefix = keys::unique_key_for(schema, ns_id, &encoded);
        ops::for_each_prefix(store, std::slice::from_ref(&prefix), &mut |_, v| {
            pks.push(v.to_vec());
            true
        })
        .map_err(SqlError::from)?;
    } else {
        let prefix = keys::secondary_value_prefix_for(schema, ns_id, &encoded);
        ops::for_each_prefix(store, std::slice::from_ref(&prefix), &mut |k, _| {
            if let Some((_, _, _, tail)) = keys::parse_index_key(k) {
                if let Ok((_, rest)) = composite::decode_composite_values(schema, &cols, &tail) {
                    pks.push(rest.to_vec());
                }
            }
            true
        })
        .map_err(SqlError::from)?;
    }
    Ok(pks)
}

fn row_matches_any_tuple(
    row: &[Value],
    fk_col_indices: &[usize],
    parent_tuples: &[Vec<Value>],
) -> SqlResult<bool> {
    if fk_col_indices
        .iter()
        .any(|&i| matches!(row[i], Value::Null))
    {
        return Ok(false);
    }
    for pt in parent_tuples {
        let mut all_eq = true;
        for (&ci, pv) in fk_col_indices.iter().zip(pt.iter()) {
            if !eq_values(&row[ci], pv)? {
                all_eq = false;
                break;
            }
        }
        if all_eq {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Commit writes across multiple tables (outer DML + cascaded FK children) in
/// ONE single atomic RocksDB `WriteBatch` under one monotonic timestamp range.
pub(crate) async fn apply_multi_table_writes(
    shared: &Shared,
    read_ts: u64,
    batches: Vec<(TableSchema, Vec<RowWrite>)>,
) -> SqlResult<()> {
    let mut total_versions = 0u64;
    let mut prepared = Vec::with_capacity(batches.len());
    for (schema, writes) in batches {
        if writes.is_empty() {
            continue;
        }
        let mut sides = Vec::with_capacity(writes.len());
        for w in writes {
            let put = match w.put {
                Some(v) => Some((pk_key_of(&schema, &v)?, v)),
                None => None,
            };
            let dels: Vec<(Vec<u8>, Vec<Value>, bool)> = w
                .deletes
                .into_iter()
                .map(|(pk, vals)| {
                    let tomb = put.as_ref().map(|(ppk, _)| ppk != &pk).unwrap_or(true);
                    if tomb {
                        total_versions += 1;
                    }
                    (pk, vals, tomb)
                })
                .collect();
            if put.is_some() {
                total_versions += 1;
            }
            sides.push((dels, put));
        }
        prepared.push((schema, sides));
    }
    if total_versions == 0 {
        return Ok(());
    }

    let (ts, guard) = shared.sql_ts.begin_commit(total_versions, read_ts);
    let mut next_ts = ts.start;
    let mut wb = WriteBatch::default();

    for (schema, sides) in &prepared {
        let mut trans = Vec::with_capacity(sides.len());
        for (dels, put) in sides {
            for (pk, vals, _) in dels {
                if let Some((ppk, pvals)) = put {
                    if ppk == pk {
                        trans.push(Transition {
                            old: Some(RowSide {
                                pk_key: pk,
                                values: vals,
                            }),
                            new: Some(RowSide {
                                pk_key: ppk,
                                values: pvals,
                            }),
                        });
                    } else {
                        trans.push(Transition::delete(RowSide {
                            pk_key: pk,
                            values: vals,
                        }));
                    }
                } else {
                    trans.push(Transition::delete(RowSide {
                        pk_key: pk,
                        values: vals,
                    }));
                }
            }
            if let Some((ppk, pvals)) = put {
                if dels.iter().all(|(dpk, _, _)| dpk != ppk) {
                    trans.push(Transition::insert(RowSide {
                        pk_key: ppk,
                        values: pvals,
                    }));
                }
            }
        }
        let idx_ops = maintain::batch_ops(&shared.store, schema, &trans)?;
        for (dels, put) in sides {
            for (pk, _, tomb) in dels {
                if *tomb {
                    let slot = row::row_slot(schema, pk);
                    crate::sql::storage::latest::put_version_and_shadow(
                        &mut wb,
                        schema,
                        slot,
                        pk,
                        next_ts,
                        row::encode_tombstone(),
                    );
                    next_ts += 1;
                }
            }
            if let Some((pk, vals)) = put {
                let slot = row::row_slot(schema, pk);
                let enc = row::encode_row(schema, vals).map_err(SqlError::from)?;
                crate::sql::storage::latest::put_version_and_shadow(
                    &mut wb, schema, slot, pk, next_ts, enc,
                );
                next_ts += 1;
            }
        }
        maintain::apply_ops(&mut wb, idx_ops);
    }
    tx::floor::stamp(&mut wb, ts.end - 1);
    ops::batch_write_async(Arc::clone(&shared.store), wb)
        .await.inspect(|_| crate::sql::exec::select_htap::invalidate_store(&shared.store))
        .map_err(SqlError::from)?;
    guard.finish_and_await_visible().await;
    Ok(())
}

pub(crate) fn parent_key_exists(
    shared: &Shared,
    sess: &SqlSession,
    parent: &TableSchema,
    parent_cols: &[String],
    parent_indices: &[usize],
    vals: &[Value],
    read_ts: u64,
) -> SqlResult<bool> {
    let is_pk = parent_cols.len() == parent.pk.len()
        && parent_cols
            .iter()
            .zip(parent.pk.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b));
    if is_pk {
        let mut probe_row = vec![Value::Null; parent.columns.len()];
        for (&pi, v) in parent_indices.iter().zip(vals.iter()) {
            probe_row[pi] = v.clone();
        }
        let pk = row::pk_encode_row(parent, &probe_row).map_err(SqlError::from)?;
        if let Some(txn) = sess.txn.as_ref() {
            if let Some(w) = txn.writes.get(&(parent.id, pk.clone())) {
                return Ok(matches!(w, TxnWrite::Row(_)));
            }
        }
        return Ok(
            index::visible_row_at_pk(&shared.store, parent, &pk, read_ts)
                .map_err(SqlError::from)?
                .is_some(),
        );
    }

    for idx in &parent.indexes {
        if idx.predicate.is_none() && idx.vector.is_none() {
            let cols = idx.effective_columns();
            if cols.len() >= parent_cols.len()
                && parent_cols
                    .iter()
                    .zip(cols.iter())
                    .all(|(a, b)| a.eq_ignore_ascii_case(&b.name))
            {
                let pks = lookup_pks_by_prefix(&shared.store, parent, idx, vals)?;
                for pk in pks {
                    if let Some(txn) = sess.txn.as_ref() {
                        if matches!(
                            txn.writes.get(&(parent.id, pk.clone())),
                            Some(TxnWrite::Tombstone)
                        ) {
                            continue;
                        }
                    }
                    if index::visible_row_at_pk(&shared.store, parent, &pk, read_ts)
                        .map_err(SqlError::from)?
                        .is_some()
                    {
                        return Ok(true);
                    }
                }
                if let Some(txn) = sess.txn.as_ref() {
                    for ((tid, _), w) in &txn.writes {
                        if *tid == parent.id {
                            if let TxnWrite::Row(r) = w {
                                if parent_indices
                                    .iter()
                                    .zip(vals.iter())
                                    .all(|(&pi, v)| eq_values(&r[pi], v).unwrap_or(false))
                                {
                                    return Ok(true);
                                }
                            }
                        }
                    }
                }
                return Ok(false);
            }
        }
    }

    let mut rows = scan::visible_rows(&shared.store, parent, read_ts)?;
    if let Some(txn) = sess.txn.as_ref() {
        rows = crate::sql::tx::merge_rows(parent, rows, txn)?;
    }
    for r in rows {
        if parent_indices
            .iter()
            .zip(vals.iter())
            .all(|(&pi, v)| eq_values(&r[pi], v).unwrap_or(false))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn encode_fk_tuple(vals: &[Value]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for v in vals {
        if matches!(v, Value::Null) {
            return None;
        }
        let enc = crate::sql::storage::codec::encode_key(v).ok()?;
        out.extend_from_slice(&(enc.len() as u32).to_be_bytes());
        out.extend_from_slice(&enc);
    }
    Some(out)
}

fn build_parent_tuple_set(
    parent_tuples: &[Vec<Value>],
) -> Option<std::collections::HashSet<Vec<u8>>> {
    let mut set = std::collections::HashSet::with_capacity(parent_tuples.len());
    for t in parent_tuples {
        if t.iter().any(|v| matches!(v, Value::Null)) {
            continue;
        }
        set.insert(encode_fk_tuple(t)?);
    }
    Some(set)
}

fn row_matches_parent_fast(
    row: &[Value],
    fk_col_indices: &[usize],
    parent_tuples: &[Vec<Value>],
    tuple_set: Option<&std::collections::HashSet<Vec<u8>>>,
) -> SqlResult<bool> {
    if let Some(set) = tuple_set {
        let mut key = Vec::new();
        for &ci in fk_col_indices {
            let v = &row[ci];
            if matches!(v, Value::Null) {
                return Ok(false);
            }
            let Ok(enc) = crate::sql::storage::codec::encode_key(v) else {
                return row_matches_any_tuple(row, fk_col_indices, parent_tuples);
            };
            key.extend_from_slice(&(enc.len() as u32).to_be_bytes());
            key.extend_from_slice(&enc);
        }
        return Ok(set.contains(&key));
    }
    row_matches_any_tuple(row, fk_col_indices, parent_tuples)
}
