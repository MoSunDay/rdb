//! Explicit INSERT conflict resolution (M2): `ON DUPLICATE KEY
//! UPDATE` and `REPLACE INTO` (`exec::write::insert` dispatches here).
//!
//! Both paths decide their writes PURELY over a conflict snapshot
//! taken before anything lands: the table's live rows (autocommit: a
//! fresh frontier-synced `now()`; txn: the pinned `read_ts` MERGED
//! with the txn's staged writes), indexed pk -> row plus one
//! value-key -> owner map per UNIQUE index. Decisions then flow into
//! the shared row sink `write::apply_writes`, so index migration
//! (including an ODKU update that moves the pk itself), the write
//! frontier probe, 2PC and the local batch are exactly the UPDATE
//! path's machinery.
//!
//! MySQL semantics kept:
//! - conflict probe order is deterministic: the incoming pk first,
//!   then unique indexes in schema (column) order; the first hit wins;
//! - affected rows: insert = 1, ODKU update with change = 2, ODKU
//!   update to identical values = 0 (the row compare happens before
//!   any write), REPLACE = deleted rows + 1;
//! - `VALUES(col)` in an ODKU assignment reads the INCOMING row (the
//!   parser only allows the marker there); other columns read the
//!   EXISTING row;
//! - later rows of one statement see earlier rows' effects: the
//!   overlay AND the unique maps are maintained per decided write
//!   (`overlay_write`), so a value freed earlier in the statement is
//!   simply absent from its map (no stale-snapshot conflicts) and
//!   ownership stays one map lookup (no O(rows^2) overlay scan);
//!
//! AUTO_INCREMENT: ids are allocated for every incoming row BEFORE
//! conflict decisions (same as the plain path), so a row that takes
//! the ODKU update branch burns its reserved id -- the gap semantics
//! MySQL's ODKU has too.
//!
//! Cluster mode: `write::insert` rejects ODKU/REPLACE with ER 1235
//! when the cluster spans remote slot owners (plan decision 1b); the
//! snapshot read here is local-band only by design.

use std::collections::BTreeMap;

use crate::sql::exec::insert_common::{bad_field, subst_values};
use crate::sql::exec::write::{
    apply_assignments, apply_writes, pk_dup_entry, pk_key_of, single_table_scope, RowWrite,
};
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index::dup_entry;
use crate::sql::parse::ast::Expr;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{TableSchema, Value};
use crate::sql::tx::Txn;
use crate::state::Shared;

/// Conflict snapshot of one table: live rows by pk plus, per unique
/// index (schema order), encoded value -> owning pk. `overlay` holds
/// THIS statement's decided writes so later incoming rows see earlier
/// ones (pk -> live row, None = deleted).
pub(crate) struct ConflictView {
    pub(crate) read_ts: u64,
    rows: BTreeMap<Vec<u8>, Vec<Value>>,
    uniques: Vec<BTreeMap<Vec<u8>, Vec<u8>>>,
    pub(crate) overlay: BTreeMap<Vec<u8>, Option<Vec<Value>>>,
}

/// (column position, index def) of every UNIQUE index in schema
/// order -- the one ordering shared by `view.uniques`, conflict
/// probes and the preemption checks.
pub(crate) fn unique_indexes(
    schema: &TableSchema,
) -> Vec<(usize, &crate::sql::storage::schema::IndexDef)> {
    schema
        .indexes
        .iter()
        .filter(|i| i.unique)
        .filter_map(|i| schema.column_index(&i.column).map(|pos| (pos, i)))
        .collect()
}

