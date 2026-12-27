//! `CHECK` constraints and index-accelerated O(log N) `FOREIGN KEY` enforcement
//! (`ON DELETE CASCADE / SET NULL / RESTRICT / NO ACTION` + `ON UPDATE`) (`03-4`).

use std::collections::{BTreeMap, HashSet, VecDeque};

use crate::sql::exec::constraints_io::{find_matching_child_rows, parent_key_exists};
use crate::sql::exec::expr::{eq_values, eval};
use crate::sql::exec::insert_common::check_not_null;
use crate::sql::exec::txn_ddl::{list_effective_tables, lookup_effective};
use crate::sql::exec::write::{pk_key_of, single_table_scope, RowWrite};
use crate::sql::exec::SqlSession;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{FkAction, TableSchema, Value};
use crate::state::Shared;

const MAX_FK_CASCADE_DEPTH: usize = 64;

/// Validate every `CHECK` constraint on `schema` against `row`.
/// SQL 3-valued rule: `NULL` passes CHECK; only explicit `false` / `0` rejects.
pub(crate) fn validate_checks(schema: &TableSchema, candidate: &[Value]) -> SqlResult<()> {
    if schema.checks.is_empty() {
        return Ok(());
    }
    let scope = single_table_scope(schema);
    for chk in &schema.checks {
        let probe_sql = format!("SELECT ({})", chk.expr_sql);
        let stmt = crate::sql::parse::parse_statement(&probe_sql)?;
        let crate::sql::parse::ast::Statement::Select(q) = stmt else {
            return Err(SqlError::parse(format!(
                "invalid CHECK expression '{}'",
                chk.expr_sql
            )));
        };
        let Some(crate::sql::parse::ast::SelectItem::Expr { expr, .. }) = q.items.first() else {
            return Err(SqlError::parse(format!(
                "empty CHECK expression '{}'",
                chk.expr_sql
            )));
        };
        let res = eval(expr, &scope, candidate)?;
        let failed = matches!(res, Value::Bool(false) | Value::Int(0));
        if failed {
            let label = chk.name.as_deref().unwrap_or(&chk.expr_sql);
            return Err(SqlError::new(
                ErrorCode::CheckConstraintViolated,
                format!("CHECK constraint failed: {label}"),
            ));
        }
    }
    Ok(())
}

/// Batch-validate every `CHECK` constraint across all `put` rows in `writes`
/// (`10-3` T12): builds `FromScope` ONCE and resolves CHECK ASTs ONCE via the
/// shared `AstCache` instead of reparsing per row.
pub(crate) fn validate_checks_batch(
    shared: &Shared,
    schema: &TableSchema,
    writes: &[RowWrite],
) -> SqlResult<()> {
    if schema.checks.is_empty() || writes.iter().all(|w| w.put.is_none()) {
        return Ok(());
    }
    let scope = single_table_scope(schema);
    let cache = crate::state::sql_ast_cache(shared);
    let mut parsed_checks = Vec::with_capacity(schema.checks.len());
    for chk in &schema.checks {
        let probe_sql = format!("SELECT ({})", chk.expr_sql);
        let cached = crate::sql::parse::ast_cache::get_or_parse(cache, &probe_sql)?;
        let crate::sql::parse::ast::Statement::Select(q) = cached.stmt.as_ref() else {
            return Err(SqlError::parse(format!(
                "invalid CHECK expression '{}'",
                chk.expr_sql
            )));
        };
        let Some(crate::sql::parse::ast::SelectItem::Expr { expr, .. }) = q.items.first() else {
            return Err(SqlError::parse(format!(
                "empty CHECK expression '{}'",
                chk.expr_sql
            )));
        };
        let label = chk.name.as_deref().unwrap_or(&chk.expr_sql);
        parsed_checks.push((label, expr.clone()));
    }
    for w in writes {
        let Some(candidate) = &w.put else { continue };
        for (label, expr) in &parsed_checks {
            let res = eval(expr, &scope, candidate)?;
            if matches!(res, Value::Bool(false) | Value::Int(0)) {
                return Err(SqlError::new(
                    ErrorCode::CheckConstraintViolated,
                    format!("CHECK constraint failed: {label}"),
                ));
            }
        }
    }
    Ok(())
}

