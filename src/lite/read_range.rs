//! Lite stream group history read, new-entry delivery, and result merging (`18-4` split).

use super::*;

/// This consumer's PEL history past `after`: rows owned by THIS
/// consumer only (XCLAIM is the transfer path), joined back to their
/// log entries (dangling rows skipped). Never blocks, never mutates.
pub(super) fn read_history(
    ctx: &Ctx<'_>,
    s: &StreamSpec,
    group: &[u8],
    consumer: &[u8],
    after: EntryId,
    count: usize,
) -> Result<Vec<Entry>, String> {
    // scan_pend's `from` is INCLUSIVE (XPENDING range semantics) while
    // the explicit id is an EXCLUSIVE start -- probe from its successor
    // or the entry the caller last processed would come straight back.
    // (The limit is a row cap applied before the consumer filter, like
    // every bounded PEL walk.)
    let Some(from) = succ_id(after) else {
        return Ok(Vec::new());
    };
    let rows = pel::scan_pend(
        &ctx.shared.store,
        &s.prefix,
        &s.stream,
        group,
        from,
        Some(count),
    )?;
    let mut out = Vec::new();
    for row in rows {
        if row.state.consumer != consumer {
            continue;
        }
        // Dangling receipt (log entry trimmed / stream deleted): the
        // PEL/entry reconciliation drops the row; nothing to serve.
        let Some(raw) = ops::get_physical(
            &ctx.shared.store,
            &model::entry_key(&s.prefix, &s.stream, row.id),
        )?
        else {
            continue;
        };
        if let Some(fields) = model::decode_entry(&raw) {
            out.push(Entry { id: row.id, fields });
        }
    }
    Ok(out)
}

