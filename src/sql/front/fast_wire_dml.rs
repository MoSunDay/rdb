//! Zero-copy MySQL `COM_QUERY` single-row PK `UPDATE` ELR fast path (`21-2`).

use std::sync::Arc;

use bytes::{BufMut, BytesMut};
use tokio::sync::oneshot;

use crate::sql::exec::select_htap;
use crate::sql::exec::trigger::has_triggers_for;
use crate::sql::exec::SqlSession;
use crate::sql::storage::catalog;
use crate::sql::storage::latest::{decode_shadow, put_version_and_shadow, LATEST_ROW_TAG};
use crate::sql::storage::row::{self, HEADER_LIVE, HEADER_LIVE_VERSIONED, HEADER_TOMBSTONE};
use crate::sql::storage::schema::{SqlType, TableSchema, TriggerEvent, Value};
use crate::sql::tx;
use crate::state::Shared;
use crate::store::WriteBatch;

pub(crate) enum FastDmlOutcome {
    PendingElr {
        rx: oneshot::Receiver<Result<usize, String>>,
        affected: u64,
    },
    ImmediateOk(u64),
}

enum SetOp {
    Add(i64),
    Assign(i64),
}

struct ParsedUpdate<'a> {
    tbl: &'a str,
    col: &'a str,
    op: SetOp,
    pk_col: &'a str,
    pk_val: i64,
}

fn is_ident(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

fn parse_i64(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 20 { return None; }
    let st = usize::from(b[0] == b'-');
    if st == b.len() || !b[st..].iter().all(u8::is_ascii_digit) { return None; }
    s.parse::<i64>().ok()
}

fn parse_simple_pk_update(sql: &str) -> Option<ParsedUpdate<'_>> {
    let t = sql.trim().trim_end_matches(';').trim();
    if t.contains(';') { return None; }
    let mut it = t.split_ascii_whitespace();
    if !it.next()?.eq_ignore_ascii_case("UPDATE") { return None; }
    let tbl = it.next()?;
    if !is_ident(tbl) || !it.next()?.eq_ignore_ascii_case("SET") { return None; }
    let col = it.next()?;
    if !is_ident(col) || it.next()? != "=" { return None; }
    let rhs1 = it.next()?;
    let next = it.next()?;
    let op = if next.eq_ignore_ascii_case("WHERE") {
        SetOp::Assign(parse_i64(rhs1)?)
    } else if rhs1.eq_ignore_ascii_case(col) && (next == "+" || next == "-") {
        let delta = parse_i64(it.next()?)?;
        if !it.next()?.eq_ignore_ascii_case("WHERE") { return None; }
        let signed = if next == "+" { delta } else { delta.checked_neg()? };
        SetOp::Add(signed)
    } else {
        return None;
    };
    let pk_col = it.next()?;
    if !is_ident(pk_col) || it.next()? != "=" { return None; }
    let pk_val = parse_i64(it.next()?)?;
    if it.next().is_some() { return None; }
    Some(ParsedUpdate { tbl, col, op, pk_col, pk_val })
}

#[inline]
fn pk_bytes_i64(id: i64) -> [u8; 9] {
    let mut out = [0u8; 9];
    out[0] = 0x02;
    let enc = (id as u64) ^ (1u64 << 63);
    out[1..9].copy_from_slice(&enc.to_be_bytes());
    out
}

#[inline]
fn latest_int_key(table_id: u32, pk_bytes: &[u8; 9]) -> [u8; 14] {
    let mut key = [0u8; 14];
    key[0] = LATEST_ROW_TAG;
    key[1..5].copy_from_slice(&table_id.to_be_bytes());
    key[5..14].copy_from_slice(pk_bytes);
    key
}