/// Validate all `FOREIGN KEY` constraints on `schema` for every `put` row in `writes`
/// (`10-3` T12: deduplicates parent keys across multi-row batches and verifies
/// `ordered_native` parent PKs in batched `multi_get_physical` calls).
pub(crate) fn validate_fks_on_put(
    shared: &Shared,
    sess: &SqlSession,
    schema: &TableSchema,
    writes: &[RowWrite],
    read_ts: u64,
) -> SqlResult<()> {
    if !sess.pragmas.foreign_keys || schema.foreign_keys.is_empty() {
        return Ok(());
    }
    for fk in &schema.foreign_keys {
        let child_indices = col_indices(schema, &fk.columns)?;
        let parent =
            lookup_effective(shared, sess.txn.as_ref(), &fk.ref_table)?.ok_or_else(|| {
                SqlError::new(
                    ErrorCode::NoReferencedRow,
                    format!(
                        "FOREIGN KEY constraint failed: referenced table '{}' not found",
                        fk.ref_table
                    ),
                )
            })?;
        let parent_cols = if fk.ref_columns.is_empty() {
            parent.pk.clone()
        } else {
            fk.ref_columns.clone()
        };
        let parent_indices = col_indices(&parent, &parent_cols)?;
        let self_ref = parent.name.eq_ignore_ascii_case(&schema.name);
        let fk_err = || {
            SqlError::new(
                ErrorCode::NoReferencedRow,
                format!(
                    "Cannot add or update a child row: a foreign key constraint fails (`{}` REFERENCES `{}` ({}))",
                    schema.name,
                    parent.name,
                    parent_cols.join(", ")
                ),
            )
        };

        let in_batch_parents: Option<HashSet<Vec<u8>>> = if self_ref {
            let mut set = HashSet::with_capacity(writes.len());
            for w in writes {
                if let Some(put) = &w.put {
                    let pvals: Vec<Value> =
                        parent_indices.iter().map(|&i| put[i].clone()).collect();
                    if let Some(k) = encode_fk_dedup_key(&pvals) {
                        set.insert(k);
                    }
                }
            }
            Some(set)
        } else {
            None
        };

        let mut seen_keys: HashSet<Vec<u8>> = HashSet::new();
        let mut unique_tuples: Vec<Vec<Value>> = Vec::new();
        for w in writes {
            let Some(put) = &w.put else { continue };
            let vals: Vec<Value> = child_indices.iter().map(|&i| put[i].clone()).collect();
            if vals.iter().any(|v| matches!(v, Value::Null)) {
                continue; // SQL MATCH SIMPLE: any NULL bypasses FK check.
            }
            if let Some(k) = encode_fk_dedup_key(&vals) {
                if in_batch_parents.as_ref().is_some_and(|s| s.contains(&k)) {
                    continue;
                }
                if !seen_keys.insert(k) {
                    continue;
                }
            } else if self_ref && in_batch_has_parent(writes, &parent_indices, &vals)? {
                continue;
            }
            unique_tuples.push(vals);
        }
        if unique_tuples.is_empty() {
            continue;
        }

        let is_pk = parent_cols.len() == parent.pk.len()
            && parent_cols
                .iter()
                .zip(parent.pk.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b));
        if is_pk && parent.ordered_native {
            let mut probe_row = vec![Value::Null; parent.columns.len()];
            let mut disk_pks: Vec<Vec<u8>> = Vec::with_capacity(unique_tuples.len());
            for vals in &unique_tuples {
                for (&pi, v) in parent_indices.iter().zip(vals.iter()) {
                    probe_row[pi] = v.clone();
                }
                let pk = crate::sql::storage::row::pk_encode_row(&parent, &probe_row)
                    .map_err(SqlError::from)?;
                if let Some(txn) = sess.txn.as_ref() {
                    if let Some(w) = txn.writes.get(&(parent.id, pk.clone())) {
                        if matches!(w, crate::sql::tx::TxnWrite::Row(_)) {
                            continue;
                        }
                        return Err(fk_err());
                    }
                }
                disk_pks.push(pk);
            }
            for chunk in disk_pks.chunks(512) {
                let latest_keys: Vec<Vec<u8>> = chunk
                    .iter()
                    .map(|pk| crate::sql::storage::latest::latest_key(parent.id, pk))
                    .collect();
                let fetched = crate::store::multi_get_physical_published_bytes(&shared.store, &latest_keys)
                    .map_err(SqlError::from)?;
                for (pk, raw_opt) in chunk.iter().zip(fetched) {
                    if let Some(raw) = raw_opt {
                        if let Some((ts, ver)) = crate::sql::storage::latest::decode_shadow(&raw) {
                            if ts <= read_ts {
                                if ver.first().copied()
                                    == Some(crate::sql::storage::row::HEADER_TOMBSTONE)
                                {
                                    return Err(fk_err());
                                }
                                continue;
                            }
                        }
                    }
                    if crate::sql::index::visible_row_at_pk(&shared.store, &parent, pk, read_ts)
                        .map_err(SqlError::from)?
                        .is_none()
                    {
                        return Err(fk_err());
                    }
                }
            }
            continue;
        }

        for vals in &unique_tuples {
            if !parent_key_exists(
                shared,
                sess,
                &parent,
                &parent_cols,
                &parent_indices,
                vals,
                read_ts,
            )? {
                return Err(fk_err());
            }
        }
    }
    Ok(())
}