/// Deliver new entries of every `>` stream to `consumer`. All their
/// meta latches are taken AT ONCE in byte-sorted key order (the shared
/// deadlock convention, see `flush_offsets_once`) and held across the
/// awaited commit: under the guards each stream re-loads its watermark
/// (NOGROUP re-check -- XGROUP DESTROY may have committed while we were
/// parked), scans past it, advances the watermark, bumps the pending
/// backlog, and adds its PEL rows plus -- first sight of the consumer
/// only -- the registry row to ONE batch committed once: a crash either
/// records a delivery whole or not at all, and watermark + PEL rows can
/// never disagree on disk.
pub(super) async fn deliver_new(
    ctx: &mut Ctx<'_>,
    fresh: &[StreamSpec],
    group: &[u8],
    consumer: &[u8],
    count: usize,
) -> Result<Vec<StreamEntries>, DeliverErr> {
    // MAXDELIVERY groups join the latch set with their DLQ target
    // (offset-cache peeks; the up-front validation warmed the cache).
    // DRIFT RE-VALIDATION: the DLQ names are peeked before the locks,
    // and a DESTROY + re-CREATE with a DIFFERENT DLQ can commit in
    // between -- writing the new target's window without its latch
    // would race every DLQ writer on it. A set that still covers the
    // re-peek under the lock is final (group config is frozen under
    // the stream latches); a drifted one is dropped and re-taken.
    let shared = ctx.shared;
    let dlq_of = |s: &StreamSpec| {
        dlq::group_dlq_target(offset::peek_cached(&shared.lite.offsets, &s.stream, group).as_ref())
    };
    let mut guards;
    loop {
        let dlq_names: Vec<Vec<u8>> = fresh.iter().filter_map(&dlq_of).collect();
        let mut keys: Vec<Vec<u8>> = fresh
            .iter()
            .map(|s| model::meta_key(&s.prefix, &s.stream))
            .collect();
        keys.extend(
            dlq_names
                .iter()
                .filter_map(|n| dlq::dlq_latch_key_for(ctx.shared.conf.keyspace_layout, n)),
        );
        keys.sort();
        keys.dedup();
        guards = Vec::with_capacity(keys.len());
        for k in &keys {
            guards.push(crate::ds::latch::lock(&shared.latch, k).await);
        }
        if fresh.iter().filter_map(&dlq_of).collect::<Vec<_>>() == dlq_names {
            break;
        }
        drop(guards); // stale set: re-peek and re-lock
    }
    let mut batch = crate::store::WriteBatch::default();
    let mut results = Vec::new();
    let mut total: u64 = 0;
    let mut dlq_count: u64 = 0;
    let mut tally_sum = dlq::TransferTally::default();
    let mut marks: Vec<(Vec<u8>, Option<offset::RollbackMark>)> = Vec::new();
    let mut transferred: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
    let now_ms = crate::ds::expire::now_ms();
    for s in fresh {
        let Some(st) = group_state(ctx, s, group) else {
            rollback_marks(ctx.shared, group, &mut marks);
            return Err(DeliverErr::NoGroup(s.stream.clone()));
        };
        // Ordered groups: queue-exclusive ownership + in-flight cap.
        // The cap is the throughput knob -- 1 (default) is strict
        // serial (RocketMQ-orderly equivalent), a larger window is a
        // Kafka-style prefetch pipeline; a fenced-out or window-full
        // queue simply delivers nothing this round. A blocked reader
        // PARKS on that closed gate instead of spinning: such streams
        // park as gated targets woken by the stream's meta-key signals
        // (XADD / XACK / takeover / SETID / DESTROY) plus
        // lease-granular slices -- lease expiry never notifies -- and
        // re-probe the gate after every registration (see
        // ordered_gate_closed / park_wait).
        let mut cap = count;
        let mut epoch = 0u64;
        if st.ordered {
            let window = st.inflight_max.saturating_sub(st.pending);
            if window == 0 {
                continue; // in-flight window full: acks free slots
            }
            super::ordered::ensure_epoch_seeded(
                &ctx.shared.lite.owners,
                &ctx.shared.store,
                &s.prefix,
                &s.stream,
                group,
            );
            match super::ordered::acquire(
                &ctx.shared.lite.owners,
                &s.stream,
                group,
                consumer,
                now_ms,
                ctx.shared.lite.lease_ms(),
            ) {
                super::ordered::Access::Own {
                    epoch: live,
                    took_over,
                } => {
                    epoch = live;
                    if took_over {
                        // Ownership changed hands (or was freshly taken):
                        // wake parked contenders so a blocked would-be
                        // owner re-checks instead of sleeping out its
                        // BLOCK budget.
                        crate::ds::wait::notify(
                            &ctx.shared.wait_hub,
                            &model::meta_key(&s.prefix, &s.stream),
                        );
                    }
                    cap = (window as usize).min(count);
                }
                super::ordered::Access::Busy { .. } => continue, // fenced out
            }
        }
        let v = entries::scan_entries(&ctx.shared.store, &s.prefix, &s.stream, st.delivered, cap)
            .map_err(DeliverErr::Store)?;
        if v.is_empty() {
            continue;
        }
        // Watermark forward + backlog +n in memory: the 200ms flusher
        // persists the watermark; the PEL rows are durable right here.
        if let Some(last) = v.last().map(|e| e.id) {
            offset::advance_delivered(&ctx.shared.lite.offsets, &s.stream, group, last);
        }
        // Rows already pending (a rewind re-delivery: restart to the
        // committed watermark, XGROUP SETID back) are re-OWNED by this
        // reader with their delivery count carried over and bumped --
        // XCLAIM history survives a crash redelivery; only brand-new
        // ids grow the backlog counter.
        let already_pending: std::collections::HashMap<EntryId, u64> = pel::scan_pend(
            &ctx.shared.store,
            &s.prefix,
            &s.stream,
            group,
            st.delivered,
            Some(v.len()),
        )
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.id, row.state.times_delivered))
        .collect();
        // MAXDELIVERY gate (dlq): over-cap re-deliveries transfer to the
        // DLQ instead of being served; fresh rows can never trip one.
        let (v, moved, mark) = match dlq::gate_delivery(
            dlq::transfer_ctx(ctx.shared, &mut batch, &s.prefix, &s.stream, group, &st),
            v,
            &already_pending,
            consumer,
            now_ms,
        ) {
            Ok(gated) => gated,
            Err(e) => {
                rollback_marks(ctx.shared, group, &mut marks);
                return Err(DeliverErr::Store(e));
            }
        };
        if moved.resolved > 0 {
            dlq_count += moved.resolved as u64;
            transferred.push((s.prefix.clone(), s.stream.clone(), st.dlq.clone()));
        }
        tally_sum.dlq_created += moved.dlq_created;
        tally_sum.moved += moved.moved;
        // Preserve only the FIRST (pre-batch) snapshot per stream so duplicate
        // streams in one XREADGROUP roll back to the true initial state.
        if !marks.iter().any(|(st_name, _)| st_name == &s.stream) {
            marks.push((s.stream.clone(), mark));
        }
        for e in &v {
            let times = already_pending
                .get(&e.id)
                .map_or(1, |old| old.saturating_add(1));
            batch.put(
                pel::pend_key(&s.prefix, &s.stream, group, e.id),
                pel::encode_pend(&pel::PendState {
                    consumer: consumer.to_vec(),
                    delivered_ms: now_ms,
                    times_delivered: times,
                    epoch,
                }),
            );
        }
        // Registry row rides the batch EVERY delivery now (not just the
        // first sight): `seen_ms` is the idle-GC activity clock, and the
        // rewrite preserves the remembered `created_ms` -- one extra
        // small put inside the batch the PEL rows already sync, no new
        // commit and no new fsync per operation.
        let created = ctx
            .shared
            .lite
            .ensure_consumer(&s.stream, group, consumer, now_ms)
            .unwrap_or(now_ms);
        batch.put(
            pel::consumer_key(&s.prefix, &s.stream, group, consumer),
            pel::encode_consumer(&pel::ConsumerState {
                created_ms: created,
                seen_ms: now_ms,
            }),
        );
        total += v.len() as u64;
        // A dead-letter-only round delivers nothing: an empty entry
        // list would reply `[[stream, *0]]` -- an inner empty-array
        // marker that breaks the nil-for-empty-stream contract and
        // wakes BLOCK readers with an empty response. Drop it; the
        // transfers still commit (dlq_count) and the caller replies
        // nil or re-parks.
        if !v.is_empty() {
            results.push((s.stream.clone(), v));
        }
    }
    // A dead-letter-only round still commits: the transfers are it.
    if !results.is_empty() || dlq_count > 0 {
        if let Err(e) = ctx.commit(batch).await {
            // The watermark must never name ids the store never
            // resolved: rewind the mutated groups to their pre-batch
            // snapshots, so the entries stay pending/redeliverable.
            rollback_marks(ctx.shared, group, &mut marks);
            return Err(DeliverErr::Store(e));
        }
        // Accounting follows the commit (a void batch counts nothing).
        dlq::account_tally(ctx.shared, tally_sum);
        // One observation per command; a zero count is a no-op.
        monitor::observe_lite_message(&ctx.shared.monitor, "read", total);
        monitor::observe_lite_message(&ctx.shared.monitor, "dlq", dlq_count);
        // Transfers free window slots and grow the DLQ: wake readers.
        for (p, s, d) in &transferred {
            dlq::notify_transfer(ctx.shared, p, s, d);
        }
    }
    Ok(results)
}

/// Rewind every group a planned (partially planned or failed) delivery
/// batch touched back to its [`offset::RollbackMark`] snapshot: the
/// cached watermark/pending moves of a transfer must never survive a
/// store commit failure (the flusher would persist them; the poison
/// entries would be neither in the DLQ nor redeliverable).
fn rollback_marks(
    shared: &state::Shared,
    group: &[u8],
    marks: &mut Vec<(Vec<u8>, Option<offset::RollbackMark>)>,
) {
    for (stream, mark) in marks.drain(..) {
        offset::restore(&shared.lite.offsets, &stream, group, mark);
    }
}

/// Weave per-stream results back into the caller's STREAMS-list order
/// (`>` deliveries and history are collected apart).
pub(super) fn merge_results(
    specs: &[StreamSpec],
    mut fresh: Vec<StreamEntries>,
    mut history: Vec<StreamEntries>,
) -> Vec<StreamEntries> {
    let mut merged = Vec::new();
    for s in specs {
        if let Some(pos) = fresh.iter().position(|(n, _)| n == &s.stream) {
            merged.push(fresh.remove(pos));
        } else if let Some(pos) = history.iter().position(|(n, _)| n == &s.stream) {
            merged.push(history.remove(pos));
        }
    }
    merged
}