fn any_child_fk_refs(shared: &Shared, table_name: &str) -> bool {
    let guard = shared
        .raft
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (k, v) in &guard.kv {
        if !k.starts_with(crate::sql::storage::catalog::CATALOG_PREFIX) {
            continue;
        }
        if !v.contains("\"foreign_keys\":[{") {
            continue;
        }
        if let Ok(s) = serde_json::from_str::<TableSchema>(v) {
            if s.foreign_keys.iter().any(|fk| fk.ref_table.eq_ignore_ascii_case(table_name)) {
                return true;
            }
        }
    }
    false
}

fn patch_int_col_in_place(schema: &TableSchema, raw: &[u8], col_idx: usize, op: &SetOp) -> Option<Vec<u8>> {
    let (&header, rest) = raw.split_first()?;
    if header == HEADER_TOMBSTONE { return None; }
    let n = schema.columns.len();
    let (stored_n, payload_off) = match header {
        HEADER_LIVE => (schema.base_column_count.unwrap_or(n), 1usize),
        HEADER_LIVE_VERSIONED => {
            if rest.len() < 2 { return None; }
            (u16::from_be_bytes([rest[0], rest[1]]) as usize, 3usize)
        }
        _ => return None,
    };
    if stored_n != n { return None; }
    let bitmap_len = stored_n.div_ceil(8);
    if raw.len() < payload_off + bitmap_len { return None; }
    let bitmap = &raw[payload_off..payload_off + bitmap_len];
    if bitmap[col_idx / 8] & (1 << (col_idx % 8)) != 0 {
        let (hdr, mut vals) = row::decode_version(schema, raw).ok()?;
        if hdr != HEADER_LIVE { return None; }
        match op {
            SetOp::Add(_) => {}
            SetOp::Assign(v) => vals[col_idx] = Value::Int(*v),
        }
        return row::encode_row(schema, &vals).ok();
    }
    let mut off = payload_off + bitmap_len;
    for (i, col) in schema.columns.iter().enumerate() {
        if bitmap[i / 8] & (1 << (i % 8)) != 0 { continue; }
        if i == col_idx {
            if raw.len() < off + 8 { return None; }
            let cur = i64::from_be_bytes(raw[off..off + 8].try_into().ok()?);
            let next = match *op {
                SetOp::Add(delta) => cur.checked_add(delta)?,
                SetOp::Assign(v) => v,
            };
            let mut out = raw.to_vec();
            out[off..off + 8].copy_from_slice(&next.to_be_bytes());
            return Some(out);
        }
        match col.sql_type {
            SqlType::Bool => off += 1,
            SqlType::Int | SqlType::Double | SqlType::Date | SqlType::DateTime => off += 8,
            SqlType::Decimal { .. } => off += 16,
            SqlType::VarChar | SqlType::Blob | SqlType::Vector { .. } => {
                if raw.len() < off + 4 { return None; }
                let len = u32::from_be_bytes(raw[off..off + 4].try_into().ok()?) as usize;
                off = off.checked_add(4 + len)?;
            }
        }
    }
    None
}

pub(super) fn push_mysql_ok_packet(out: &mut BytesMut, affected: u64) {
    out.clear();
    let hdr = out.len();
    out.extend_from_slice(&[0u8; 4]);
    out.put_u8(0x00);
    if affected < 251 {
        out.put_u8(affected as u8);
    } else {
        out.put_u8(0xFC);
        out.put_u16_le(affected as u16);
    }
    out.put_u8(0x00);
    out.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);
    let payload_len = out.len() - hdr - 4;
    out[hdr] = (payload_len & 0xFF) as u8;
    out[hdr + 1] = ((payload_len >> 8) & 0xFF) as u8;
    out[hdr + 2] = ((payload_len >> 16) & 0xFF) as u8;
    out[hdr + 3] = 1;
}

