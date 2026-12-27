//! SQL explicit transaction commit, conflict validation, and rollback (`18-4` split).

use super::*;

/// COMMIT: validate -> stamp -> flush. The snapshot is released on every
/// exit path; a failed commit leaves nothing behind (the caller dropped
/// the buffer by handing it over).
pub async fn commit(shared: &Shared, txn: Txn) -> SqlResult<()> {
    commit_with_sync(shared, txn, 2).await
}

/// Commit `txn` honoring session `PRAGMA synchronous` (`0=OFF, 1=NORMAL, 2+=FULL`).
pub async fn commit_with_sync(shared: &Shared, txn: Txn, sync_level: i64) -> SqlResult<()> {
    let read_ts = txn.read_ts;
    let txn_id = txn.id;
    let out = commit_inner(shared, txn, sync_level).await;
    shared.sql_ts.unregister_snapshot(read_ts);
    // Every exit path releases the txn's row latches & row intents (success,
    // conflict, io error): a failed commit must not strand locks.
    crate::sql::tx::latch::release_owner(txn_id);
    crate::sql::tx::row_intent::release_txn(shared.sql_ts.row_intents(), txn_id);
    out
}

async fn commit_inner(shared: &Shared, mut txn: Txn, sync_level: i64) -> SqlResult<()> {
    if txn.writes.is_empty()
        && txn.bulk_deletes.is_empty()
        && txn.appends.is_empty()
        && txn.staged_ddl.is_empty()
        && txn.staged_sequences.is_empty()
    {
        return Ok(()); // read-only txn: nothing to validate or write
    }
    if !txn.bulk_deletes.is_empty()
        && (!txn.staged_ddl.is_empty() || !txn.appends.is_empty() || !txn.savepoints.is_empty())
    {
        materialize_bulk_deletes(&mut txn);
    }
    let ddl_commit = if !txn.staged_ddl.is_empty() {
        Some(
            crate::sql::exec::txn_ddl::commit_staged_ddl_catalog(shared, txn.staged_ddl.clone())
                .await?,
        )
    } else {
        None
    };
    if let Some(ref dc) = ddl_commit {
        if !dc.dropped_table_ids.is_empty() {
            txn.writes
                .retain(|(tid, _), _| !dc.dropped_table_ids.contains(tid));
            txn.olds
                .retain(|(tid, _), _| !dc.dropped_table_ids.contains(tid));
        }
    }
    if txn.writes.is_empty() && txn.bulk_deletes.is_empty() && txn.appends.is_empty() {
        if let Some(dc) = ddl_commit {
            crate::sql::exec::txn_ddl::backfill_staged_indexes(shared, dc.backfill_targets).await?;
        }
        if !txn.staged_sequences.is_empty() {
            crate::sql::exec::sequence::flush_staged_sequences(shared, &txn.staged_sequences)
                .await?;
        }
        return Ok(());
    }
    // M3: with a ready cluster and any remote slot-owner, the commit
    // becomes a 2PC (participants validate; the coordinator's own
    // slice runs through the same participant code by direct call).
    // Single-node deployments never enter this branch: the exact M2
    // batch sequence below stays untouched. Segments travel inside the
    // plan attached to the coordinator's own slice.
    // The write frontier is reserved BEFORE planning so the plan's ts
    // range can never stamp versions below the txn's read point; the
    // plan (or the local batch below) allocates one ts per staged
    // write plus one per appended segment.
    let bulk_count: u64 = txn.bulk_deletes.iter().map(|b| b.pks.len() as u64).sum();
    let want = txn.writes.len() as u64 + bulk_count + txn.appends.len() as u64;
    // Index ops derived BEFORE the reserve: the strict predicate must
    // see the same key set `dist::plan::build` routes -- row versions
    // PLUS unique reservations and secondary ops, each by its own slot.
    // A txn whose rows are all local can still run as 2PC when an index
    // plane hashes to a remote owner, and must fail fast then too.
    let mut schemas = written_schemas(shared, &txn);
    let htap_tids: Vec<u32> = schemas.keys().copied().collect();
    for bd in &txn.bulk_deletes {
        shared.sql_ts.invalidate_monotone_pk(bd.schema.id);
    }
    for tid in schemas.keys() {
        shared.sql_ts.invalidate_monotone_pk(*tid);
    }
    if let Some(ref dc) = ddl_commit {
        if !dc.added_index_ids.is_empty() {
            for (tid, s) in schemas.iter_mut() {
                Arc::make_mut(s)
                    .indexes
                    .retain(|ix| !dc.added_index_ids.contains(&(*tid, ix.id)));
            }
        }
    }
    // Index maintenance BEFORE the rows land: old row sides are
    // recovered from the store at the txn's own snapshot (the same
    // versions its reads would have seen), unique claims are validated
    // against them, and the entry ops ride in the same commit batch.
    // Same vector-posting RMW window as apply_writes: latch every
    // touched schema's vector indexes across ops-compute + commit batch
    // (BTreeMap order = deterministic multi-table lock order).
    let mut vec_guards = Vec::new();
    for schema in schemas.values() {
        vec_guards
            .extend(crate::sql::index::vector::lock_schema_indexes(&shared.latch, schema).await);
    }
    // Enforce row-latch conflicts held by other transactions before committing.
    let latch_keys: Vec<crate::sql::tx::latch::LatchKey> =
        if crate::sql::tx::latch::has_active_latches() {
            txn.writes.keys().cloned().collect()
        } else {
            Vec::new()
        };
    crate::sql::tx::latch::check_write_conflict(txn.id, &latch_keys)?;

    let is_remote =
        crate::sql::dist::routing(shared).is_some_and(|r| r.addrs.iter().any(|a| a != &r.host));
    if is_remote {
        if !txn.bulk_deletes.is_empty() {
            materialize_bulk_deletes(&mut txn);
            schemas = written_schemas(shared, &txn);
        }
        let idx = commit_index_ops(shared, &txn, &schemas)?;
        let mut probes: Vec<Vec<u8>> = txn
            .writes
            .keys()
            .map(|(table_id, pk)| crate::sql::dist::row_probe(*table_id, pk))
            .collect();
        probes.extend(idx.iter().map(|(k, _)| k.clone()));
        let strict = crate::sql::dist::any_remote_owner(shared, &probes);
        shared
            .sql_ts
            .reserve_write_frontier(txn.read_ts, want, strict)
            .await?;
        if let Some(plan) = crate::sql::dist::plan::try_plan_txn(shared, &txn)? {
            return crate::sql::dist::twopc::run(shared, &plan).await;
        }
    }
    // Collect old rows for any touched table carrying unique indexes so both
    // vacated and newly-claimed unique-key stripes are locked deterministically.
    let mut old_unique_rows: Vec<(u32, Vec<Value>)> = Vec::new();
    for (tid, pk) in txn.writes.keys() {
        if let Some(schema) = schemas.get(tid) {
            if schema
                .indexes
                .iter()
                .any(|i| i.unique && i.vector.is_none())
            {
                let old = match txn.olds.get(&(*tid, pk.clone())) {
                    Some(v) => v.clone(),
                    None => {
                        crate::sql::index::visible_row_at_pk(&shared.store, schema, pk, txn.read_ts)
                            .map_err(SqlError::from)?
                    }
                };
                if let Some(o) = old {
                    old_unique_rows.push((*tid, o));
                }
            }
        }
    }
    let bulk_total: usize = txn.bulk_deletes.iter().map(|b| b.pks.len()).sum();
    let use_barrier = txn.writes.len() + bulk_total >= 1024;
    let stripes = if use_barrier {
        Vec::new()
    } else {
        crate::sql::tx::commit_latch::stripes_for_txn(&txn.writes, &schemas, &old_unique_rows)
    };
    // H2-1 (02-1): sharded per-key commit latch serializes conflicting PK and
    // unique-index writers; large >= 1024-row commits take the O(1) barrier lock.
    let commit_t0 = std::time::Instant::now();
    let _write_guard = if use_barrier {
        crate::sql::tx::commit_latch::acquire_exclusive(shared.sql_ts.commit_latches()).await
    } else {
        crate::sql::tx::commit_latch::acquire_stripes(shared.sql_ts.commit_latches(), &stripes)
            .await
    };
    crate::monitor_sql::observe_lock_wait(
        &shared.monitor.sql_storage,
        commit_t0.elapsed().as_secs_f64(),
    );
    crate::sql::tx::latch::check_write_conflict(txn.id, &latch_keys)?;
    if shared.sql_ts.raw_now_ts() > txn.read_ts {
        if !txn.bulk_deletes.is_empty() {
            // Concurrent writes happened since read_ts: verify no conflict on bulk-deleted PKs too.
            for bd in &txn.bulk_deletes {
                for pk in &bd.pks {
                    let prefix = row::version_prefix_for(&bd.schema, pk);
                    if let Some(newest) = newest_version_ts_at_prefix(&shared.store, &prefix).map_err(SqlError::from)? {
                        if newest > txn.read_ts {
                            return Err(SqlError::new(
                                ErrorCode::WriteConflict,
                                format!("write-write conflict on table {} pk {}", bd.schema.id, hex(pk)),
                            ));
                        }
                    }
                }
            }
        }
        super::super::group_commit::conflict_check_with_oracle(&shared.store, &shared.sql_ts, &txn, &schemas)?;
    }
    let idx = commit_index_ops(shared, &txn, &schemas)?;
    let mut metas = Vec::new();
    let batch_bytes = if txn.appends.is_empty() {
        let mut seq_batch = WriteBatch::with_capacity(txn.bulk_idx_deletes.len() + 2);
        for (_, _, prefix) in &txn.bulk_idx_deletes {
            let upper = crate::store::rocksdb::key_upper_bound(prefix);
            seq_batch.delete_range(prefix, upper.as_deref().unwrap_or(&[]));
        }
        let local_seq_updates = crate::sql::exec::sequence::stage_local_sequences_in_batch(
            shared,
            &txn.staged_sequences,
            &mut seq_batch,
        );
        let bulk_markers: Vec<(u32, Vec<u32>)> = txn
            .bulk_deletes
            .iter()
            .map(|b| (b.schema.id, b.other_sec_cols.clone()))
            .collect();
        let pending = super::super::group_commit::PendingSqlTxn {
            writes: std::mem::take(&mut txn.writes),
            bulk_deletes: std::mem::take(&mut txn.bulk_deletes),
            schemas,
            idx,
            extra_batch: seq_batch,
            read_ts: txn.read_ts,
            stripe0: stripes.first().copied(),
        };
        #[cfg(feature = "backend-orkv")]
        let all_ordered = pending.schemas.values().all(|sc| sc.ordered_native);
        let res = if all_ordered && super::super::group_commit::can_group_commit(&shared.store) {
            let Some(elr) = super::super::group_commit::try_stage_sql_txn_elr(
                &shared.store,
                &shared.sql_ts,
                pending,
            )? else {
                return Err(SqlError::new(ErrorCode::Unknown, "ELR stage unavailable"));
            };
            if let Some(updates) = local_seq_updates {
                crate::sql::exec::sequence::apply_local_sequence_updates(shared, updates);
            }
            for (tid, cols) in &bulk_markers {
                shared.sql_ts.mark_shadow_invalidated(*tid);
                for &cpos in cols {
                    shared.sql_ts.mark_index_dirty(*tid, cpos);
                }
            }
            drop(_write_guard);
            crate::sql::tx::row_intent::release_txn(shared.sql_ts.row_intents(), txn.id);
            let committed =
                super::super::group_commit::await_sql_txn_elr(Arc::clone(&shared.store), shared.sql_ts.group_committer(), elr).await?;
            shared.sql_ts.await_visible(committed.target_ts).await;
            (committed.bytes, committed.wave_len.max(1), true)
        } else {
            let res = super::super::group_commit::commit_sql_txn(
                Arc::clone(&shared.store),
                Arc::clone(&shared.sql_ts),
                pending,
                sync_level,
            )
            .await?;
            let seq_atomic = local_seq_updates.is_some();
            if let Some(updates) = local_seq_updates {
                crate::sql::exec::sequence::apply_local_sequence_updates(shared, updates);
            }
            for (tid, cols) in &bulk_markers {
                shared.sql_ts.mark_shadow_invalidated(*tid);
                for &cpos in cols {
                    shared.sql_ts.mark_index_dirty(*tid, cpos);
                }
            }
            drop(_write_guard);
            shared.sql_ts.await_visible(res.target_ts).await;
            (res.bytes, res.wave_len.max(1), seq_atomic)
        };
        #[cfg(not(feature = "backend-orkv"))]
        let res = {
            let res = super::super::group_commit::commit_sql_txn(
                Arc::clone(&shared.store),
                Arc::clone(&shared.sql_ts),
                pending,
                sync_level,
            )
            .await?;
            let seq_atomic = local_seq_updates.is_some();
            if let Some(updates) = local_seq_updates {
                crate::sql::exec::sequence::apply_local_sequence_updates(shared, updates);
            }
            drop(_write_guard);
            shared.sql_ts.await_visible(res.target_ts).await;
            (res.bytes, res.wave_len.max(1), seq_atomic)
        };
        res
    } else {
        // Rows and columnar appends share ONE ts range and publish in one
        // atomic batch: rows take the head, one ts per columnar table's
        // segment takes the tail (BTreeMap order = deterministic).
        let total = txn.writes.len() as u64 + txn.appends.len() as u64;
        let (ts, horizon_guard) = shared.sql_ts.begin_commit(total, txn.read_ts);
        let row_ts = ts.start..ts.start + txn.writes.len() as u64;
        let mut batch = build_commit_batch(&txn.writes, &schemas, row_ts)?;
        crate::sql::index::maintain::apply_ops(&mut batch, idx);
        for (i, (table, rows)) in txn.appends.iter().enumerate() {
            let commit_ts = ts.start + txn.writes.len() as u64 + i as u64;
            let meta = crate::sql::columnar::commit::flush_appends(shared, table, rows, commit_ts)?;
            let encoded = crate::sql::columnar::meta::encode_meta(&meta)
                .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
            batch.put(
                crate::sql::columnar::meta::meta_key(meta.table_id, meta.segment_id),
                encoded,
            );
            metas.push(meta);
        }
        floor::stamp_stripe(&mut batch, stripes.first().copied(), ts.end - 1);
        let local_seq_updates = crate::sql::exec::sequence::stage_local_sequences_in_batch(
            shared,
            &txn.staged_sequences,
            &mut batch,
        );
        let bytes = batch.size_in_bytes();
        let wave_sz = ops::batch_write_sql_async(Arc::clone(&shared.store), batch, sync_level)
            .await
            .map_err(SqlError::from)?;
        let seq_atomic = local_seq_updates.is_some();
        if let Some(updates) = local_seq_updates {
            crate::sql::exec::sequence::apply_local_sequence_updates(shared, updates);
        }
        drop(_write_guard);
        horizon_guard.finish_and_await_visible().await;
        (bytes, wave_sz.max(1), seq_atomic)
    };
    let (batch_bytes, wave_sz, seq_flushed_atomically) = batch_bytes;
    for tid in htap_tids {
        crate::sql::exec::select_htap::invalidate_table(&shared.store, tid);
    }
    if ddl_commit.is_some() {
        crate::sql::exec::select_htap::invalidate_store(&shared.store);
    }
    crate::monitor_sql::observe_group_commit(&shared.monitor.sql_storage, wave_sz, batch_bytes);
    crate::monitor_sql::observe_commit(
        &shared.monitor.sql_storage,
        commit_t0.elapsed().as_secs_f64(),
    );
    for m in &metas {
        crate::sql::columnar::registry_of(shared).insert(m);
    }
    if let Some(dc) = ddl_commit {
        crate::sql::exec::txn_ddl::backfill_staged_indexes(shared, dc.backfill_targets).await?;
    }
    if !seq_flushed_atomically && !txn.staged_sequences.is_empty() {
        crate::sql::exec::sequence::flush_staged_sequences(shared, &txn.staged_sequences).await?;
    }
    Ok(())
}


/// ROLLBACK (and connection-end cleanup): release the snapshot and
/// discard the staged writes -- none of them ever reached the store.
pub fn rollback(oracle: &Oracle, txn: Txn) {
    oracle.unregister_snapshot(txn.read_ts);
    // Savepoints, row latches, and row intents die with the txn.
    crate::sql::tx::latch::release_owner(txn.id);
    crate::sql::tx::row_intent::release_txn(oracle.row_intents(), txn.id);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

