//! MVCC visible-row / slot-band scanning split from `sql::exec::scan` (`16-4`).

use super::*;

/// All live rows of `schema` visible at `read_ts`, ordered by primary
/// key (pk_key byte order -- deterministic scan output).
pub fn visible_rows(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    visible_rows_between(store, schema, read_ts, 0, u16::MAX)
}

/// Live rows whose slot lies in `[lo, hi]` (inclusive), visible at
/// `read_ts` and ordered by pk -- `visible_rows` restricted to one
/// slot band (the M3 scatter-gather unit: a node owns exactly its
/// band, so band scans are disjoint by construction).
pub fn visible_rows_between(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (_pk, raw) in visible_versions_between(store, schema, read_ts, lo, hi)? {
        let (header, values) = row::decode_version(schema, &raw).map_err(SqlError::from)?;
        // Only live versions are collected below; re-checking keeps a
        // corrupt entry from resurrecting as a row.
        if header == HEADER_LIVE {
            rows.push(values);
        }
    }
    Ok(rows)
}

/// `(pk_key, raw LIVE version bytes)` of every row of `schema` in slot
/// band `[lo, hi]` visible at `read_ts`, ordered by pk bytes. This is
/// the shared core of the local scan and the dist `ScanBand` reply:
/// the raw bytes are exactly what `decode_version` consumes locally,
/// so a gathered row decodes identically to a locally scanned one.
pub fn visible_versions_between(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    if schema.ordered_native {
        return crate::sql::exec::scan_stream::visible_versions_ordered_native(
            store, schema, read_ts,
        );
    }
    // Adaptive walk shape (03-perf-study gap #1): a big shared keyspace
    // pays one seek per slot interval and never touches other tables'
    // keys; a small one is cheaper to filter on a single ordered pass
    // (16k seeks would dwarf its key count). The estimate is a
    // heuristic only -- both paths return the same rows.
    if keyspace_estimate(store) >= INTERVAL_WALK_MIN_KEYS {
        visible_versions_intervals(store, schema, read_ts, lo, hi)
    } else {
        visible_versions_walk(store, schema, read_ts, lo, hi)
    }
}

/// Past this many live keys, seeking each of the 16384 slot intervals
/// beats one ordered pass over the whole keyspace (the walk visits
/// other tables' and RESP keys too); below it the pass is cheaper.
pub(crate) const INTERVAL_WALK_MIN_KEYS: u64 = 65_536;

/// RocksDB's approximate live-key count (default MAX: an unavailable
/// property must not silently pick the isolation-losing path).
pub(crate) fn keyspace_estimate(store: &Store) -> u64 {
    crate::store::size(store)
}