pub(crate) fn try_stage_fast_update(
    shared: &Arc<Shared>,
    sess: &SqlSession,
    sql_bytes: &[u8],
) -> Option<FastDmlOutcome> {
    #[cfg(not(feature = "backend-orkv"))]
    {
        let _ = (shared, sess, sql_bytes);
        return None;
    }
    #[cfg(feature = "backend-orkv")]
    {
        if sess.pragmas.synchronous < 2 {
            return None;
        }
        let orkv = match &*shared.store {
            #[allow(irrefutable_let_patterns)]
            crate::store::Store::Orkv(s) if crate::store::orkv_store::supports_elr(s) => s,
            #[allow(unreachable_patterns)]
            _ => return None,
        };
        let sql = std::str::from_utf8(sql_bytes).ok()?;
        let parsed = parse_simple_pk_update(sql)?;
        let schema = catalog::lookup_arc(shared, parsed.tbl).ok()??;
        if !schema.ordered_native
            || schema.engine.is_columnar()
            || schema.pk.len() != 1
            || !schema.pk[0].eq_ignore_ascii_case(parsed.pk_col)
            || !schema.checks.is_empty()
            || !schema.foreign_keys.is_empty()
            || shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
            || crate::sql::dist::gather::gatherable_by_name(shared).is_some()
        {
            return None;
        }
        let pk_idx = schema.column_index(&schema.pk[0])?;
        if schema.columns[pk_idx].sql_type != SqlType::Int {
            return None;
        }
        let col_idx = schema.column_index(parsed.col)?;
        if col_idx == pk_idx || schema.columns[col_idx].sql_type != SqlType::Int {
            return None;
        }
        if schema.indexes.iter().any(|idx| {
            idx.column.eq_ignore_ascii_case(parsed.col)
                || idx.effective_columns().iter().any(|c| c.name.eq_ignore_ascii_case(parsed.col))
                || idx.predicate.is_some()
        }) {
            return None;
        }
        if has_triggers_for(shared, sess, &schema.name, TriggerEvent::Update) {
            return None;
        }
        if sess.pragmas.foreign_keys && any_child_fk_refs(shared, &schema.name) {
            return None;
        }

        let pk_bytes = pk_bytes_i64(parsed.pk_val);
        if tx::latch::check_write_conflict(0, &[(schema.id, pk_bytes.to_vec())]).is_err() {
            return None;
        }
        let stripe = tx::commit_latch::stripe_of(0x01, schema.id, &pk_bytes);
        let _stripe_guard =
            tx::commit_latch::try_acquire_single_stripe(shared.sql_ts.commit_latches(), stripe)?;

        shared.sql_ts.sync_cursor_frontier();
        let read_ts = shared.sql_ts.now();
        let lkey = latest_int_key(schema.id, &pk_bytes);
        let Some(buf) = crate::store::get_physical_bytes(&shared.store, &lkey).ok()? else {
            return Some(FastDmlOutcome::ImmediateOk(0));
        };
        let (row_ts, raw) = decode_shadow(&buf)?;
        if row_ts > read_ts || row::is_prepared(raw) {
            return None;
        }
        if raw.first().copied() == Some(HEADER_TOMBSTONE) {
            return Some(FastDmlOutcome::ImmediateOk(0));
        }
        let patched = patch_int_col_in_place(&schema, raw, col_idx, &parsed.op)?;

        shared.sql_ts.invalidate_monotone_pk(schema.id);
        let (ts, guard) = shared.sql_ts.begin_commit(1, read_ts);
        let mut batch = WriteBatch::default();
        let slot = row::row_slot(&schema, &pk_bytes);
        put_version_and_shadow(&mut batch, &schema, slot, &pk_bytes, ts.start, patched);
        tx::floor::stamp_stripe(&mut batch, Some(stripe), ts.end - 1);

        let staged = match crate::store::orkv_store::stage_batch_elr(orkv, batch) {
            Ok(Some(s)) => s,
            _ => {
                drop(guard);
                return None;
            }
        };
        select_htap::invalidate_table(&shared.store, schema.id);
        std::mem::forget(guard);
        let rx = tx::group_commit_elr::enqueue_elr_with_horizon(
            &shared.store,
            staged,
            Arc::clone(&shared.sql_ts),
            ts.start,
        );
        drop(_stripe_guard);
        Some(FastDmlOutcome::PendingElr { rx, affected: 1 })
    }
}
