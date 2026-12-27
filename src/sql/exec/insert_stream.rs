//! Single-pass zero-`String`-alloc streaming bulk INSERT for literal multi-row
//! `INSERT INTO tbl VALUES (...), (...), ...` (`17-5`, hardened `18-1`).
//!
//! Pre-validates all cell types & indexed-column key compatibility BEFORE
//! claiming monotone PK high-water marks or opening a commit horizon; enforces
//! `PRAGMA query_only`, updates `last_row_count` / `total_changes`, and routes
//! `sync_level >= 2` through `group_commit_elr`.

use std::sync::Arc;

use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::index::{self, IndexRef};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::latest;
use crate::sql::storage::schema::{SqlType, TableSchema};
use crate::sql::tx;
use crate::state::Shared;
use crate::store::batch::WriteBatch;
use crate::store::ops;

enum RawCell<'a> {
    Null,
    Int(i64),
    Bytes(&'a [u8]),
}

#[inline(always)]
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

#[inline]
fn match_kw(b: &[u8], i: usize, kw: &[u8]) -> Option<usize> {
    let end = i + kw.len();
    if end > b.len() || !b[i..end].eq_ignore_ascii_case(kw)
        || (end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_'))
    {
        return None;
    }
    Some(end)
}

fn parse_ident_ref(b: &[u8], i: usize) -> Option<(&str, usize)> {
    let i = skip_ws(b, i);
    if i >= b.len() { return None; }
    if b[i] == b'`' || b[i] == b'"' {
        let q = b[i];
        let start = i + 1;
        let mut p = start;
        while p < b.len() && b[p] != q {
            p += 1;
        }
        return (p < b.len() && p > start)
            .then(|| std::str::from_utf8(&b[start..p]).ok().map(|s| (s, p + 1)))
            .flatten();
    }
    if !(b[i].is_ascii_alphabetic() || b[i] == b'_') {
        return None;
    }
    let mut p = i + 1;
    while p < b.len() && (b[p].is_ascii_alphanumeric() || b[p] == b'_') {
        p += 1;
    }
    Some((std::str::from_utf8(&b[i..p]).ok()?, p))
}

#[inline]
fn parse_cell_ref<'a>(b: &'a [u8], i: usize) -> Option<(RawCell<'a>, usize)> {
    let i = skip_ws(b, i);
    if i >= b.len() { return None; }
    match b[i] {
        b'\'' => {
            let (start, mut p, mut hi) = (i + 1, i + 1, 0u8);
            while p < b.len() {
                let c = b[p];
                if c == b'\\' || c == 0 {
                    return None;
                }
                if c == b'\'' {
                    if p + 1 < b.len() && b[p + 1] == b'\'' {
                        return None;
                    }
                    let slice = &b[start..p];
                    if (hi & 0x80) != 0 && std::str::from_utf8(slice).is_err() {
                        return None;
                    }
                    return Some((RawCell::Bytes(slice), p + 1));
                }
                hi |= c;
                p += 1;
            }
            None
        }
        b'0'..=b'9' => {
            let (mut p, mut acc) = (i, 0u64);
            while p < b.len() && b[p].is_ascii_digit() {
                acc = acc.checked_mul(10)?.checked_add((b[p] - b'0') as u64)?;
                p += 1;
            }
            if p < b.len() && matches!(b[p], b'.' | b'e' | b'E') {
                return None;
            }
            Some((RawCell::Int(i64::try_from(acc).ok()?), p))
        }
        b'-' if i + 1 < b.len() && b[i + 1].is_ascii_digit() => {
            let (mut p, mut acc) = (i + 1, 0u64);
            while p < b.len() && b[p].is_ascii_digit() {
                acc = acc.checked_mul(10)?.checked_add((b[p] - b'0') as u64)?;
                p += 1;
            }
            if p < b.len() && matches!(b[p], b'.' | b'e' | b'E') {
                return None;
            }
            let v = if acc == (i64::MAX as u64) + 1 { i64::MIN } else { -i64::try_from(acc).ok()? };
            Some((RawCell::Int(v), p))
        }
        b'N' | b'n' => Some((RawCell::Null, match_kw(b, i, b"NULL")?)),
        _ => None,
    }
}

#[inline]
fn cell_matches_type(ty: SqlType, cell: &RawCell<'_>) -> bool {
    matches!(
        (ty, cell),
        (_, RawCell::Null)
            | (SqlType::Int | SqlType::Double | SqlType::Bool, RawCell::Int(_))
            | (SqlType::VarChar, RawCell::Bytes(_))
    )
}

