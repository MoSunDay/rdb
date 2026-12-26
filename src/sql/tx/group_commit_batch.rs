//! SQL commit batch assembly, secondary-index planning, bulk deletes, and conflict check (`16-4`).

use super::*;

/// Index-entry ops of a whole staged write set, per table, with unique
/// constraints checked at the txn snapshot. Rows the txn inserts (no
/// visible old version) plan as inserts; staged rows replace their
/// snapshot-visible predecessors; tombstones plan as deletes. Unique
/// claims therefore see exactly what a serial re-execution would.
pub fn commit_index_ops(
    shared: &Shared,
    txn: &Txn,
    schemas: &BTreeMap<u32, Arc<TableSchema>>,
) -> SqlResult<crate::sql::index::IndexOps> {
    use crate::sql::index::{maintain, RowSide};

    let mut ops = crate::sql::index::IndexOps::new();
    for (&table_id, schema) in schemas {
        if schema.indexes.is_empty() {
            continue;
        }
        let range_lo = (table_id, Vec::new());
        let range_hi = (table_id.saturating_add(1), Vec::new());
        let fast_sec_only = schema.indexes.iter().all(|ix| {
            !ix.unique
                && ix.vector.is_none()
                && ix.predicate.is_none()
                && ix.columns.iter().all(|c| c.asc && c.expr_sql.is_none())
        });
        if fast_sec_only {
            use crate::sql::index::{self, composite, keys, IndexRef};
            enum FastSec {
                Plain { cpos: usize },
                Composite { ns_id: u32, cols: Vec<usize> },
            }
            let mut specs = Vec::with_capacity(schema.indexes.len());
            for ix in &schema.indexes {
                let iref = IndexRef::of(ix);
                if iref.uses_composite_codec() {
                    let ns_id = composite::index_ns_id_ref(schema, &iref).map_err(SqlError::from)?;
                    let mut cols = Vec::with_capacity(ix.columns.len().max(1));
                    for c in iref.effective_columns() {
                        let ci = schema.column_index(&c.name).ok_or_else(|| {
                            SqlError::from(format!("index column '{}' missing", c.name))
                        })?;
                        cols.push(ci);
                    }
                    specs.push(FastSec::Composite { ns_id, cols });
                } else {
                    let cpos = index::column_pos(schema, &iref).map_err(SqlError::from)?;
                    specs.push(FastSec::Plain { cpos });
                }
            }
            let bulk_prefixes: Vec<(usize, &[u8])> = txn
                .bulk_idx_deletes
                .iter()
                .filter(|(tid, _, _)| *tid == table_id)
                .map(|(_, cpos, pfx)| (*cpos as usize, pfx.as_slice()))
                .collect();
            let tid_be = table_id.to_be_bytes();
            for (k, w) in txn.writes.range(range_lo..range_hi) {
                let pk = &k.1;
                let fetched_old;
                let old_ref: Option<&[Value]> = match txn.olds.get(k) {
                    Some(captured) => captured.as_deref(),
                    None => {
                        fetched_old = crate::sql::index::visible_row_at_pk(
                            &shared.store,
                            schema,
                            pk,
                            txn.read_ts,
                        )
                        .map_err(SqlError::from)?;
                        fetched_old.as_deref()
                    }
                };
                let new_ref: Option<&[Value]> = match w {
                    crate::sql::tx::TxnWrite::Row(values) => Some(values.as_slice()),
                    crate::sql::tx::TxnWrite::Tombstone => None,
                };
                for spec in &specs {
                    match spec {
                        FastSec::Plain { cpos } => {
                            let cpos = *cpos;
                            let ov = old_ref.and_then(|r| r.get(cpos)).filter(|v| !matches!(v, Value::Null));
                            let nv = new_ref.and_then(|r| r.get(cpos)).filter(|v| !matches!(v, Value::Null));
                            if ov == nv {
                                continue;
                            }
                            if let Some(v) = ov {
                                if schema.ordered_native {
                                    let mut ikey = Vec::with_capacity(26 + pk.len());
                                    ikey.push(crate::storage_port::keyspace::NAMESPACE_SQL_IDX);
                                    ikey.push(crate::sql::storage::codec::KIND_SQL_INDEX);
                                    ikey.extend_from_slice(&tid_be);
                                    ikey.extend_from_slice(&(cpos as u32).to_be_bytes());
                                    keys::col_key_append(v, &mut ikey).map_err(SqlError::from)?;
                                    let covered = bulk_prefixes
                                        .iter()
                                        .any(|(bc, bpfx)| *bc == cpos && ikey.as_slice() == *bpfx);
                                    if !covered {
                                        ikey.extend_from_slice(pk);
                                        ops.push((ikey, None));
                                    }
                                } else {
                                    let ck = keys::col_key_of(v).map_err(SqlError::from)?;
                                    ops.push((keys::secondary_key_for(schema, cpos as u32, &ck, pk), None));
                                }
                            }
                            if let Some(v) = nv {
                                if schema.ordered_native {
                                    let mut ikey = Vec::with_capacity(26 + pk.len());
                                    ikey.push(crate::storage_port::keyspace::NAMESPACE_SQL_IDX);
                                    ikey.push(crate::sql::storage::codec::KIND_SQL_INDEX);
                                    ikey.extend_from_slice(&tid_be);
                                    ikey.extend_from_slice(&(cpos as u32).to_be_bytes());
                                    keys::col_key_append(v, &mut ikey).map_err(SqlError::from)?;
                                    ikey.extend_from_slice(pk);
                                    ops.push((ikey, Some(Vec::new())));
                                } else {
                                    let ck = keys::col_key_of(v).map_err(SqlError::from)?;
                                    ops.push((
                                        keys::secondary_key_for(schema, cpos as u32, &ck, pk),
                                        Some(Vec::new()),
                                    ));
                                }
                            }
                        }
                        FastSec::Composite { ns_id, cols } => {
                            let same = match (old_ref, new_ref) {
                                (Some(o), Some(n)) => cols.iter().all(|&c| o.get(c) == n.get(c)),
                                (None, None) => true,
                                _ => false,
                            };
                            if same {
                                continue;
                            }
                            let ns_be = ns_id.to_be_bytes();
                            let emit = |row: &[Value], ops: &mut crate::sql::index::IndexOps, val: Option<Vec<u8>>| -> SqlResult<()> {
                                if schema.ordered_native {
                                    let mut ikey = Vec::with_capacity(10 + cols.len() * 10 + pk.len());
                                    ikey.push(crate::storage_port::keyspace::NAMESPACE_SQL_IDX);
                                    ikey.push(crate::sql::storage::codec::KIND_SQL_INDEX);
                                    ikey.extend_from_slice(&tid_be);
                                    ikey.extend_from_slice(&ns_be);
                                    for &c in cols {
                                        composite::append_col_part_asc(&row[c], &mut ikey).map_err(SqlError::from)?;
                                    }
                                    ikey.extend_from_slice(pk);
                                    ops.push((ikey, val));
                                } else {
                                    let mut ck = Vec::with_capacity(cols.len() * 10);
                                    for &c in cols {
                                        composite::append_col_part_asc(&row[c], &mut ck).map_err(SqlError::from)?;
                                    }
                                    ops.push((keys::secondary_key_for(schema, *ns_id, &ck, pk), val));
                                }
                                Ok(())
                            };
                            if let Some(o) = old_ref {
                                emit(o, &mut ops, None)?;
                            }
                            if let Some(n) = new_ref {
                                emit(n, &mut ops, Some(Vec::new()))?;
                            }
                        }
                    }
                }
            }
            continue;
        }
        let mut olds: Vec<(Vec<u8>, Option<Vec<Value>>)> = Vec::new();
        let mut news: Vec<(&Vec<u8>, Option<&Vec<Value>>)> = Vec::new();
        for (k, w) in txn.writes.range(range_lo..range_hi) {
            let pk = &k.1;
            let old = match txn.olds.get(k) {
                Some(captured) => captured.clone(),
                None => {
                    crate::sql::index::visible_row_at_pk(&shared.store, schema, pk, txn.read_ts)
                        .map_err(SqlError::from)?
                }
            };
            olds.push((pk.clone(), old));
            news.push((
                pk,
                match w {
                    crate::sql::tx::TxnWrite::Row(values) => Some(values),
                    crate::sql::tx::TxnWrite::Tombstone => None,
                },
            ));
        }
        let transitions: Vec<maintain::Transition<'_>> = olds
            .iter()
            .zip(news.iter())
            .map(|((pk, old), (npk, new))| maintain::Transition {
                old: old.as_ref().map(|o| RowSide {
                    pk_key: pk,
                    values: o,
                }),
                new: new.map(|n| RowSide {
                    pk_key: npk,
                    values: n,
                }),
            })
            .collect();
        ops.extend(maintain::batch_ops(&shared.store, schema, &transitions)?);
    }
    Ok(ops)
}