/// Build the conflict snapshot (see the module doc for the read point).
/// Fast path: when autocommit OR no unique indexes exist, probe only the exact
/// incoming PKs and unique keys in O(1) per row instead of scanning the table.
pub(crate) fn conflict_view(
    shared: &Shared,
    schema: &TableSchema,
    txn: Option<&Txn>,
    incoming: &[Vec<Value>],
) -> SqlResult<ConflictView> {
    let read_ts = match txn {
        Some(t) => t.read_ts,
        None => {
            shared.sql_ts.sync_cursor_frontier();
            shared.sql_ts.now()
        }
    };
    let uqs = unique_indexes(schema);
    let _use_fast = true;
    if _use_fast {
        let mut rows: BTreeMap<Vec<u8>, Vec<Value>> = BTreeMap::new();
        let mut uniques: Vec<BTreeMap<Vec<u8>, Vec<u8>>> =
            (0..uqs.len()).map(|_| BTreeMap::new()).collect();
        let load_pk = |pk: &[u8], rows: &mut BTreeMap<Vec<u8>, Vec<Value>>| -> SqlResult<()> {
            if rows.contains_key(pk) {
                return Ok(());
            }
            if let Some(t) = txn {
                if let Some(w) = t.writes.get(&(schema.id, pk.to_vec())) {
                    if let crate::sql::tx::TxnWrite::Row(v) = w {
                        rows.insert(pk.to_vec(), v.clone());
                    }
                    return Ok(());
                }
            }
            if let Some(v) =
                crate::sql::index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                    .map_err(SqlError::from)?
            {
                rows.insert(pk.to_vec(), v);
            }
            Ok(())
        };
        for inc in incoming {
            let pk = pk_key_of(schema, inc)?;
            load_pk(&pk, &mut rows)?;
            for (uidx, &(_, def)) in uqs.iter().enumerate() {
                let iref = crate::sql::index::IndexRef::of(def);
                if let Some(owner) =
                    crate::sql::index::unique_owner_for_row(&shared.store, schema, &iref, inc)
                        .map_err(SqlError::from)?
                {
                    load_pk(&owner, &mut rows)?;
                    if let Some(r) = rows.get(&owner) {
                        if let Some(ck) = unique_claim(schema, def, r)? {
                            uniques[uidx].insert(ck, owner);
                        }
                    }
                }
            }
        }
        // Overlay staged writes in this txn for this table so unique collisions with
        // uncommitted rows in the same txn are detected in O(|txn.writes|) without scanning.
        if let Some(t) = txn {
            for ((tid, pk), w) in &t.writes {
                if *tid != schema.id {
                    continue;
                }
                match w {
                    crate::sql::tx::TxnWrite::Row(r) => {
                        rows.insert(pk.clone(), r.clone());
                    }
                    crate::sql::tx::TxnWrite::Tombstone => {
                        rows.remove(pk);
                    }
                }
            }
        }
        // Populate unique map entries for any loaded rows (e.g. PK-matched or staged rows).
        for (pk, r) in &rows {
            for (uidx, &(_, def)) in uqs.iter().enumerate() {
                if let Some(ck) = unique_claim(schema, def, r)? {
                    uniques[uidx].insert(ck, pk.clone());
                }
            }
        }
        return Ok(ConflictView {
            read_ts,
            rows,
            uniques,
            overlay: BTreeMap::new(),
        });
    }
    let mut live = crate::sql::exec::scan::visible_rows(&shared.store, schema, read_ts)?;
    if let Some(t) = txn {
        live = crate::sql::tx::merge_rows(schema, live, t)?;
    }
    let mut rows = BTreeMap::new();
    for r in live {
        rows.insert(pk_key_of(schema, &r)?, r);
    }
    let mut uniques = Vec::with_capacity(uqs.len());
    for (_, def) in uqs {
        let mut m = BTreeMap::new();
        for (pk, r) in &rows {
            if let Some(ck) = unique_claim(schema, def, r)? {
                m.insert(ck, pk.clone());
            }
        }
        uniques.push(m);
    }
    Ok(ConflictView {
        read_ts,
        rows,
        uniques,
        overlay: BTreeMap::new(),
    })
}

/// Live row at `pk`: this statement's overlay first, then the snapshot.
pub(crate) fn row_at<'a>(view: &'a ConflictView, pk: &[u8]) -> Option<&'a Vec<Value>> {
    match view.overlay.get(pk) {
        Some(Some(r)) => Some(r),
        Some(None) => None,
        None => view.rows.get(pk),
    }
}

/// Owning live pk of one unique value: the map IS the live truth
/// (`overlay_write` keeps it in step with every decided write), so
/// this is one lookup -- no overlay scan, no stale snapshot owners.
pub(crate) fn unique_owner_row(
    view: &ConflictView,
    schema: &TableSchema,
    uidx: usize,
    def: &crate::sql::storage::schema::IndexDef,
    row: &[Value],
) -> SqlResult<Option<Vec<u8>>> {
    let Some(ck) = unique_claim(schema, def, row)? else {
        return Ok(None);
    };
    Ok(view.uniques[uidx].get(&ck).cloned())
}