#[inline]
fn encode_cell_payload(out: &mut Vec<u8>, ty: SqlType, cell: &RawCell<'_>) {
    match (ty, cell) {
        (SqlType::Int, RawCell::Int(n)) => out.extend_from_slice(&n.to_be_bytes()),
        (SqlType::VarChar, RawCell::Bytes(b)) => {
            out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            out.extend_from_slice(b);
        }
        (SqlType::Double, RawCell::Int(n)) => out.extend_from_slice(&(*n as f64).to_bits().to_be_bytes()),
        (SqlType::Bool, RawCell::Int(n)) => out.push(u8::from(*n != 0)),
        _ => unreachable!("pre-validated by cell_matches_type"),
    }
}

#[inline]
fn col_key_append_cell(cell: &RawCell<'_>, out: &mut Vec<u8>) {
    match cell {
        RawCell::Int(n) => {
            out.push(0x02);
            out.extend_from_slice(&((*n as u64) ^ (1u64 << 63)).to_be_bytes());
        }
        RawCell::Bytes(b) => {
            out.push(0x04);
            out.extend_from_slice(b);
            out.push(0x00);
        }
        RawCell::Null => unreachable!("NULL skipped before index key append"),
    }
}

/// Streaming single-pass zero-`String`-alloc bulk INSERT directly from SQL text (`17-5`/`18-1`).
pub async fn try_direct_bulk_insert_sql(
    shared: &Shared,
    sess: &mut SqlSession,
    sql: &str,
) -> SqlResult<Option<ExecOutcome>> {
    let b = sql.as_bytes();
    let i = match_kw(b, skip_ws(b, 0), b"INSERT");
    let Some(i) = i.and_then(|p| match_kw(b, skip_ws(b, p), b"INTO")) else {
        return Ok(None);
    };
    if sess.pragmas.query_only {
        return Err(SqlError::new(
            ErrorCode::Unknown,
            "attempt to write a readonly database (query_only)",
        ));
    }
    let Some((table_name, i)) = parse_ident_ref(b, i) else { return Ok(None); };
    let i = skip_ws(b, i);
    if i >= b.len() || b[i] == b'(' { return Ok(None); }
    let Some(mut i) = match_kw(b, i, b"VALUES") else { return Ok(None); };
    let Some(schema) = crate::sql::exec::txn_ddl::lookup_effective_arc(shared, None, table_name)? else { return Ok(None); };
    if !eligible_schema(&schema, shared, sess) || schema.indexes.len() > 8 {
        return Ok(None);
    }
    let mut sec_cols = [(0usize, [0u8; 4]); 8];
    let n_sec = schema.indexes.len();
    for (slot, ix) in sec_cols.iter_mut().zip(schema.indexes.iter()) {
        let cpos = index::column_pos(&schema, &IndexRef::of(ix)).map_err(SqlError::from)?;
        if !matches!(schema.columns[cpos].sql_type, SqlType::Int | SqlType::VarChar) {
            return Ok(None);
        }
        *slot = (cpos, (cpos as u32).to_be_bytes());
    }
    let (pk_i, ncols) = (schema.pk_indices()[0], schema.columns.len());
    let mut flat: Vec<RawCell<'_>> = Vec::with_capacity((b.len() / 24).max(4) * ncols);
    let mut pk_ids: Vec<i64> = Vec::with_capacity((b.len() / 24).max(4));
    let (mut nrows, mut first_id, mut prev_id) = (0usize, 0i64, 0i64);

    // Pre-validate every cell (type, NOT NULL, strict ascending PK) BEFORE mutating any HWM.
    loop {
        i = skip_ws(b, i);
        if i >= b.len() || b[i] != b'(' { return Ok(None); }
        i += 1;
        for (c, col) in schema.columns.iter().enumerate() {
            let Some((cell, next_i)) = parse_cell_ref(b, i) else { return Ok(None); };
            if (matches!(cell, RawCell::Null) && !col.nullable)
                || !cell_matches_type(col.sql_type, &cell)
            {
                return Ok(None);
            }
            if c == pk_i {
                let RawCell::Int(id) = cell else { return Ok(None); };
                if nrows == 0 {
                    first_id = id;
                    prev_id = id;
                } else if id > prev_id {
                    prev_id = id;
                } else {
                    return Ok(None);
                }
                pk_ids.push(id);
            }
            flat.push(cell);
            i = skip_ws(b, next_i);
            if c + 1 < ncols {
                if i >= b.len() || b[i] != b',' { return Ok(None); }
                i += 1;
            }
        }
        if i >= b.len() || b[i] != b')' { return Ok(None); }
        i = skip_ws(b, i + 1);
        nrows += 1;
        if i < b.len() && b[i] == b',' {
            i += 1;
            continue;
        }
        break;
    }
    if i < b.len() && b[i] == b';' {
        i = skip_ws(b, i + 1);
    }
    if i != b.len() || nrows < 2 || tx::latch::has_active_latches() {
        return Ok(None);
    }

    let sync_level = sess.pragmas.synchronous;
    let built = {
        let Some(_write_guard) =
            tx::commit_latch::try_acquire_barrier_write(shared.sql_ts.commit_latches())
        else {
            return Ok(None);
        };
        if !shared.sql_ts.try_claim_monotone_pk_range(schema.id, first_id, prev_id) {
            return Ok(None);
        }
        let (tid_be, bitmap_len, versioned) =
            (schema.id.to_be_bytes(), ncols.div_ceil(8), schema.base_column_count.is_some());
        let (mut arena, mut spans) = (Vec::with_capacity(nrows * 64), Vec::with_capacity(nrows));
        let (ts, mut horizon_guard) = shared.sql_ts.begin_commit(1, tx::pipeline_elr::session_read_ts(shared, sess));
        let (ts_be, inv_be) = (ts.start.to_be_bytes(), (!ts.start).to_be_bytes());
        for r_idx in 0..nrows {
            let cells = &flat[r_idx * ncols..(r_idx + 1) * ncols];
            let start = arena.len();
            arena.extend_from_slice(&ts_be);
            if versioned {
                arena.push(crate::sql::storage::row::HEADER_LIVE_VERSIONED);
                arena.extend_from_slice(&(ncols as u16).to_be_bytes());
            } else {
                arena.push(crate::sql::storage::row::HEADER_LIVE);
            }
            let bm_start = arena.len();
            arena.resize(bm_start + bitmap_len, 0u8);
            for (c, (col, cell)) in schema.columns.iter().zip(cells.iter()).enumerate() {
                if matches!(cell, RawCell::Null) {
                    arena[bm_start + c / 8] |= 1 << (c % 8);
                } else {
                    encode_cell_payload(&mut arena, col.sql_type, cell);
                }
            }
            spans.push((start, arena.len()));
        }
        let arena_bytes = bytes::Bytes::from(arena);
        let mut batch = WriteBatch::with_capacity(nrows * (2 + n_sec) + 2);
        for (&id, &(start, end)) in pk_ids.iter().zip(&spans) {
            let pk_be = ((id as u64) ^ (1u64 << 63)).to_be_bytes();
            let lkey = [
                latest::LATEST_ROW_TAG, tid_be[0], tid_be[1], tid_be[2], tid_be[3], 0x02,
                pk_be[0], pk_be[1], pk_be[2], pk_be[3], pk_be[4], pk_be[5], pk_be[6], pk_be[7],
            ];
            batch.put_bytes_owned(lkey.to_vec(), arena_bytes.slice(start..end));
        }
        for (&id, &(start, end)) in pk_ids.iter().zip(&spans) {
            let pk_be = ((id as u64) ^ (1u64 << 63)).to_be_bytes();
            let vkey = [
                crate::storage_port::keyspace::NAMESPACE_SQL_ROW,
                tid_be[0], tid_be[1], tid_be[2], tid_be[3], 0x02,
                pk_be[0], pk_be[1], pk_be[2], pk_be[3], pk_be[4], pk_be[5], pk_be[6], pk_be[7],
                inv_be[0], inv_be[1], inv_be[2], inv_be[3], inv_be[4], inv_be[5], inv_be[6], inv_be[7],
            ];
            batch.put_bytes_owned(vkey.to_vec(), arena_bytes.slice((start + 8)..end));
        }
        let mut order: Vec<usize> = Vec::with_capacity(nrows);
        for &(cpos, cpos_be) in &sec_cols[..n_sec] {
            order.clear();
            for r_idx in 0..nrows {
                if !matches!(flat[r_idx * ncols + cpos], RawCell::Null) {
                    order.push(r_idx);
                }
            }
            order.sort_unstable_by(|&a, &b| match (&flat[a * ncols + cpos], &flat[b * ncols + cpos]) {
                (RawCell::Int(x), RawCell::Int(y)) => x.cmp(y).then_with(|| a.cmp(&b)),
                (RawCell::Bytes(x), RawCell::Bytes(y)) => x.cmp(y).then_with(|| a.cmp(&b)),
                _ => a.cmp(&b),
            });
            for &r_idx in &order {
                let cell = &flat[r_idx * ncols + cpos];
                let pk_be = ((pk_ids[r_idx] as u64) ^ (1u64 << 63)).to_be_bytes();
                let extra = match cell { RawCell::Bytes(s) => s.len() + 2, _ => 9 };
                let mut ikey = Vec::with_capacity(19 + extra);
                ikey.extend_from_slice(&[
                    crate::storage_port::keyspace::NAMESPACE_SQL_IDX,
                    crate::sql::storage::codec::KIND_SQL_INDEX,
                    tid_be[0], tid_be[1], tid_be[2], tid_be[3],
                    cpos_be[0], cpos_be[1], cpos_be[2], cpos_be[3],
                ]);
                col_key_append_cell(cell, &mut ikey);
                ikey.push(0x02);
                ikey.extend_from_slice(&pk_be);
                batch.put_empty_owned(ikey);
            }
        }
        tx::floor::stamp_stripe(&mut batch, None, ts.end - 1);
        if sync_level < 2 {
            ops::batch_write_sql_direct(&shared.store, batch).map_err(SqlError::from)?;
            drop(_write_guard);
            let _ = horizon_guard.finish_now();
            None
        } else {
            #[cfg(feature = "backend-orkv")]
            let elr_staged = match &*shared.store {
                #[allow(irrefutable_let_patterns)]
                crate::store::Store::Orkv(orkv) if crate::store::orkv_store::supports_elr(orkv) => {
                    crate::store::orkv_store::stage_batch_elr(orkv, batch)
                        .map_err(SqlError::from)?
                        .map(Ok)
                }
                _ => Some(Err(batch)),
            };
            #[cfg(not(feature = "backend-orkv"))]
            let elr_staged: Option<Result<(), WriteBatch>> = Some(Err(batch));
            drop(_write_guard);
            Some((elr_staged, ts.start, ts.end - 1, horizon_guard))
        }
    };
    if let Some((elr_staged, start_ts, end_ts, horizon_guard)) = built {
        match elr_staged {
            #[cfg(feature = "backend-orkv")]
            Some(Ok(staged)) => {
                std::mem::forget(horizon_guard);
                if sess.defer_elr_sync {
                    tx::pipeline_elr::defer_staged_write(sess, staged, Some(start_ts), end_ts, 0);
                } else {
                    crate::sql::tx::group_commit_elr::wait_elr_durable_with_horizon(
                        Arc::clone(&shared.store), staged, Arc::clone(&shared.sql_ts), start_ts,
                    ).await.map_err(SqlError::from)?;
                    shared.sql_ts.await_visible(end_ts).await;
                }
            }
            Some(Err(batch)) => {
                let _ = (start_ts, end_ts);
                ops::batch_write_sql_async(Arc::clone(&shared.store), batch, sync_level)
                    .await
                    .map_err(SqlError::from)?;
                horizon_guard.finish_and_await_visible().await;
            }
            None => horizon_guard.finish_and_await_visible().await,
        }
        crate::sql::exec::select_htap::invalidate_table(&shared.store, schema.id);
    }
    sess.last_row_count = nrows as i64;
    sess.total_changes = sess.total_changes.saturating_add(nrows as i64);
    Ok(Some(ExecOutcome::Affected(nrows as u64)))
}

fn eligible_schema(schema: &TableSchema, shared: &Shared, sess: &SqlSession) -> bool {
    if !schema.ordered_native || schema.engine.is_columnar() || !schema.checks.is_empty()
        || !schema.foreign_keys.is_empty() || schema.auto_increment.is_some()
        || crate::sql::exec::trigger::has_triggers_for(
            shared, sess, &schema.name, crate::sql::storage::constraints_schema::TriggerEvent::Insert,
        )
    {
        return false;
    }
    let pk_idx = schema.pk_indices();
    pk_idx.len() == 1
        && schema.columns[pk_idx[0]].sql_type == SqlType::Int
        && schema.indexes.iter().all(|ix| {
            !ix.unique && ix.vector.is_none() && ix.predicate.is_none()
                && !ix.force_index_id_ns && ix.columns.len() <= 1
                && ix.columns.iter().all(|c| c.asc && c.expr_sql.is_none())
        })
        && !crate::sql::dist::routing(shared).is_some_and(|r| r.addrs.iter().any(|a| a != &r.host))
}