/// The commit MVCC batch: staged writes in deterministic `(table_id, pk_key)` order,
/// one timestamp each from `ts_range`.
pub fn build_commit_batch(
    writes: &BTreeMap<TxnKey, TxnWrite>,
    schemas: &BTreeMap<u32, Arc<TableSchema>>,
    ts_range: std::ops::Range<u64>,
) -> SqlResult<WriteBatch> {
    use crate::sql::parse::error::ErrorCode;
    use crate::sql::storage::row;

    let mut batch = WriteBatch::with_capacity(writes.len() * 2 + 4);
    let static_tomb = bytes::Bytes::from_static(&[row::HEADER_TOMBSTONE]);
    for (i, ((table_id, pk), w)) in writes.iter().enumerate() {
        let next = ts_range.start + i as u64;
        let schema = schemas.get(table_id).ok_or_else(|| {
            SqlError::new(
                ErrorCode::NoSuchTable,
                format!("table {table_id} was dropped during the transaction"),
            )
        })?;
        if schema.ordered_native {
            let tid_be = table_id.to_be_bytes();
            let mut lkey = Vec::with_capacity(5 + pk.len());
            lkey.push(crate::sql::storage::latest::LATEST_ROW_TAG);
            lkey.extend_from_slice(&tid_be);
            lkey.extend_from_slice(pk);
            let mut vkey = Vec::with_capacity(13 + pk.len());
            vkey.push(crate::storage_port::keyspace::NAMESPACE_SQL_ROW);
            vkey.extend_from_slice(&tid_be);
            vkey.extend_from_slice(pk);
            vkey.extend_from_slice(&(!next).to_be_bytes());
            match w {
                TxnWrite::Tombstone => {
                    let mut sh = [0u8; 9];
                    sh[..8].copy_from_slice(&next.to_be_bytes());
                    sh[8] = row::HEADER_TOMBSTONE;
                    batch.put_bytes_owned(lkey, bytes::Bytes::copy_from_slice(&sh));
                    batch.put_bytes_owned(vkey, static_tomb.clone());
                }
                TxnWrite::Row(values) => {
                    let mut sh = Vec::with_capacity(96);
                    sh.extend_from_slice(&next.to_be_bytes());
                    crate::sql::storage::row_project::encode_row_append(schema, values, &mut sh)
                        .map_err(SqlError::from)?;
                    let sh_bytes = bytes::Bytes::from(sh);
                    let row_bytes = sh_bytes.slice(8..);
                    batch.put_bytes_owned(lkey, sh_bytes);
                    batch.put_bytes_owned(vkey, row_bytes);
                }
            }
        } else {
            let val = match w {
                TxnWrite::Row(values) => row::encode_row(schema, values).map_err(SqlError::from)?,
                TxnWrite::Tombstone => row::encode_tombstone(),
            };
            crate::sql::storage::latest::put_version_and_shadow(
                &mut batch,
                schema,
                row::slot_of(*table_id, pk),
                pk,
                next,
                val,
            );
        }
    }
    if ts_range.end > ts_range.start {
        floor::stamp(&mut batch, ts_range.end - 1);
    }
    Ok(batch)
}