/// Interval variant: one table's versions live in at most 16384
/// disjoint key intervals (`slot_table_prefix`), each seeked in turn --
/// other tables' keys are never touched. Inside an interval, versions
/// of one pk are adjacent, newest first, so the FIRST entry with
/// ts <= read_ts that is NOT a prepared (0x02) version is the visible
/// one (`locked` keeps it, older siblings are skipped); prepared
/// versions are skipped so an in-flight 2PC write cannot shadow older
/// commits. A pk never spans slots (crc16 partition), so flushing on
/// pk change is interval-safe. The per-interval runs are already
/// pk-sorted; one stable sort merges them into the promised global pk
/// order at k-way-merge cost.
pub(super) fn visible_versions_intervals(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let prefixes: Vec<Vec<u8>> = (lo..=hi)
        .map(|slot| row::slot_table_prefix(slot, schema.id))
        .collect();
    let mut runs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut cur_pk: Vec<u8> = Vec::new();
    let mut cur_raw: Vec<u8> = Vec::new();
    let mut locked = false;
    ops::for_each_prefix(store, &prefixes, &mut |key, val| {
        if let Some((_slot, table_id, pk, ts)) = row::parse_version_key(key) {
            if table_id == schema.id && ts <= read_ts && !row::is_prepared(val) {
                if locked && pk != cur_pk {
                    runs.push((std::mem::take(&mut cur_pk), std::mem::take(&mut cur_raw)));
                    locked = false;
                }
                if !locked {
                    cur_pk = pk.to_vec();
                    cur_raw = val.to_vec();
                    locked = true;
                }
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    if locked {
        runs.push((cur_pk, cur_raw));
    }
    runs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(runs
        .into_iter()
        // Tombstones stay invisible: the pk exists but has no live row.
        .filter(|(_, raw)| raw.first().copied().is_some_and(row::is_live_header))
        .collect())
}

/// Ordered-pass variant (the classic shape): one walk from the bottom
/// of the keyspace, keeping the newest visible version per pk. Cheaper
/// than 16k seeks whenever the store is small.
pub(super) fn visible_versions_walk(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut newest: BTreeMap<Vec<u8>, (u64, Vec<u8>)> = BTreeMap::new();
    ops::for_each_from(store, b"0/", false, &mut |key, val| {
        if let Some((slot, table_id, pk, ts)) = row::parse_version_key(key) {
            // Slot keys are decimal strings, so byte order is NOT slot
            // order ("1000/" < "999/"): the band stays a numeric filter
            // over the ordered walk.
            if lo <= slot
                && slot <= hi
                && table_id == schema.id
                && ts <= read_ts
                && !row::is_prepared(val)
            {
                newest.entry(pk).or_insert_with(|| (ts, val.to_vec()));
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    let mut out = Vec::with_capacity(newest.len());
    for (pk, (_ts, raw)) in newest {
        if raw.first().copied().is_some_and(row::is_live_header) {
            out.push((pk, raw));
        }
    }
    Ok(out)
}

/// Participant side of a remote `ScanBand`: resolve `table_id` in the
/// local (raft-replicated) catalog and hand back the raw visible
/// versions of that table's band. The catalog converges with the log,
/// so a table the coordinator can name is nameable here; an unknown id
/// (or any scan error) is deterministic and fails the caller's query.
pub fn band_rows(
    shared: &Shared,
    table_id: u32,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let schema = catalog::lookup_by_id_arc(shared, table_id)
        .ok_or_else(|| SqlError::new(ErrorCode::Unknown, format!("table id {table_id} unknown")))?;
    visible_versions_between(&shared.store, &schema, read_ts, lo, hi)
}

/// Fused MVCC band scan + predicate/projection pushdown (`21-1`): evaluates
/// `push_filter` and projects columns directly on borrowed store slices before
/// any payload `Vec<u8>` copy or `BTreeMap` allocation.
pub fn visible_versions_between_pushed(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
    projected_cols: Option<&[usize]>,
    push_filter: Option<&crate::sql::dist::pushdown::PushFilter>,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let Some(mut plan) =
        crate::sql::dist::pushdown::PushdownPlan::new(schema, projected_cols, push_filter)
    else {
        return visible_versions_between(store, schema, read_ts, lo, hi);
    };
    if schema.ordered_native || keyspace_estimate(store) >= INTERVAL_WALK_MIN_KEYS {
        let rows = visible_versions_between(store, schema, read_ts, lo, hi)?;
        return crate::sql::dist::pushdown::apply_pushdown(
            schema,
            rows,
            projected_cols,
            push_filter,
        );
    }
    let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut last_pk: Vec<u8> = Vec::new();
    let mut has_last = false;
    let mut scan_err: Option<SqlError> = None;
    ops::for_each_from(store, b"0/", false, &mut |key, val| {
        if let Some((slot, table_id, pk, ts)) = row::parse_version_key(key) {
            if lo <= slot
                && slot <= hi
                && table_id == schema.id
                && ts <= read_ts
                && !row::is_prepared(val)
            {
                if has_last && pk == last_pk {
                    return true;
                }
                last_pk.clear();
                last_pk.extend_from_slice(&pk);
                has_last = true;
                if val.first().copied().is_some_and(row::is_live_header) {
                    match plan.eval_borrowed(schema, val) {
                        Ok(Some(projected)) => out.push((pk, projected)),
                        Ok(None) => {}
                        Err(e) => {
                            scan_err = Some(e);
                            return false;
                        }
                    }
                }
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    if let Some(e) = scan_err {
        return Err(e);
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Participant side of a remote `ScanBand` with fused projection & predicate pushdown.
pub fn band_rows_pushed(
    shared: &Shared,
    table_id: u32,
    read_ts: u64,
    lo: u16,
    hi: u16,
    projected_cols: Option<&[usize]>,
    push_filter: Option<&crate::sql::dist::pushdown::PushFilter>,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let schema = catalog::lookup_by_id_arc(shared, table_id)
        .ok_or_else(|| SqlError::new(ErrorCode::Unknown, format!("table id {table_id} unknown")))?;
    visible_versions_between_pushed(
        &shared.store,
        &schema,
        read_ts,
        lo,
        hi,
        projected_cols,
        push_filter,
    )
}
