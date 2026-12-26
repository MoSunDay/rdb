//! Row construction shared by every INSERT source (VALUES tuples,
//! INSERT ... SELECT, and the normalized INSERT ... SET form): expand
//! the given column list (or positional order), evaluate/coerce cell
//! values to the column types and enforce NOT NULL.
//!
//! Split out of `exec::write` (M2) so the plain, ODKU and REPLACE
//! paths all build rows through ONE function; the AUTO_INCREMENT slot
//! survives as NULL here -- its NOT NULL check defers to the allocator
//! (`exec::sequence`), which rewrites the slot right after.

use crate::sql::exec::expr::{coerce, eval, SingleTableScope};
use crate::sql::parse::ast::Expr;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{TableSchema, Value};

/// MySQL ER 1054: unknown column in a field list.
pub(crate) fn bad_field(col: &str) -> SqlError {
    SqlError::new(
        ErrorCode::BadField,
        format!("unknown column '{col}' in 'field list'"),
    )
}

/// Evaluate one INSERT VALUES tuple into plain cell values: column
/// references reject (no row context exists yet). Coercion and the
/// column-list expansion happen once, later, in [`build_row_values`]
/// (shared with the INSERT ... SELECT source).
pub(crate) fn eval_cells(schema: &TableSchema, exprs: &[Expr]) -> SqlResult<Vec<Value>> {
    for e in exprs {
        reject_col_refs(e)?;
    }
    let names: Vec<String> = schema.columns.iter().map(|c| c.name.clone()).collect();
    let scope = SingleTableScope { columns: &names };
    exprs.iter().map(|e| eval(e, &scope, &[])).collect()
}

/// Build one full-width row from already-evaluated cell values (the
/// INSERT ... SELECT source and the VALUES path converge here):
/// positional placement when no column list was given, else by name;
/// coerce to the column types; enforce NOT NULL except on the
/// AUTO_INCREMENT slot (`ai`), which may stay NULL for one statement
/// tick until the allocator rewrites it.
pub(crate) fn build_row_values(
    schema: &TableSchema,
    columns: &[String],
    cells: Vec<Value>,
    ai: Option<usize>,
) -> SqlResult<Vec<Value>> {
    let mut slots: Vec<Option<Value>> = vec![None; schema.columns.len()];
    if columns.is_empty() {
        let visible: Vec<usize> = schema
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name != "_rdb_rowid")
            .map(|(i, _)| i)
            .collect();
        if cells.len() != visible.len() {
            return Err(SqlError::new(
                ErrorCode::WrongValueCount,
                format!(
                    "row has {} values, table '{}' has {} columns",
                    cells.len(),
                    schema.name,
                    visible.len()
                ),
            ));
        }
        for (idx, v) in visible.into_iter().zip(cells) {
            slots[idx] = Some(v);
        }
    } else {
        if cells.len() != columns.len() {
            return Err(SqlError::new(
                ErrorCode::WrongValueCount,
                "column count doesn't match value count",
            ));
        }
        for (col, v) in columns.iter().zip(cells) {
            let idx = schema.column_index(col).ok_or_else(|| bad_field(col))?;
            if slots[idx].is_some() {
                return Err(SqlError::new(
                    ErrorCode::Parse,
                    format!("column '{col}' specified twice"),
                ));
            }
            slots[idx] = Some(v);
        }
    }
    let mut out = Vec::with_capacity(schema.columns.len());
    for (i, col) in schema.columns.iter().enumerate() {
        let raw = match slots[i].take() {
            Some(v) => v,
            None => crate::sql::storage::schema::eval_column_default(col).unwrap_or(Value::Null),
        };
        let v = coerce(raw, col.sql_type)?;
        if Some(i) != ai {
            check_not_null(&v, &col.name, col.nullable)?;
        }
        out.push(v);
    }
    Ok(out)
}

pub(crate) fn check_not_null(v: &Value, name: &str, nullable: bool) -> SqlResult<()> {
    if matches!(v, Value::Null) && !nullable {
        return Err(SqlError::new(
            ErrorCode::BadNull,
            format!("column '{name}' cannot be null"),
        ));
    }
    Ok(())
}