/// Append bulk indexed deletes (`15-1`) into the same atomic commit `WriteBatch`:
/// 1) Writes canonical `0x1F` MVCC tombstones (1 op/row, zero value alloc).
/// 2) Range-invalidates `0x1D` latest shadow cache (`delete_range`) + writes durable `0x1C` marker.
/// 3) Range-deletes the filtered secondary index prefix (`delete_range`).
/// 4) Writes durable `0x1C` dirty-index markers for any other non-unique secondary indexes.
pub fn append_bulk_deletes_to_batch(
    batch: &mut WriteBatch,
    bulk_deletes: &[BulkIndexDelete],
    mut next_ts: u64,
) {
    if bulk_deletes.is_empty() {
        return;
    }
    let static_tomb = bytes::Bytes::from_static(&[crate::sql::storage::row::HEADER_TOMBSTONE]);
    let one = bytes::Bytes::from_static(&[1u8]);
    for bd in bulk_deletes {
        let tid = bd.schema.id;
        let tid_be = tid.to_be_bytes();
        // O(1) shadow cache invalidation + durable marker.
        let mut sh_lo = Vec::with_capacity(5);
        sh_lo.push(crate::sql::storage::latest::LATEST_ROW_TAG);
        sh_lo.extend_from_slice(&tid_be);
        let sh_hi = crate::store::rocksdb::key_upper_bound(&sh_lo);
        batch.delete_range(&sh_lo, sh_hi.as_deref().unwrap_or(&[]));
        batch.put_bytes_owned(Oracle::shadow_inv_marker_key(tid), one.clone());
        // O(1) range delete of the filtered secondary index prefix.
        let idx_hi = crate::store::rocksdb::key_upper_bound(&bd.filter_prefix);
        batch.delete_range(&bd.filter_prefix, idx_hi.as_deref().unwrap_or(&[]));
        // Durable dirty-index markers for other non-unique secondary indexes on this table.
        for &cpos in &bd.other_sec_cols {
            batch.put_bytes_owned(Oracle::dirty_idx_marker_key(tid, cpos), one.clone());
        }
        // Canonical 0x1F MVCC tombstones (1 op per deleted PK).
        for pk in &bd.pks {
            let ts = next_ts;
            next_ts += 1;
            let mut vkey = Vec::with_capacity(13 + pk.len());
            vkey.push(crate::storage_port::keyspace::NAMESPACE_SQL_ROW);
            vkey.extend_from_slice(&tid_be);
            vkey.extend_from_slice(pk);
            vkey.extend_from_slice(&(!ts).to_be_bytes());
            batch.put_bytes_owned(vkey, static_tomb.clone());
        }
    }
}

