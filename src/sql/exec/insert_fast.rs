//! Single-pass autocommit multi-row INSERT fast path split from `insert_common` (`16-4`).

use super::*;

/// Fast single-pass autocommit multi-row INSERT (`15-1`):
/// computes each PK once, checks strict_pk in one `multi_get_physical` batch,
/// reuses a single row-encoding buffer, and writes row versions + shadows +
/// non-unique secondary indexes directly into one `WriteBatch` without
/// intermediate `RowWrite`/`Sides`/`Transition`/`IndexOps` allocations.
pub(crate) async fn try_fast_autocommit_insert(
    shared: &crate::state::Shared,
    sess: &mut crate::sql::exec::SqlSession,
    schema: &TableSchema,
    full_rows: &[Vec<Value>],
    strict_pk: bool,
) -> SqlResult<Option<crate::sql::exec::ExecOutcome>> {
    use std::collections::HashSet;
    use crate::sql::exec::write::pk_key_of;
    use crate::sql::index::{self, keys, IndexRef};
    use crate::sql::storage::{latest, row, row_project};
    use crate::sql::tx;
    use crate::store::{self, WriteBatch};

    if sess.txn.is_some()
        || !schema.ordered_native
        || schema.key_model == crate::sql::storage::schema::KeyModel::PrimaryKey
        || crate::sql::exec::write_apply::cluster_spans_remote(shared)
        || !schema.checks.is_empty()
        || (sess.pragmas.foreign_keys && !schema.foreign_keys.is_empty())
        || schema.indexes.iter().any(|ix| ix.unique || ix.vector.is_some() || ix.predicate.is_some() || ix.force_index_id_ns || ix.columns.len() > 1 || ix.columns.iter().any(|c| !c.asc || c.expr_sql.is_some()))
        || crate::sql::exec::trigger::has_triggers_for(shared, sess, &schema.name, crate::sql::storage::constraints_schema::TriggerEvent::Insert)
    {
        return Ok(None);
    }

    let n = full_rows.len() as u64;
    let read_ts = crate::sql::tx::pipeline_elr::session_read_ts(shared, sess);
    let single_int_pk_col = if schema.pk.len() == 1 {
        schema.column_index(&schema.pk[0]).filter(|&i| {
            schema.columns[i].sql_type == crate::sql::storage::schema::SqlType::Int
        })
    } else {
        None
    };

    let mut skip_disk_pk_check = false;
    if strict_pk {
        if let Some(pk_i) = implicit_int_pk_index(schema) {
            if let Some(Value::Int(first_id)) = full_rows.first().and_then(|r| r.get(pk_i)) {
                let mut prev = *first_id;
                let mut strictly_asc = true;
                for row_vals in &full_rows[1..] {
                    match row_vals.get(pk_i) {
                        Some(Value::Int(id)) if *id > prev => prev = *id,
                        _ => {
                            strictly_asc = false;
                            break;
                        }
                    }
                }
                if strictly_asc
                    && shared
                        .sql_ts
                        .try_claim_monotone_pk_range(schema.id, *first_id, prev)
                {
                    skip_disk_pk_check = true;
                }
            }
        }
    }

    // Ultra-fast zero-PK-alloc path for monotone single-int PK batches (`15-1`):
    // avoids 200k `Vec<u8>` PK heap allocs + encodes all 200 row shadows in ONE shared Bytes arena.
    if skip_disk_pk_check && !tx::latch::has_active_latches() {
        if let Some(pk_i) = single_int_pk_col {
            if let Some(_write_guard) =
                tx::commit_latch::try_acquire_barrier_write(shared.sql_ts.commit_latches())
            {
                let sec_cols: Vec<usize> = schema
                    .indexes
                    .iter()
                    .map(|ix| index::column_pos(schema, &IndexRef::of(ix)))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(SqlError::from)?;
                let tid_be = schema.id.to_be_bytes();
                let sec_be: Vec<(usize, [u8; 4])> = sec_cols
                    .iter()
                    .map(|&c| (c, (c as u32).to_be_bytes()))
                    .collect();
                let mut batch = WriteBatch::with_capacity(full_rows.len() * (2 + sec_cols.len()) + 2);
                let (ts, horizon_guard) = shared.sql_ts.begin_commit(n, read_ts);
                let mut arena = Vec::with_capacity(full_rows.len() * 64);
                let mut spans: Vec<(usize, usize)> = Vec::with_capacity(full_rows.len());
                for (next_ts, values) in (ts.start..).zip(full_rows.iter()) {
                    let start = arena.len();
                    arena.extend_from_slice(&next_ts.to_be_bytes());
                    row_project::encode_row_append(schema, values, &mut arena)
                        .map_err(SqlError::from)?;
                    spans.push((start, arena.len()));
                }
                let arena_bytes = bytes::Bytes::from(arena);
                for ((next_ts, values), (start, end)) in
                    (ts.start..).zip(full_rows.iter()).zip(spans)
                {
                    let Value::Int(id) = values[pk_i] else {
                        unreachable!("checked strictly_asc Value::Int");
                    };
                    let mut pk_arr = [0u8; 9];
                    pk_arr[0] = 0x02;
                    pk_arr[1..9].copy_from_slice(&((id as u64) ^ (1u64 << 63)).to_be_bytes());
                    let shadow_bytes = arena_bytes.slice(start..end);
                    let row_bytes = arena_bytes.slice((start + 8)..end);

                    let mut lkey = Vec::with_capacity(14);
                    lkey.push(latest::LATEST_ROW_TAG);
                    lkey.extend_from_slice(&tid_be);
                    lkey.extend_from_slice(&pk_arr);
                    batch.put_bytes_owned(lkey, shadow_bytes);

                    let mut vkey = Vec::with_capacity(22);
                    vkey.push(crate::storage_port::keyspace::NAMESPACE_SQL_ROW);
                    vkey.extend_from_slice(&tid_be);
                    vkey.extend_from_slice(&pk_arr);
                    vkey.extend_from_slice(&(!next_ts).to_be_bytes());
                    batch.put_bytes_owned(vkey, row_bytes);

                    for &(cpos, cpos_be) in &sec_be {
                        let v = &values[cpos];
                        if !matches!(v, Value::Null) {
                            let mut ikey = Vec::with_capacity(34);
                            ikey.push(crate::storage_port::keyspace::NAMESPACE_SQL_IDX);
                            ikey.push(crate::sql::storage::codec::KIND_SQL_INDEX);
                            ikey.extend_from_slice(&tid_be);
                            ikey.extend_from_slice(&cpos_be);
                            keys::col_key_append(v, &mut ikey).map_err(SqlError::from)?;
                            ikey.extend_from_slice(&pk_arr);
                            batch.put_empty_owned(ikey);
                        }
                    }
                }
                tx::floor::stamp_stripe(&mut batch, None, ts.end - 1);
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
                return Ok(Some(crate::sql::exec::ExecOutcome::Affected(n)));
            }
        }
    }

    let mut pks: Vec<Vec<u8>> = Vec::with_capacity(full_rows.len());
    if let Some(pk_i) = single_int_pk_col {
        for row_vals in full_rows {
            if let Value::Int(id) = row_vals[pk_i] {
                let mut buf = Vec::with_capacity(9);
                buf.push(0x02);
                buf.extend_from_slice(&((id as u64) ^ (1u64 << 63)).to_be_bytes());
                pks.push(buf);
            } else {
                pks.push(pk_key_of(schema, row_vals)?);
            }
        }
    } else {
        for row_vals in full_rows {
            pks.push(pk_key_of(schema, row_vals)?);
        }
    }

    if strict_pk && !skip_disk_pk_check {
            shared.sql_ts.invalidate_monotone_pk(schema.id);
            let mut seen: HashSet<&[u8]> = HashSet::with_capacity(pks.len());
            for (idx, pk) in pks.iter().enumerate() {
                if !seen.insert(pk.as_slice()) {
                    return Err(SqlError::new(
                        ErrorCode::DupEntry,
                        format!("Duplicate entry for PRIMARY key at row {idx}"),
                    ));
                }
            }
            for (chunk_idx, chunk) in pks.chunks(512).enumerate() {
                let lkeys: Vec<Vec<u8>> = chunk
                    .iter()
                    .map(|pk| latest::latest_key(schema.id, pk))
                    .collect();
                let fetched =
                    store::multi_get_physical_published_bytes(&shared.store, &lkeys).map_err(SqlError::from)?;
                for (offset, (pk, raw_opt)) in chunk.iter().zip(fetched).enumerate() {
                    let live = match raw_opt {
                        Some(raw) => match latest::decode_shadow(&raw) {
                            Some((ts, ver)) if ts <= read_ts => {
                                ver.first().copied() != Some(row::HEADER_TOMBSTONE)
                            }
                            _ => index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                                .map_err(SqlError::from)?
                                .is_some(),
                        },
                        None => {
                            shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
                                && index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                                    .map_err(SqlError::from)?
                                    .is_some()
                        }
                    };
                    if live {
                        let row_i = chunk_idx * 512 + offset;
                        return Err(SqlError::new(
                            ErrorCode::DupEntry,
                            format!("Duplicate entry for PRIMARY key at row {row_i}"),
                        ));
                    }
                }
            }
    }

    if tx::latch::has_active_latches() {
        let lkeys: Vec<tx::latch::LatchKey> =
            pks.iter().map(|pk| (schema.id, pk.clone())).collect();
        tx::latch::check_write_conflict(0, &lkeys)?;
    }

    let (stripes, _write_guard) = if full_rows.len() >= 128 {
        if let Some(bg) = tx::commit_latch::try_acquire_barrier_write(shared.sql_ts.commit_latches())
        {
            (Vec::new(), bg)
        } else {
            let pk_refs: Vec<&[u8]> = pks.iter().map(Vec::as_slice).collect();
            let st = tx::commit_latch::stripes_for_table_batch(schema, &pk_refs, &[]);
            let g = tx::commit_latch::acquire_stripes(shared.sql_ts.commit_latches(), &st).await;
            (st, g)
        }
    } else {
        let pk_refs: Vec<&[u8]> = pks.iter().map(Vec::as_slice).collect();
        let st = tx::commit_latch::stripes_for_table_batch(schema, &pk_refs, &[]);
        let g = tx::commit_latch::acquire_stripes(shared.sql_ts.commit_latches(), &st).await;
        (st, g)
    };

    // Pre-resolve simple secondary index column positions once per batch.
    let sec_cols: Vec<usize> = schema
        .indexes
        .iter()
        .map(|ix| {
            let iref = IndexRef::of(ix);
            index::column_pos(schema, &iref)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(SqlError::from)?;

    let mut batch = WriteBatch::with_capacity(full_rows.len() * (2 + sec_cols.len()) + 4);
    let (ts, horizon_guard) = shared.sql_ts.begin_commit(n, read_ts);
    let tid_be = schema.id.to_be_bytes();
    let sec_be: Vec<(usize, [u8; 4])> = sec_cols
        .iter()
        .map(|&c| (c, (c as u32).to_be_bytes()))
        .collect();

    for (next_ts, (pk, values)) in (ts.start..).zip(pks.iter().zip(full_rows.iter())) {
        let mut shadow_vec = Vec::with_capacity(96);
        shadow_vec.extend_from_slice(&next_ts.to_be_bytes());
        row_project::encode_row_append(schema, values, &mut shadow_vec).map_err(SqlError::from)?;
        let shadow_bytes = bytes::Bytes::from(shadow_vec);
        let row_bytes = shadow_bytes.slice(8..);

        let mut lkey = Vec::with_capacity(5 + pk.len());
        lkey.push(latest::LATEST_ROW_TAG);
        lkey.extend_from_slice(&tid_be);
        lkey.extend_from_slice(pk);
        batch.put_bytes_owned(lkey, shadow_bytes);

        let mut vkey = Vec::with_capacity(13 + pk.len());
        vkey.push(crate::storage_port::keyspace::NAMESPACE_SQL_ROW);
        vkey.extend_from_slice(&tid_be);
        vkey.extend_from_slice(pk);
        vkey.extend_from_slice(&(!next_ts).to_be_bytes());
        batch.put_bytes_owned(vkey, row_bytes);

        for &(cpos, cpos_be) in &sec_be {
            let v = &values[cpos];
            if !matches!(v, Value::Null) {
                let mut ikey = Vec::with_capacity(26 + pk.len());
                ikey.push(crate::storage_port::keyspace::NAMESPACE_SQL_IDX);
                ikey.push(crate::sql::storage::codec::KIND_SQL_INDEX);
                ikey.extend_from_slice(&tid_be);
                ikey.extend_from_slice(&cpos_be);
                keys::col_key_append(v, &mut ikey).map_err(SqlError::from)?;
                ikey.extend_from_slice(pk);
                batch.put_empty_owned(ikey);
            }
        }
    }
    // Non-AUTOINCREMENT implicit INTEGER PRIMARY KEY already updated `sql_seq_floors`
    // in-memory inside `build_and_allocate` and does NOT populate `sqlite_sequence`, so
    // skip the per-batch Raft write lock + 2 extra catalog KV writes (`15-1`).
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
    Ok(Some(crate::sql::exec::ExecOutcome::Affected(n)))
}