/// Column references are not allowed in VALUES (no row exists yet).
pub(crate) fn reject_col_refs(e: &Expr) -> SqlResult<()> {
    match e {
        Expr::Col { name, .. } => Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("column '{name}' is not allowed in VALUES"),
        )),
        Expr::Lit(_) | Expr::Placeholder | Expr::Agg { arg: None, .. } => Ok(()),
        // VALUES(col) markers only exist in ODKU assignments, which
        // never pass through here; keep the arm explicit anyway.
        Expr::InsertValues(col) => Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("VALUES({col}) is not allowed in this context"),
        )),
        Expr::Subquery(_)
        | Expr::InSubquery { .. }
        | Expr::Exists { .. }
        | Expr::Correlated { .. } => Err(SqlError::new(
            ErrorCode::NotSupported,
            "subqueries are not allowed in VALUES",
        )),
        Expr::Agg { arg: Some(a), .. } => reject_col_refs(a),
        Expr::Func { args, .. } => {
            for a in args {
                reject_col_refs(a)?;
            }
            Ok(())
        }
        Expr::BinaryOp { left, right, .. } => {
            reject_col_refs(left)?;
            reject_col_refs(right)
        }
        Expr::Not(x) | Expr::Neg(x) => reject_col_refs(x),
        Expr::IsNull { expr, .. } => reject_col_refs(expr),
        Expr::InList { expr, list, .. } => {
            reject_col_refs(expr)?;
            for i in list {
                reject_col_refs(i)?;
            }
            Ok(())
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            reject_col_refs(expr)?;
            reject_col_refs(low)?;
            reject_col_refs(high)
        }
        Expr::Like { expr, pattern, .. } => {
            reject_col_refs(expr)?;
            reject_col_refs(pattern)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                reject_col_refs(o)?;
            }
            for (c, t) in branches {
                reject_col_refs(c)?;
                reject_col_refs(t)?;
            }
            match else_expr {
                Some(e) => reject_col_refs(e),
                None => Ok(()),
            }
        }
        Expr::Cast { expr, .. } => reject_col_refs(expr),
        Expr::Regexp { expr, pattern, .. } => {
            reject_col_refs(expr)?;
            reject_col_refs(pattern)
        }
        Expr::IndexedPlaceholder(_) => Ok(()),
        Expr::InHashSet { expr, .. } => reject_col_refs(expr),
    }
}
/// Substitute `VALUES(col)` markers with the incoming row's value; the
/// result evaluates like any UPDATE assignment against the existing row.
pub(crate) fn subst_values(e: &Expr, schema: &TableSchema, incoming: &[Value]) -> SqlResult<Expr> {
    Ok(match e {
        Expr::InsertValues(col) => {
            let idx = schema.column_index(col).ok_or_else(|| bad_field(col))?;
            Expr::Lit(incoming[idx].clone())
        }
        Expr::Lit(v) => Expr::Lit(v.clone()),
        Expr::Col { table, name } => Expr::Col {
            table: table.clone(),
            name: name.clone(),
        },
        Expr::Placeholder
        | Expr::IndexedPlaceholder(_)
        | Expr::Subquery(_)
        | Expr::Agg { arg: None, .. } => e.clone(),
        Expr::InHashSet { expr, set, negated } => Expr::InHashSet {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            set: std::sync::Arc::clone(set),
            negated: *negated,
        },
        Expr::Exists { query, negated } => Expr::Exists {
            query: query.clone(),
            negated: *negated,
        },
        Expr::InSubquery {
            expr,
            query,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            query: query.clone(),
            negated: *negated,
        },
        // Bind-time node; never present on the upsert path.
        Expr::Correlated { .. } => e.clone(),
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(subst_values(left, schema, incoming)?),
            op: *op,
            right: Box::new(subst_values(right, schema, incoming)?),
        },
        Expr::Not(x) => Expr::Not(Box::new(subst_values(x, schema, incoming)?)),
        Expr::Neg(x) => Expr::Neg(Box::new(subst_values(x, schema, incoming)?)),
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            list: list
                .iter()
                .map(|x| subst_values(x, schema, incoming))
                .collect::<SqlResult<Vec<_>>>()?,
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            low: Box::new(subst_values(low, schema, incoming)?),
            high: Box::new(subst_values(high, schema, incoming)?),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Expr::Like {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            pattern: Box::new(subst_values(pattern, schema, incoming)?),
            negated: *negated,
        },
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => Expr::Case {
            operand: match operand.as_ref() {
                Some(x) => Some(Box::new(subst_values(x, schema, incoming)?)),
                None => None,
            },
            branches: branches
                .iter()
                .map(|(c, t)| {
                    Ok((
                        subst_values(c, schema, incoming)?,
                        subst_values(t, schema, incoming)?,
                    ))
                })
                .collect::<SqlResult<Vec<_>>>()?,
            else_expr: match else_expr.as_ref() {
                Some(x) => Some(Box::new(subst_values(x, schema, incoming)?)),
                None => None,
            },
        },
        Expr::Cast { expr, to } => Expr::Cast {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            to: *to,
        },
        Expr::Regexp {
            expr,
            pattern,
            negated,
        } => Expr::Regexp {
            expr: Box::new(subst_values(expr, schema, incoming)?),
            pattern: Box::new(subst_values(pattern, schema, incoming)?),
            negated: *negated,
        },
        Expr::Agg {
            func,
            arg,
            distinct,
            sep,
        } => Expr::Agg {
            func: *func,
            arg: match arg.as_ref() {
                Some(x) => Some(Box::new(subst_values(x, schema, incoming)?)),
                None => None,
            },
            distinct: *distinct,
            sep: sep.clone(),
        },
        Expr::Func { name, args } => Expr::Func {
            name: name.clone(),
            args: args
                .iter()
                .map(|x| subst_values(x, schema, incoming))
                .collect::<SqlResult<Vec<_>>>()?,
        },
    })
}