/// First-committer-wins validation: every staged pk must have its
/// newest committed version at `ts <= read_ts`. A version committed
/// after our snapshot means someone else won the race -> 1213.
pub fn conflict_check(store: &Store, txn: &Txn) -> SqlResult<()> {
    for (table_id, pk) in txn.writes.keys() {
        if let Some(ts) = newest_version_ts(store, *table_id, pk).map_err(SqlError::from)? {
            if ts > txn.read_ts {
                return Err(SqlError::new(
                    crate::sql::parse::error::ErrorCode::WriteConflict,
                    format!(
                        "write-write conflict on PK (table {table_id}, key {}): \
                         committed at ts {ts} after snapshot ts {}",
                        hex(pk),
                        txn.read_ts
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Newest committed version ts of (table_id, pk_key), if any. The
/// versions of one pk sort newest-first, so the FIRST store key at or
/// after the version prefix is the newest one -- one seek per staged pk.
/// Prepared (0x02) versions count too: an in-flight 2PC write must
/// lose a racing prepare exactly like a committed one.
/// Schema-aware first-committer-wins conflict check (supports both slot-free
/// `ordered_native` tables and legacy slotted tables).
pub fn conflict_check_with_schemas(
    store: &Store,
    txn: &Txn,
    schemas: &BTreeMap<u32, Arc<TableSchema>>,
) -> SqlResult<()> {
    conflict_check_inner(store, None, txn, schemas)
}

/// Shadow-authoritative conflict check (`17-5`): when a table's latest-row shadow
/// has never been invalidated, a `None` point lookup on the shadow proves no prior
/// committed version exists without spawning an LSM range-seek iterator.
pub fn conflict_check_with_oracle(
    store: &Store,
    oracle: &Oracle,
    txn: &Txn,
    schemas: &BTreeMap<u32, Arc<TableSchema>>,
) -> SqlResult<()> {
    conflict_check_inner(store, Some(oracle), txn, schemas)
}

fn conflict_check_inner(
    store: &Store,
    oracle: Option<&Oracle>,
    txn: &Txn,
    schemas: &BTreeMap<u32, Arc<TableSchema>>,
) -> SqlResult<()> {
    for (table_id, pk) in txn.writes.keys() {
        let prefix = match schemas.get(table_id) {
            Some(s) => crate::sql::storage::row::version_prefix_for(s, pk),
            None => crate::sql::storage::row::version_prefix(*table_id, pk),
        };
        let newest = if let Some(ts) =
            crate::sql::storage::latest::probe_newest_ts_from_version_prefix(store, &prefix)
                .map_err(SqlError::from)?
        {
            Some(ts)
        } else if prefix.first() == Some(&crate::storage_port::keyspace::NAMESPACE_SQL_ROW)
            && oracle.is_some_and(|o| !o.is_shadow_invalidated(store, *table_id))
        {
            None
        } else {
            newest_version_ts_at_prefix(store, &prefix).map_err(SqlError::from)?
        };
        if let Some(ts) = newest {
            if ts > txn.read_ts {
                return Err(SqlError::new(
                    crate::sql::parse::error::ErrorCode::WriteConflict,
                    format!(
                        "write-write conflict on PK (table {table_id}, key {}):                          committed at ts {ts} after snapshot ts {}",
                        hex(pk),
                        txn.read_ts
                    ),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn newest_version_ts(
    store: &Store,
    table_id: u32,
    pk_key: &[u8],
) -> Result<Option<u64>, String> {
    let prefix = crate::sql::storage::row::version_prefix(table_id, pk_key);
    newest_version_ts_at_prefix(store, &prefix)
}

pub(crate) fn newest_version_ts_at_prefix(
    store: &Store,
    prefix: &[u8],
) -> Result<Option<u64>, String> {
    if let Some(ts) =
        crate::sql::storage::latest::probe_newest_ts_from_version_prefix(store, prefix)?
    {
        return Ok(Some(ts));
    }
    let Some(key) = ops::first_key_from(store, prefix)? else {
        return Ok(None);
    };
    if !key.starts_with(prefix) {
        return Ok(None);
    }
    Ok(crate::sql::storage::row::parse_version_key(&key).map(|(_, _, _, ts)| ts))
}

/// Schemas of every table the write set touches, by table id.
pub

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
