//! Zero-copy PostgreSQL v3 wire fast path (`21-2`).
//!
//! Intercepts clean autocommit PGWire Simple Query (`'Q'`) and Extended Query
//! (`Parse`/`Bind`/`Execute`) single-table PK `=` / `BETWEEN` and secondary-index
//! equality queries directly from ORkv `latest` shadows or strong-consistent
//! `PgDenseWireRows`, writing `[RowDescription | DataRow* | CommandComplete |
//! ReadyForQuery]` in ONE syscall with zero `Vec<Value>` or `String` allocations.

use std::sync::Arc;

use bytes::{BufMut, BytesMut};

use super::exec::col_metas_to_pg;
use super::fast_wire_cache::{try_append_pg_dense, PgDenseWireRows};
use super::wire::{push_command_complete, push_row_description};
use crate::sql::exec::select_fast::col_metas_for_wire;
use crate::sql::index::{composite, keys};
use crate::sql::storage::catalog;
use crate::sql::storage::latest::{decode_shadow, LATEST_ROW_TAG};
use crate::sql::storage::row::{HEADER_LIVE, HEADER_LIVE_VERSIONED, HEADER_TOMBSTONE};
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::state::Shared;
use crate::store::ops;

const MAX_FAST_RANGE_SPAN: i64 = 256;

/// Per-connection reusable PG fast-wire buffers & pre-encoded `RowDescription` cache.
pub struct PgFastWireState {
    cached_desc: Option<(Arc<TableSchema>, Vec<u8>)>,
    pub(super) dense_rows: Option<Arc<PgDenseWireRows>>,
    key_buf: Vec<u8>,
}

impl Default for PgFastWireState {
    fn default() -> Self { Self::new() }
}

impl PgFastWireState {
    pub fn new() -> Self {
        Self { cached_desc: None, dense_rows: None, key_buf: Vec::with_capacity(256 * 14) }
    }
    pub fn clear_desc(&mut self) {
        self.cached_desc = None;
        self.dense_rows = None;
    }
}

#[inline]
pub(super) fn latest_int_key(table_id: u32, id: i64) -> [u8; 14] {
    let mut key = [0u8; 14];
    key[0] = LATEST_ROW_TAG;
    key[1..5].copy_from_slice(&table_id.to_be_bytes());
    key[5] = 0x02;
    let enc = (id as u64) ^ (1u64 << 63);
    key[6..14].copy_from_slice(&enc.to_be_bytes());
    key
}

pub(super) fn parse_i64_tok(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 20 { return None; }
    let start = usize::from(b[0] == b'-');
    if start == b.len() || !b[start..].iter().all(u8::is_ascii_digit) { return None; }
    s.parse::<i64>().ok()
}