/// Detect SQLite `INTEGER PRIMARY KEY` (implicit rowid alias without explicit
/// `AUTO_INCREMENT`): allocates on `NULL`/omitted while preserving explicit `0`.
fn implicit_int_pk_index(schema: &TableSchema) -> Option<usize> {
    if schema.auto_increment.is_some() || schema.pk.len() != 1 {
        return None;
    }
    let idx = schema.column_index(&schema.pk[0])?;
    let col = &schema.columns[idx];
    (col.sql_type == crate::sql::storage::schema::SqlType::Int && col.default.is_none())
        .then_some(idx)
}

/// Build full-width rows and allocate AUTO_INCREMENT / SQLite rowid alias values.
pub(crate) async fn build_and_allocate(
    shared: &crate::state::Shared,
    sess: &mut crate::sql::exec::SqlSession,
    schema: &TableSchema,
    columns: &[String],
    cell_rows: Vec<Vec<Value>>,
) -> SqlResult<Vec<Vec<Value>>> {
    let explicit_ai = schema.auto_increment_index();
    let implicit_pk = if sess.strict_pk {
        implicit_int_pk_index(schema)
    } else {
        None
    };
    let ai = explicit_ai.or(implicit_pk);
    let zero_triggers_auto = explicit_ai.is_some();
    let all_visible = columns.is_empty() && schema.columns.iter().all(|c| c.name != "_rdb_rowid");
    let ncols = schema.columns.len();
    let mut full_rows = Vec::with_capacity(cell_rows.len());
    if all_visible {
        for mut cells in cell_rows {
            if cells.len() == ncols {
                for (i, col) in schema.columns.iter().enumerate() {
                    let exact = matches!(
                        (&cells[i], col.sql_type),
                        (Value::Int(_), crate::sql::storage::schema::SqlType::Int)
                            | (Value::Str(_), crate::sql::storage::schema::SqlType::VarChar)
                            | (Value::Double(_), crate::sql::storage::schema::SqlType::Double)
                            | (Value::Bool(_), crate::sql::storage::schema::SqlType::Bool)
                    );
                    if !exact {
                        let raw = std::mem::replace(&mut cells[i], Value::Null);
                        let v = coerce(raw, col.sql_type)?;
                        if Some(i) != ai {
                            check_not_null(&v, &col.name, col.nullable)?;
                        }
                        cells[i] = v;
                    }
                }
                full_rows.push(cells);
            } else {
                full_rows.push(build_row_values(schema, columns, cells, ai)?);
            }
        }
    } else {
        for cells in cell_rows {
            full_rows.push(build_row_values(schema, columns, cells, ai)?);
        }
    }
    if let Some(idx) = ai {
        let first_auto;
        let is_local_txn = sess.strict_pk
            && sess.txn.is_some()
            && shared.raft.read().unwrap().local_sink.is_some();
        if is_local_txn {
            let txn = sess.txn.as_mut().expect("checked");
            (full_rows, first_auto) = crate::sql::exec::sequence::allocate_in_txn(
                shared,
                txn,
                &schema.name,
                full_rows,
                idx,
                zero_triggers_auto,
            );
        } else if sess.strict_pk
            && sess.txn.is_none()
            && !zero_triggers_auto
            && full_rows
                .iter()
                .all(|r| matches!(r.get(idx), Some(Value::Int(i)) if *i > 0))
            && {
                let g = shared.raft.read().unwrap();
                g.apply_tx.is_none() && g.local_sink.is_some()
            }
        {
            // Explicit positive integer PKs on local strict_pk table: no auto-id
            // allocation needed; try_fast_autocommit_insert folds HWM atomically
            // into the same WriteBatch, or fallback updates it lazily on next auto-alloc.
            let max_id = full_rows
                .iter()
                .filter_map(|r| match r.get(idx) {
                    Some(Value::Int(i)) if *i > 0 => Some(*i),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            if max_id > 0 {
                let g = shared.raft.read().unwrap();
                let mut floors = g.sql_seq_floors.lock();
                let entry = floors.entry(schema.name.clone()).or_insert(0);
                if max_id + 1 > *entry {
                    *entry = max_id + 1;
                }
            }
            first_auto = None;
        } else {
            (full_rows, first_auto) = crate::sql::exec::sequence::allocate_with_zero_mode(
                shared,
                &schema.name,
                full_rows,
                idx,
                zero_triggers_auto,
            )
            .await?;
        }
        if let Some(first) = first_auto {
            sess.last_insert_id = first;
            crate::sql::exec::sequence::note_last_insert_id(first);
        }
    }
    Ok(full_rows)
}

/// Fast single-pass autocommit multi-row INSERT (`15-1`):
/// computes each PK once, checks strict_pk in one `multi_get_physical` batch,
/// reuses a single row-encoding buffer, and writes row versions + shadows +
/// non-unique secondary indexes directly into one `WriteBatch` without
/// intermediate `RowWrite`/`Sides`/`Transition`/`IndexOps` allocations.
pub(crate) async fn try_fast_autocommit_insert(
    shared: &crate::state::Shared,
    sess: &crate::sql::exec::SqlSession,
    schema: &TableSchema,
    full_rows: &[Vec<Value>],
    strict_pk: bool,
) -> SqlResult<Option<crate::sql::exec::ExecOutcome>> {
    use std::collections::HashSet;
    use std::sync::Arc;
    use crate::sql::exec::write::pk_key_of;
    use crate::sql::index::{self, keys, IndexRef};
    use crate::sql::storage::{latest, row, row_project};
    use crate::sql::tx;
    use crate::store::{self, ops, WriteBatch};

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
    let read_ts = shared.sql_ts.now();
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
                let _ = ops::batch_write_sql_async(
                    Arc::clone(&shared.store),
                    batch,
                    sess.pragmas.synchronous,
                )
                .await
                .map_err(SqlError::from)?;
                drop(_write_guard);
                horizon_guard.finish_and_await_visible().await;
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
                    store::multi_get_physical(&shared.store, &lkeys).map_err(SqlError::from)?;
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
    let _ = ops::batch_write_sql_async(Arc::clone(&shared.store), batch, sess.pragmas.synchronous)
        .await
        .map_err(SqlError::from)?;
    drop(_write_guard);
    horizon_guard.finish_and_await_visible().await;
    Ok(Some(crate::sql::exec::ExecOutcome::Affected(n)))
}