fn encode_fk_dedup_key(vals: &[Value]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(vals.len() * 12);
    for v in vals {
        let part = crate::sql::index::keys::col_key_of(v).ok()?;
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(&part);
    }
    Some(out)
}

/// Compute cascaded child-table writes (`ON DELETE CASCADE`, `ON DELETE SET NULL`,
/// `ON DELETE RESTRICT/NO ACTION`) across all child tables (including self-referential
/// FKs such as `symbols.parent_id -> symbols.id`) using O(log N) secondary indexes.
pub(crate) fn cascade_deletes(
    shared: &Shared,
    sess: &SqlSession,
    parent_schema: &TableSchema,
    writes: &[RowWrite],
    read_ts: u64,
) -> SqlResult<Vec<(TableSchema, Vec<RowWrite>)>> {
    if !sess.pragmas.foreign_keys {
        return Ok(Vec::new());
    }
    // Collect rows actually leaving `parent_schema` (pure deletes or PK-moving deletes).
    let mut initial_deleted: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
    for w in writes {
        let put_pk = match &w.put {
            Some(v) => Some(pk_key_of(parent_schema, v)?),
            None => None,
        };
        for (dpk, drow) in &w.deletes {
            if put_pk.as_ref() != Some(dpk) {
                initial_deleted.push((dpk.clone(), drow.clone()));
            }
        }
    }
    if initial_deleted.is_empty() {
        return Ok(Vec::new());
    }

    let all_tables = list_effective_tables(shared, sess.txn.as_ref());
    // Fast exit: check if ANY table in catalog references any table at all.
    if all_tables.iter().all(|t| t.foreign_keys.is_empty()) {
        return Ok(Vec::new());
    }

    let mut visited: HashSet<(u32, Vec<u8>)> = HashSet::new();
    for (pk, _) in &initial_deleted {
        visited.insert((parent_schema.id, pk.clone()));
    }

    type CascadeWave = (TableSchema, Vec<(Vec<u8>, Vec<Value>)>, usize);
    let mut queue: VecDeque<CascadeWave> = VecDeque::new();
    queue.push_back((parent_schema.clone(), initial_deleted, 0));

    let mut extra_schemas: BTreeMap<String, TableSchema> = BTreeMap::new();
    let mut extra_writes: BTreeMap<String, BTreeMap<Vec<u8>, RowWrite>> = BTreeMap::new();

    while let Some((cur_parent, deleted_rows, depth)) = queue.pop_front() {
        if depth > MAX_FK_CASCADE_DEPTH {
            return Err(SqlError::new(
                ErrorCode::RowIsReferenced,
                format!("FOREIGN KEY cascade depth exceeds limit ({MAX_FK_CASCADE_DEPTH})"),
            ));
        }
        // Find every (child_table, fk) referencing `cur_parent`.
        for child in &all_tables {
            for fk in &child.foreign_keys {
                if !fk.ref_table.eq_ignore_ascii_case(&cur_parent.name) {
                    continue;
                }
                let parent_cols = if fk.ref_columns.is_empty() {
                    cur_parent.pk.clone()
                } else {
                    fk.ref_columns.clone()
                };
                let parent_indices = col_indices(&cur_parent, &parent_cols)?;
                let child_indices = col_indices(child, &fk.columns)?;

                let parent_tuples: Vec<Vec<Value>> = deleted_rows
                    .iter()
                    .map(|(_, r)| parent_indices.iter().map(|&i| r[i].clone()).collect())
                    .collect();

                let child_hits = find_matching_child_rows(
                    shared,
                    sess.txn.as_ref(),
                    child,
                    &child_indices,
                    &parent_tuples,
                    read_ts,
                    Some(&visited),
                )?;
                let live_hits: Vec<(Vec<u8>, Vec<Value>)> = child_hits
                    .into_iter()
                    .filter(|(cpk, _)| !visited.contains(&(child.id, cpk.clone())))
                    .collect();
                if live_hits.is_empty() {
                    continue;
                }

                match fk.on_delete {
                    FkAction::Restrict | FkAction::NoAction => {
                        return Err(SqlError::new(
                            ErrorCode::RowIsReferenced,
                            format!(
                                "Cannot delete or update a parent row: a foreign key constraint fails (`{}` REFERENCES `{}`)",
                                child.name, cur_parent.name
                            ),
                        ));
                    }
                    FkAction::Cascade => {
                        let mut newly_deleted = Vec::with_capacity(live_hits.len());
                        let tbl_map = extra_writes.entry(child.name.clone()).or_default();
                        extra_schemas
                            .entry(child.name.clone())
                            .or_insert_with(|| child.clone());
                        for (cpk, crow) in live_hits {
                            if visited.insert((child.id, cpk.clone())) {
                                tbl_map.insert(
                                    cpk.clone(),
                                    RowWrite {
                                        deletes: vec![(cpk.clone(), crow.clone())],
                                        put: None,
                                    },
                                );
                                newly_deleted.push((cpk, crow));
                            }
                        }
                        if !newly_deleted.is_empty() {
                            queue.push_back((child.clone(), newly_deleted, depth + 1));
                        }
                    }
                    FkAction::SetNull | FkAction::SetDefault => {
                        let tbl_map = extra_writes.entry(child.name.clone()).or_default();
                        extra_schemas
                            .entry(child.name.clone())
                            .or_insert_with(|| child.clone());
                        for (cpk, crow) in live_hits {
                            // If another FK already queued a SET NULL on this child row, build on top of it.
                            let mut next_row = tbl_map
                                .get(&cpk)
                                .and_then(|w| w.put.clone())
                                .unwrap_or_else(|| crow.clone());
                            for &ci in &child_indices {
                                let replacement = if fk.on_delete == FkAction::SetDefault {
                                    crate::sql::storage::schema::eval_column_default(
                                        &child.columns[ci],
                                    )
                                    .unwrap_or(Value::Null)
                                } else {
                                    Value::Null
                                };
                                check_not_null(
                                    &replacement,
                                    &child.columns[ci].name,
                                    child.columns[ci].nullable,
                                )?;
                                next_row[ci] = replacement;
                            }
                            validate_checks(child, &next_row)?;
                            tbl_map.insert(
                                cpk.clone(),
                                RowWrite {
                                    deletes: vec![(cpk, crow)],
                                    put: Some(next_row),
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for (name, map) in extra_writes {
        if let Some(schema) = extra_schemas.remove(&name) {
            out.push((schema, map.into_values().collect()));
        }
    }
    Ok(out)
}

/// Validate `ON UPDATE RESTRICT/NO ACTION` when an UPDATE changes a parent key referenced by a child.
pub(crate) fn validate_parent_updates(
    shared: &Shared,
    sess: &SqlSession,
    parent_schema: &TableSchema,
    writes: &[RowWrite],
    read_ts: u64,
) -> SqlResult<()> {
    if !sess.pragmas.foreign_keys {
        return Ok(());
    }
    let all_tables = list_effective_tables(shared, sess.txn.as_ref());
    for child in &all_tables {
        for fk in &child.foreign_keys {
            if !fk.ref_table.eq_ignore_ascii_case(&parent_schema.name) {
                continue;
            }
            let parent_cols = if fk.ref_columns.is_empty() {
                parent_schema.pk.clone()
            } else {
                fk.ref_columns.clone()
            };
            let parent_indices = col_indices(parent_schema, &parent_cols)?;
            let mut changed_old_tuples = Vec::new();
            for w in writes {
                let (Some((_, old_row)), Some(new_row)) = (w.deletes.first(), w.put.as_ref())
                else {
                    continue;
                };
                let changed = parent_indices
                    .iter()
                    .any(|&i| !eq_values(&old_row[i], &new_row[i]).unwrap_or(false));
                if changed {
                    changed_old_tuples
                        .push(parent_indices.iter().map(|&i| old_row[i].clone()).collect());
                }
            }
            if changed_old_tuples.is_empty() {
                continue;
            }
            let child_indices = col_indices(child, &fk.columns)?;
            let hits = find_matching_child_rows(
                shared,
                sess.txn.as_ref(),
                child,
                &child_indices,
                &changed_old_tuples,
                read_ts,
                None,
            )?;
            if !hits.is_empty() {
                return Err(SqlError::new(
                    ErrorCode::RowIsReferenced,
                    format!(
                        "Cannot delete or update a parent row: a foreign key constraint fails (`{}` REFERENCES `{}`)",
                        child.name, parent_schema.name
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn col_indices(schema: &TableSchema, cols: &[String]) -> SqlResult<Vec<usize>> {
    cols.iter()
        .map(|c| {
            schema
                .column_index(c)
                .ok_or_else(|| SqlError::new(ErrorCode::BadField, format!("unknown column '{c}'")))
        })
        .collect()
}

fn in_batch_has_parent(
    writes: &[RowWrite],
    parent_indices: &[usize],
    vals: &[Value],
) -> SqlResult<bool> {
    for w in writes {
        let Some(put) = &w.put else { continue };
        let mut ok = true;
        for (&pi, v) in parent_indices.iter().zip(vals.iter()) {
            if !eq_values(&put[pi], v)? {
                ok = false;
                break;
            }
        }
        if ok {
            return Ok(true);
        }
    }
    Ok(false)
}