fn is_plain_ident(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

#[inline]
fn put_pg_col_bytes(out: &mut BytesMut, data: &[u8]) {
    out.put_i32(data.len() as i32);
    out.extend_from_slice(data);
}

#[inline]
fn put_pg_i64(out: &mut BytesMut, val: i64) {
    let mut tmp = [0u8; 24];
    let mut n = val.unsigned_abs();
    let mut pos = tmp.len();
    loop {
        pos -= 1;
        tmp[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 { break; }
    }
    if val < 0 { pos -= 1; tmp[pos] = b'-'; }
    put_pg_col_bytes(out, &tmp[pos..]);
}

/// Encode ONE raw ORkv row version directly into a PGv3 `DataRow ('D')` frame.
pub(super) fn append_pg_raw_row(schema: &TableSchema, raw: &[u8], out: &mut BytesMut) -> Result<bool, ()> {
    let (&header, rest) = raw.split_first().ok_or(())?;
    if header == HEADER_TOMBSTONE { return Ok(false); }
    let n = schema.columns.len();
    let (stored_n, payload) = match header {
        HEADER_LIVE => (schema.base_column_count.unwrap_or(n), rest),
        HEADER_LIVE_VERSIONED => {
            if rest.len() < 2 { return Err(()); }
            (u16::from_be_bytes([rest[0], rest[1]]) as usize, &rest[2..])
        }
        _ => return Err(()),
    };
    if stored_n != n { return Err(()); }
    let bitmap_len = stored_n.div_ceil(8);
    if payload.len() < bitmap_len { return Err(()); }
    let (bitmap, mut cur) = payload.split_at(bitmap_len);

    let start = out.len();
    out.put_u8(b'D');
    out.put_i32(0);
    out.put_i16(n as i16);
    for (i, col) in schema.columns.iter().enumerate() {
        if bitmap[i / 8] & (1 << (i % 8)) != 0 { out.put_i32(-1); continue; }
        match col.sql_type {
            SqlType::Bool => {
                let (&b, r) = cur.split_first().ok_or(())?;
                put_pg_col_bytes(out, if b != 0 { b"t" } else { b"f" });
                cur = r;
            }
            SqlType::Int => {
                if cur.len() < 8 { return Err(()); }
                put_pg_i64(out, i64::from_be_bytes(cur[..8].try_into().map_err(|_| ())?));
                cur = &cur[8..];
            }
            SqlType::Double => {
                if cur.len() < 8 { return Err(()); }
                let s = f64::from_be_bytes(cur[..8].try_into().map_err(|_| ())?).to_string();
                put_pg_col_bytes(out, s.as_bytes());
                cur = &cur[8..];
            }
            SqlType::VarChar => {
                if cur.len() < 4 { return Err(()); }
                let len = u32::from_be_bytes(cur[..4].try_into().map_err(|_| ())?) as usize;
                if cur.len() < 4 + len { return Err(()); }
                put_pg_col_bytes(out, &cur[4..4 + len]);
                cur = &cur[4 + len..];
            }
            _ => { out.truncate(start); return Err(()); }
        }
    }
    let body_len = (out.len() - start - 1) as i32;
    out[start + 1..start + 5].copy_from_slice(&body_len.to_be_bytes());
    Ok(true)
}

pub(super) fn schema_eligible(shared: &Shared, schema: &TableSchema) -> bool {
    schema.ordered_native
        && !schema.engine.is_columnar()
        && schema.pk.len() == 1
        && !schema.columns.iter().any(|c| {
            c.name == "_rdb_rowid"
                || !matches!(c.sql_type, SqlType::Bool | SqlType::Int | SqlType::Double | SqlType::VarChar)
        })
        && !shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
        && crate::sql::dist::gather::gatherable_by_name(shared).is_none()
}

pub(super) fn push_select_tag(out: &mut BytesMut, count: u64) {
    let mut buf = [0u8; 32];
    buf[..7].copy_from_slice(b"SELECT ");
    let mut tmp = [0u8; 20];
    let mut n = count;
    let mut pos = tmp.len();
    loop {
        pos -= 1;
        tmp[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 { break; }
    }
    let dlen = tmp.len() - pos;
    buf[7..7 + dlen].copy_from_slice(&tmp[pos..]);
    push_command_complete(out, std::str::from_utf8(&buf[..7 + dlen]).unwrap_or("SELECT 0"));
}

fn ensure_desc_cached<'a>(state: &'a mut PgFastWireState, schema: &Arc<TableSchema>) -> &'a [u8] {
    if !state.cached_desc.as_ref().is_some_and(|(s, _)| Arc::ptr_eq(s, schema)) {
        let metas = col_metas_for_wire(schema, None);
        let descs = col_metas_to_pg(&metas, &[]);
        let mut encoded = BytesMut::with_capacity(64 + metas.len() * 32);
        push_row_description(&mut encoded, &descs);
        state.cached_desc = Some((Arc::clone(schema), encoded.to_vec()));
    }
    state.cached_desc.as_ref().map(|(_, b)| b.as_slice()).unwrap_or(&[])
}

pub(super) fn append_shadow_row(schema: &TableSchema, buf: &[u8], read_ts: u64, out: &mut BytesMut) -> Result<u64, ()> {
    let (ts, raw) = decode_shadow(buf).ok_or(())?;
    if ts > read_ts || crate::sql::storage::row::is_prepared(raw) { return Err(()); }
    append_pg_raw_row(schema, raw, out).map(u64::from)
}

/// Detect `SELECT * FROM <tbl> WHERE <pk> = $1` template for Extended Query fast path.
pub fn parse_fast_pk_template(sql: &str) -> Option<(String, String)> {
    let mut it = sql.trim().trim_end_matches(';').trim().split_ascii_whitespace();
    if !it.next()?.eq_ignore_ascii_case("SELECT") || it.next()? != "*" { return None; }
    if !it.next()?.eq_ignore_ascii_case("FROM") { return None; }
    let tbl = it.next()?;
    if !is_plain_ident(tbl) || !it.next()?.eq_ignore_ascii_case("WHERE") { return None; }
    let col = it.next()?;
    if !is_plain_ident(col) || it.next()? != "=" { return None; }
    let p = it.next()?;
    if (p != "$1" && p != "?") || it.next().is_some() { return None; }
    Some((tbl.to_string(), col.to_string()))
}

/// Zero-copy Extended Query `Execute` fast path for `SELECT * FROM <tbl> WHERE <pk> = $1`.
pub fn try_encode_pg_extended_pk(
    shared: &Shared,
    tbl: &str,
    col: &str,
    pk_val: i64,
    state: &mut PgFastWireState,
    out_buf: &mut BytesMut,
) -> bool {
    let Ok(Some(schema)) = catalog::lookup_arc(shared, tbl) else { return false };
    if !schema_eligible(shared, &schema) || !schema.pk[0].eq_ignore_ascii_case(col) { return false; }
    let Some(pk_idx) = schema.column_index(&schema.pk[0]) else { return false };
    if schema.columns[pk_idx].sql_type != SqlType::Int { return false; }
    shared.sql_ts.sync_cursor_frontier();
    let read_ts = shared.sql_ts.now();
    let start = out_buf.len();
    if let Some(cnt) = try_append_pg_dense(&shared.store, &schema, read_ts, pk_val, pk_val, out_buf, &mut state.dense_rows) {
        push_select_tag(out_buf, cnt);
        return true;
    }
    let key = latest_int_key(schema.id, pk_val);
    match crate::store::get_physical_bytes(&shared.store, &key) {
        Ok(Some(buf)) => match append_shadow_row(&schema, &buf, read_ts, out_buf) {
            Ok(cnt) => { push_select_tag(out_buf, cnt); true }
            Err(()) => { out_buf.truncate(start); false }
        },
        Ok(None) => { push_select_tag(out_buf, 0); true }
        Err(_) => { out_buf.truncate(start); false }
    }
}

/// Zero-copy PGv3 Simple Query (`'Q'`) fast path for PK `=`, PK `BETWEEN`, and
/// secondary-index equality (`SELECT * FROM <tbl> WHERE <col> = <lit>`).
pub fn try_encode_pg_simple_query(
    shared: &Shared,
    sql_bytes: &[u8],
    tx_status: u8,
    state: &mut PgFastWireState,
    out_buf: &mut BytesMut,
) -> bool {
    let slice = match sql_bytes.iter().position(|&b| b == 0) {
        Some(n) => &sql_bytes[..n],
        None => sql_bytes,
    };
    let Ok(raw_sql) = std::str::from_utf8(slice) else { return false };
    let t = raw_sql.trim().trim_end_matches(';').trim();
    if t.contains(';') { return false; }
    let mut it = t.split_ascii_whitespace();
    if !it.next().is_some_and(|w| w.eq_ignore_ascii_case("SELECT")) || it.next() != Some("*") { return false; }
    if !it.next().is_some_and(|w| w.eq_ignore_ascii_case("FROM")) { return false; }
    let Some(tbl_tok) = it.next() else { return false };
    if !is_plain_ident(tbl_tok) || !it.next().is_some_and(|w| w.eq_ignore_ascii_case("WHERE")) { return false; }
    let Some(col_tok) = it.next() else { return false };
    if !is_plain_ident(col_tok) { return false; }
    let Some(op_tok) = it.next() else { return false };

    let Ok(Some(schema)) = catalog::lookup_arc(shared, tbl_tok) else { return false };
    if !schema_eligible(shared, &schema) { return false; }
    if schema.pk[0].eq_ignore_ascii_case(col_tok) {
        return try_encode_pk_query(shared, &schema, op_tok, it, tx_status, state, out_buf);
    }
    try_encode_idx_query(shared, &schema, col_tok, op_tok, it, tx_status, state, out_buf)
}

fn try_encode_pk_query<'a>(
    shared: &Shared,
    schema: &Arc<TableSchema>,
    op_tok: &str,
    mut it: impl Iterator<Item = &'a str>,
    tx_status: u8,
    state: &mut PgFastWireState,
    out_buf: &mut BytesMut,
) -> bool {
    let Some(pk_idx) = schema.column_index(&schema.pk[0]) else { return false };
    if schema.columns[pk_idx].sql_type != SqlType::Int { return false; }
    let (lo, hi) = if op_tok == "=" {
        let (Some(v), None) = (it.next(), it.next()) else { return false };
        let Some(pk) = parse_i64_tok(v) else { return false };
        (pk, pk)
    } else if op_tok.eq_ignore_ascii_case("BETWEEN") {
        let (Some(lo_s), Some(and_k), Some(hi_s), None) = (it.next(), it.next(), it.next(), it.next()) else { return false };
        if !and_k.eq_ignore_ascii_case("AND") { return false; }
        let (Some(lo), Some(hi)) = (parse_i64_tok(lo_s), parse_i64_tok(hi_s)) else { return false };
        (lo, hi)
    } else {
        return false;
    };
    shared.sql_ts.sync_cursor_frontier();
    let read_ts = shared.sql_ts.now();
    out_buf.clear();
    out_buf.extend_from_slice(ensure_desc_cached(state, schema));
    if let Some(cnt) = try_append_pg_dense(&shared.store, schema, read_ts, lo, hi, out_buf, &mut state.dense_rows) {
        push_select_tag(out_buf, cnt);
        out_buf.extend_from_slice(&[b'Z', 0, 0, 0, 5, tx_status]);
        return true;
    }
    let mut rows = 0u64;
    if lo == hi {
        let key = latest_int_key(schema.id, lo);
        let Ok(Some(buf)) = crate::store::get_physical_bytes(&shared.store, &key) else { out_buf.clear(); return false; };
        match append_shadow_row(schema, &buf, read_ts, out_buf) {
            Ok(c) => rows = c,
            Err(()) => { out_buf.clear(); return false; }
        }
    } else if hi >= lo {
        let Some(span) = hi.checked_sub(lo).filter(|&s| s <= MAX_FAST_RANGE_SPAN) else { out_buf.clear(); return false; };
        let _ = span;
        state.key_buf.clear();
        for id in lo..=hi { state.key_buf.extend_from_slice(&latest_int_key(schema.id, id)); }
        let refs: Vec<&[u8]> = state.key_buf.as_chunks::<14>().0.iter().map(|k| k.as_slice()).collect();
        let Ok(fetched) = crate::store::multi_get_physical_slices(&shared.store, &refs) else { out_buf.clear(); return false; };
        for maybe_buf in fetched.into_iter().flatten() {
            match append_shadow_row(schema, &maybe_buf, read_ts, out_buf) {
                Ok(c) => rows += c,
                Err(()) => { out_buf.clear(); return false; }
            }
        }
    }
    push_select_tag(out_buf, rows);
    out_buf.extend_from_slice(&[b'Z', 0, 0, 0, 5, tx_status]);
    true
}