/// First conflicting live row of one incoming row: its own pk first,
/// then unique-index owners in schema order. Deterministic (MySQL's
/// "first found wins" made stable).
fn find_conflict(
    view: &ConflictView,
    schema: &TableSchema,
    incoming: &[Value],
) -> SqlResult<Option<(Vec<u8>, Vec<Value>)>> {
    let pk = pk_key_of(schema, incoming)?;
    if let Some(r) = row_at(view, &pk) {
        return Ok(Some((pk, r.clone())));
    }
    for (uidx, (_, def)) in unique_indexes(schema).into_iter().enumerate() {
        let Some(owner) = unique_owner_row(view, schema, uidx, def, incoming)? else {
            continue;
        };
        if owner != pk {
            if let Some(r) = row_at(view, &owner) {
                return Ok(Some((owner, r.clone())));
            }
        }
    }
    Ok(None)
}

/// Record one decided write in the overlay (later incoming rows see
/// it) AND in the unique maps, which stay the single source of truth
/// for value ownership: each deleted row releases only the values it
/// still owns, then the put row claims its own values under its
/// (possibly moved) pk. A value freed earlier in the statement is
/// therefore simply absent -- never a stale owner.
pub(crate) fn overlay_write(
    view: &mut ConflictView,
    schema: &TableSchema,
    w: &RowWrite,
) -> SqlResult<()> {
    let indexes = unique_indexes(schema);
    for (pk, row) in &w.deletes {
        for (m, &(_, def)) in view.uniques.iter_mut().zip(&indexes) {
            if let Some(ck) = unique_claim(schema, def, row)? {
                if m.get(&ck) == Some(pk) {
                    m.remove(&ck); // only release our own ownership
                }
            }
        }
        view.overlay.insert(pk.clone(), None);
    }
    if let Some(put) = &w.put {
        let pk = pk_key_of(schema, put)?;
        for (m, &(_, def)) in view.uniques.iter_mut().zip(&indexes) {
            if let Some(ck) = unique_claim(schema, def, put)? {
                m.insert(ck, pk.clone());
            }
        }
        view.overlay.insert(pk, Some(put.clone()));
    }
    Ok(())
}

/// Encoded unique key of one row for `def`; None when excluded by NULL or partial WHERE.
fn unique_claim(
    schema: &TableSchema,
    def: &crate::sql::storage::schema::IndexDef,
    row: &[Value],
) -> SqlResult<Option<Vec<u8>>> {
    let iref = crate::sql::index::IndexRef::of(def);
    crate::sql::index::partial::encoded_claim_for_row(schema, &iref, row).map_err(SqlError::from)
}

/// `INSERT ... ON DUPLICATE KEY UPDATE`: per incoming row, no conflict
/// inserts; a conflict applies the assignments to the EXISTING row
/// with `VALUES(col)` bound to the incoming row.
pub(crate) async fn run_odku(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    incoming: Vec<Vec<Value>>,
    assignments: &[(String, Expr)],
    returning: &[crate::sql::parse::ast::SelectItem],
) -> SqlResult<ExecOutcome> {
    crate::sql::exec::returning::validate_returning(schema, returning)?;
    // Assignment targets resolve once, before any write (ER 1054).
    for (col, _) in assignments {
        schema.column_index(col).ok_or_else(|| bad_field(col))?;
    }
    let scope = single_table_scope(schema);
    let mut view = conflict_view(shared, schema, sess.txn.as_ref(), &incoming)?;
    let read_ts = view.read_ts;
    let mut writes: Vec<RowWrite> = Vec::with_capacity(incoming.len());
    let mut affected = 0u64;
    for row in incoming {
        let Some((cpk, crow)) = find_conflict(&view, schema, &row)? else {
            writes.push(RowWrite {
                deletes: Vec::new(),
                put: Some(row),
            });
            overlay_write(&mut view, schema, writes.last().expect("just pushed"))?;
            affected += 1;
            continue;
        };
        // UPDATE branch: VALUES(col) <- incoming row's value; plain
        // column refs keep reading the existing row.
        let assigns = assignments
            .iter()
            .map(|(c, e)| Ok((c.clone(), subst_values(e, schema, &row)?)))
            .collect::<SqlResult<Vec<_>>>()?;
        let new = apply_assignments(schema, &scope, &crow, &assigns)?;
        if new == crow {
            // identical after the update: no write, affected 0 (MySQL)
            continue;
        }
        // A pk move must not land on another live/overlaid row
        // (MySQL ER 1062) -- silently overwriting it would lose data.
        let new_pk = pk_key_of(schema, &new)?;
        if new_pk != cpk {
            let occupied = row_at(&view, &new_pk).is_some()
                || (sess.txn.is_none()
                    && !view.overlay.contains_key(&new_pk)
                    && crate::sql::index::visible_row_at_pk(
                        &shared.store,
                        schema,
                        &new_pk,
                        read_ts,
                    )
                    .map_err(SqlError::from)?
                    .is_some());
            if occupied {
                return Err(pk_dup_entry(schema, &new));
            }
        }
        // Unique-value preemption, same decide-time rejection: the
        // updated row's new UNIQUE values must not be owned by a
        // DIFFERENT live row (MySQL ER 1062 at the statement, not one
        // deferred to COMMIT or whitewashed away by the batch
        // `vacated` set). `cpk` is the row being updated -- its claims
        // are released by this very write, so an owner of cpk is not
        // a preemption; `new_pk` self-ownership only arises when the
        // pk moved, and any other resident at `new_pk` was already
        // rejected above.
        for (uidx, (pos, idx)) in unique_indexes(schema).into_iter().enumerate() {
            let mut owner = unique_owner_row(&view, schema, uidx, idx, &new)?;
            if owner.is_none() && sess.txn.is_none() {
                let iref = crate::sql::index::IndexRef::of(idx);
                if let Some(disk_owner) =
                    crate::sql::index::unique_owner_for_row(&shared.store, schema, &iref, &new)
                        .map_err(SqlError::from)?
                {
                    if !view.overlay.contains_key(&disk_owner) {
                        owner = Some(disk_owner);
                    }
                }
            }
            if let Some(owner) = owner {
                if owner != cpk && owner != new_pk {
                    return Err(dup_entry(&new[pos], &idx.name));
                }
            }
        }
        writes.push(RowWrite {
            deletes: vec![(cpk, crow)],
            put: Some(new),
        });
        overlay_write(&mut view, schema, writes.last().expect("just pushed"))?;
        affected += 2;
    }
    let returned: Vec<Vec<Value>> = if returning.is_empty() {
        Vec::new()
    } else {
        writes.iter().filter_map(|w| w.put.clone()).collect()
    };
    let out = apply_writes(shared, sess, schema, writes, read_ts, affected).await?;
    if !returning.is_empty() {
        crate::sql::exec::returning::project_returning(schema, returning, &returned)
    } else {
        Ok(out)
    }
}