#[allow(clippy::too_many_arguments)]
fn try_encode_idx_query<'a>(
    shared: &Shared,
    schema: &Arc<TableSchema>,
    col_tok: &str,
    op_tok: &str,
    mut it: impl Iterator<Item = &'a str>,
    tx_status: u8,
    state: &mut PgFastWireState,
    out_buf: &mut BytesMut,
) -> bool {
    if op_tok != "=" { return false; }
    let (Some(val_tok), None) = (it.next(), it.next()) else { return false };
    let Some(cidx) = schema.column_index(col_tok) else { return false };
    let val = match schema.columns[cidx].sql_type {
        SqlType::Int => { let Some(n) = parse_i64_tok(val_tok) else { return false }; Value::Int(n) }
        SqlType::VarChar => {
            if val_tok.len() < 2 || !val_tok.starts_with('\'') || !val_tok.ends_with('\'') { return false; }
            let inner = &val_tok[1..val_tok.len() - 1];
            if inner.contains('\'') || inner.contains('\\') { return false; }
            Value::Str(inner.to_string())
        }
        _ => return false,
    };
    let Some(idx_def) = schema.indexes.iter().find(|d| {
        d.vector.is_none() && d.predicate.is_none() && !d.unique
            && d.effective_columns().len() == 1
            && d.effective_columns()[0].expr_sql.is_none()
            && d.effective_columns()[0].name.eq_ignore_ascii_case(col_tok)
    }) else { return false };
    let ns_id = composite::index_ns_id(schema, idx_def);
    if shared.sql_ts.is_index_dirty(&shared.store, schema.id, ns_id) { return false; }
    let Ok(ck) = keys::col_key_of(&val) else { return false };
    let idx_prefix = keys::secondary_key_for(schema, ns_id, &ck, b"");
    let Ok(entries) = ops::prefix_iter_collect(&shared.store, &idx_prefix, 256) else { return false };
    if entries.len() >= 256 { return false; }

    shared.sql_ts.sync_cursor_frontier();
    let read_ts = shared.sql_ts.now();
    out_buf.clear();
    out_buf.extend_from_slice(ensure_desc_cached(state, schema));
    let mut rows = 0u64;
    for (ik, _) in entries {
        let Some(pk_slice) = ik.get(idx_prefix.len()..) else { out_buf.clear(); return false; };
        let mut lk = Vec::with_capacity(5 + pk_slice.len());
        lk.push(LATEST_ROW_TAG);
        lk.extend_from_slice(&schema.id.to_be_bytes());
        lk.extend_from_slice(pk_slice);
        let Ok(Some(buf)) = crate::store::get_physical_bytes(&shared.store, &lk) else { continue };
        match append_shadow_row(schema, &buf, read_ts, out_buf) {
            Ok(c) => rows += c,
            Err(()) => { out_buf.clear(); return false; }
        }
    }
    push_select_tag(out_buf, rows);
    out_buf.extend_from_slice(&[b'Z', 0, 0, 0, 5, tx_status]);
    true
}