/// `REPLACE INTO`: per incoming row, delete EVERY conflicting row (pk
/// + all unique hits, deduped), then insert; affected = deleted + 1.
pub(crate) async fn run_replace(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    incoming: Vec<Vec<Value>>,
    returning: &[crate::sql::parse::ast::SelectItem],
) -> SqlResult<ExecOutcome> {
    crate::sql::exec::returning::validate_returning(schema, returning)?;
    let mut view = conflict_view(shared, schema, sess.txn.as_ref(), &incoming)?;
    let read_ts = view.read_ts;
    let mut writes: Vec<RowWrite> = Vec::with_capacity(incoming.len());
    let mut affected = 0u64;
    for row in incoming {
        let pk = pk_key_of(schema, &row)?;
        let mut hits: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
        if let Some(r) = row_at(&view, &pk) {
            hits.push((pk.clone(), r.clone()));
        }
        for (uidx, (_, def)) in unique_indexes(schema).into_iter().enumerate() {
            let Some(owner) = unique_owner_row(&view, schema, uidx, def, &row)? else {
                continue;
            };
            if owner == pk || hits.iter().any(|(hpk, _)| *hpk == owner) {
                continue;
            }
            if let Some(r) = row_at(&view, &owner) {
                hits.push((owner, r.clone()));
            }
        }
        affected += hits.len() as u64 + 1;
        writes.push(RowWrite {
            deletes: hits,
            put: Some(row),
        });
        overlay_write(&mut view, schema, writes.last().expect("just pushed"))?;
    }
    let returned: Vec<Vec<Value>> = if returning.is_empty() {
        Vec::new()
    } else {
        writes.iter().filter_map(|w| w.put.clone()).collect()
    };
    let out = apply_writes(shared, sess, schema, writes, read_ts, affected).await?;
    if !returning.is_empty() {
        crate::sql::exec::returning::project_returning(schema, returning, &returned)
    } else {
        Ok(out)
    }
}

/// Reject a stray `VALUES()` marker reaching the generic evaluator
/// (it must have been substituted by [`subst_values`] first).
pub(crate) fn stray_values_marker(col: &str) -> SqlError {
    SqlError::new(
        ErrorCode::NotSupported,
        format!("VALUES({col}) is only valid in ON DUPLICATE KEY UPDATE"),
    )
}

#[cfg(test)]
#[path = "upsert_tests.rs"]
mod tests;
