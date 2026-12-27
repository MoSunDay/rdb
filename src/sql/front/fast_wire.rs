//! Zero-copy MySQL `COM_QUERY` wire fast path (`19-4`).
//!
//! Intercepts clean autocommit `SELECT * FROM <tbl> WHERE <pk> = <i64>` and
//! `SELECT * FROM <tbl> WHERE <pk> BETWEEN <lo> AND <hi>` packets inside
//! `SinglePacketReader` BEFORE `opensrv-mysql` allocates per-packet buffers or
//! `Vec<Value>` / `Value::Str`:
//! - Pre-encodes `[col_count | ColumnDef41[0..N] | EOF]` ONCE per `Arc<TableSchema>` (`Arc::ptr_eq`);
//! - Decodes raw ORkv `Bytes` row payloads straight into a reusable `BytesMut` MySQL wire buffer;
//! - Flushes the entire 1-row or 100-row resultset in ONE write syscall.
//!
//! All other commands (`COM_PREPARE`, `COM_EXECUTE`, DML, DDL, transactions, complex queries)
//! fall through untouched to `opensrv-mysql`.

use std::sync::Arc;

use bytes::{BufMut, BytesMut};
use opensrv_mysql::{ColumnFlags, ColumnType};

use crate::sql::front::conv::sql_type_to_mysql;
use crate::sql::storage::catalog;
use crate::sql::storage::latest::{decode_shadow, LATEST_ROW_TAG};
use crate::sql::storage::row::{HEADER_LIVE, HEADER_LIVE_VERSIONED, HEADER_TOMBSTONE};
use crate::sql::index::{composite, keys};
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::store::ops;
use crate::state::Shared;

const CLIENT_DEPRECATE_EOF: u32 = 0x0100_0000;
const MAX_FAST_RANGE_SPAN: i64 = 256;

/// Per-connection reusable buffers & pre-encoded column header cache (`0` allocs/query).
pub(super) struct FastWireState {
    cached_cols: Option<(Arc<TableSchema>, bool, u8, Vec<u8>)>,
    dense_rows: Option<Arc<super::fast_wire_cache::DenseWireRows>>,
    key_buf: Vec<u8>,
    pub(super) out_buf: BytesMut,
}

impl FastWireState {
    pub(super) fn new() -> Self {
        Self {
            cached_cols: None,
            dense_rows: None,
            key_buf: Vec::with_capacity(256 * 14),
            out_buf: BytesMut::with_capacity(8192),
        }
    }
}
#[inline]
fn latest_int_key(table_id: u32, id: i64) -> [u8; 14] {
    let mut key = [0u8; 14];
    key[0] = LATEST_ROW_TAG;
    key[1..5].copy_from_slice(&table_id.to_be_bytes());
    key[5] = 0x02;
    let enc = (id as u64) ^ (1u64 << 63);
    key[6..14].copy_from_slice(&enc.to_be_bytes());
    key
}
fn parse_i64_tok(s: &str) -> Option<i64> {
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
fn put_lenenc_int(out: &mut BytesMut, n: u64) {
    if n < 251 {
        out.put_u8(n as u8);
    } else if n < (1 << 16) {
        out.put_u8(0xFC);
        out.put_u16_le(n as u16);
    } else if n < (1 << 24) {
        out.put_u8(0xFD);
        let b = (n as u32).to_le_bytes();
        out.extend_from_slice(&b[..3]);
    } else {
        out.put_u8(0xFE);
        out.put_u64_le(n);
    }
}
#[inline]
fn put_lenenc_bytes(out: &mut BytesMut, data: &[u8]) {
    put_lenenc_int(out, data.len() as u64);
    out.extend_from_slice(data);
}
#[inline]
fn finish_packet(out: &mut BytesMut, hdr_pos: usize, seq: &mut u8) {
    let payload_len = out.len() - hdr_pos - 4;
    out[hdr_pos] = (payload_len & 0xFF) as u8;
    out[hdr_pos + 1] = ((payload_len >> 8) & 0xFF) as u8;
    out[hdr_pos + 2] = ((payload_len >> 16) & 0xFF) as u8;
    out[hdr_pos + 3] = *seq;
    *seq = seq.wrapping_add(1);
}
fn put_eof_packet(out: &mut BytesMut, seq: &mut u8, deprecate_eof: bool, is_final: bool) {
    let hdr = out.len();
    out.extend_from_slice(&[0u8; 4]);
    if deprecate_eof && is_final {
        // OK-as-EOF marker (0xFE, affected=0, last_id=0, status=2, warnings=0)
        out.extend_from_slice(&[0xFE, 0, 0, 2, 0, 0, 0]);
    } else {
        out.extend_from_slice(&[0xFE, 0, 0, 2, 0]);
    }
    finish_packet(out, hdr, seq);
}
fn build_col_defs_wire(schema: &TableSchema, deprecate_eof: bool) -> (Vec<u8>, u8) {
    let mut buf = BytesMut::with_capacity(64 + schema.columns.len() * 64);
    let mut seq = 1u8;
    // 1. Column count packet
    let hdr = buf.len();
    buf.extend_from_slice(&[0u8; 4]);
    put_lenenc_int(&mut buf, schema.columns.len() as u64);
    finish_packet(&mut buf, hdr, &mut seq);
    // 2. ColumnDefinition41 packets
    for c in &schema.columns {
        let mut flags = ColumnFlags::empty();
        if !c.nullable {
            flags |= ColumnFlags::NOT_NULL_FLAG;
        }
        if schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name)) {
            flags |= ColumnFlags::PRI_KEY_FLAG;
        }
        let coltype = sql_type_to_mysql(c.sql_type);
        let hdr = buf.len();
        buf.extend_from_slice(&[0u8; 4]);
        put_lenenc_bytes(&mut buf, b"def");
        put_lenenc_bytes(&mut buf, b"");
        put_lenenc_bytes(&mut buf, schema.name.as_bytes());
        put_lenenc_bytes(&mut buf, schema.name.as_bytes());
        put_lenenc_bytes(&mut buf, c.name.as_bytes());
        put_lenenc_bytes(&mut buf, c.name.as_bytes());
        buf.put_u8(0x0C); // fixed-length fields length
        buf.put_u16_le(if matches!(coltype, ColumnType::MYSQL_TYPE_BLOB) { 63 } else { 33 });
        buf.put_u32_le(1024); // max column display length
        buf.put_u8(coltype as u8);
        buf.put_u16_le(flags.bits());
        buf.put_u8(0); // decimals
        buf.put_u16_le(0); // filler
        finish_packet(&mut buf, hdr, &mut seq);
    }
    // 3. Intermediate EOF packet (only when CLIENT_DEPRECATE_EOF is NOT set)
    if !deprecate_eof {
        put_eof_packet(&mut buf, &mut seq, false, false);
    }
    (buf.to_vec(), seq)
}
#[inline]
fn put_i64_lenenc(out: &mut BytesMut, val: i64) {
    let mut tmp = [0u8; 24];
    let mut n = val.unsigned_abs();
    let mut pos = tmp.len();
    loop {
        pos -= 1;
        tmp[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if val < 0 {
        pos -= 1;
        tmp[pos] = b'-';
    }
    put_lenenc_bytes(out, &tmp[pos..]);
}

/// Decode ONE raw ORkv row version directly into a framed MySQL text-row packet.
/// Returns `Ok(true)` if a live row was appended, `Ok(false)` for tombstone, `Err(())` to fallback.
pub(super) fn encode_raw_row_payload(schema: &TableSchema, raw: &[u8], out: &mut BytesMut) -> Result<bool, ()> {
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
    for (i, col) in schema.columns.iter().enumerate() {
        if bitmap[i / 8] & (1 << (i % 8)) != 0 {
            out.put_u8(0xFB); // SQL NULL
            continue;
        }
        match col.sql_type {
            SqlType::Bool => {
                let (&b, r) = cur.split_first().ok_or(())?;
                put_lenenc_bytes(out, if b != 0 { b"1" } else { b"0" });
                cur = r;
            }
            SqlType::Int => {
                if cur.len() < 8 { return Err(()); }
                let v = i64::from_be_bytes(cur[..8].try_into().map_err(|_| ())?);
                put_i64_lenenc(out, v);
                cur = &cur[8..];
            }
            SqlType::Double => {
                if cur.len() < 8 { return Err(()); }
                let v = f64::from_bits(u64::from_be_bytes(cur[..8].try_into().map_err(|_| ())?));
                let mut s = [0u8; 32];
                let mut cur_w = std::io::Cursor::new(&mut s[..]);
                if std::io::Write::write_fmt(&mut cur_w, format_args!("{v}")).is_ok() {
                    let used = cur_w.position() as usize;
                    put_lenenc_bytes(out, &s[..used]);
                } else {
                    let fallback = v.to_string();
                    put_lenenc_bytes(out, fallback.as_bytes());
                }
                cur = &cur[8..];
            }
            SqlType::VarChar | SqlType::Blob => {
                if cur.len() < 4 { return Err(()); }
                let len = u32::from_be_bytes(cur[..4].try_into().map_err(|_| ())?) as usize;
                let end = 4usize.checked_add(len).ok_or(())?;
                if cur.len() < end { return Err(()); }
                put_lenenc_bytes(out, &cur[4..end]);
                cur = &cur[end..];
            }
            _ => return Err(()),
        }
    }
    Ok(true)
}
fn append_raw_row_packet(schema: &TableSchema, raw: &[u8], seq: &mut u8, out: &mut BytesMut) -> Result<bool, ()> {
    let hdr_pos = out.len();
    out.extend_from_slice(&[0u8; 4]);
    match encode_raw_row_payload(schema, raw, out) {
        Ok(true) if out.len() - hdr_pos - 4 < 0x00FF_FFFF => { finish_packet(out, hdr_pos, seq); Ok(true) }
        Ok(false) => { out.truncate(hdr_pos); Ok(false) }
        _ => { out.truncate(hdr_pos); Err(()) }
    }
}

/// Attempt to satisfy one `COM_QUERY` SQL string directly into `state.out_buf`.
/// Returns `true` when `state.out_buf` holds a complete wire reply ready to send.
pub(super) fn try_encode_fast_query(
    shared: &Shared,
    sql_bytes: &[u8],
    client_caps: u32,
    state: &mut FastWireState,
) -> bool {
    let Ok(sql_raw) = std::str::from_utf8(sql_bytes) else {
        return false;
    };
    let trimmed = sql_raw.trim().trim_end_matches(';').trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 24
        || !bytes[..6].eq_ignore_ascii_case(b"SELECT")
        || !bytes[6].is_ascii_whitespace()
    { return false; }
    let mut it = trimmed.split_ascii_whitespace();
    let _sel = match it.next() { Some(v) => v, None => return false };
    if it.next() != Some("*") { return false; }
    if !it.next().is_some_and(|w| w.eq_ignore_ascii_case("FROM")) { return false; }
    let Some(tbl_tok) = it.next() else { return false };
    if !is_plain_ident(tbl_tok) { return false; }
    if !it.next().is_some_and(|w| w.eq_ignore_ascii_case("WHERE")) { return false; }
    let Some(col_tok) = it.next() else { return false };
    if !is_plain_ident(col_tok) { return false; }
    let Some(op_tok) = it.next() else { return false };
    let Ok(Some(schema)) = catalog::lookup_arc(shared, tbl_tok) else {
        return false;
    };
    if !schema.ordered_native
        || schema.engine.is_columnar()
        || schema.pk.len() != 1
        || schema.columns.iter().any(|c| {
            c.name == "_rdb_rowid"
                || !matches!(
                    c.sql_type,
                    SqlType::Bool | SqlType::Int | SqlType::Double | SqlType::VarChar | SqlType::Blob
                )
        })
        || shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
        || crate::sql::dist::gather::gatherable_by_name(shared).is_some()
    {
        return false;
    }
    if !schema.pk[0].eq_ignore_ascii_case(col_tok) {
        return try_encode_fast_sec_idx(shared, &schema, col_tok, op_tok, it, client_caps, state);
    }
    let (lo, hi) = if op_tok == "=" {
        let Some(v) = it.next() else { return false };
        if it.next().is_some() { return false; }
        let Some(pk) = parse_i64_tok(v) else { return false };
        (pk, pk)
    } else if op_tok.eq_ignore_ascii_case("BETWEEN") {
        let (Some(lo_s), Some(and_k), Some(hi_s)) = (it.next(), it.next(), it.next()) else {
            return false;
        };
        if !and_k.eq_ignore_ascii_case("AND") || it.next().is_some() { return false; }
        let (Some(lo), Some(hi)) = (parse_i64_tok(lo_s), parse_i64_tok(hi_s)) else {
            return false;
        };
        (lo, hi)
    } else {
        return false;
    };
    if false
        || schema.columns.iter().any(|c| {
            c.name == "_rdb_rowid"
                || !matches!(
                    c.sql_type,
                    SqlType::Bool | SqlType::Int | SqlType::Double | SqlType::VarChar | SqlType::Blob
                )
        })
        || shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
        || crate::sql::dist::gather::gatherable_by_name(shared).is_some()
    { return false; }
    let Some(pk_idx) = schema.column_index(&schema.pk[0]) else {
        return false;
    };
    if schema.columns[pk_idx].sql_type != SqlType::Int { return false; }
    let deprecate_eof = (client_caps & CLIENT_DEPRECATE_EOF) != 0;
    let col_hit = state
        .cached_cols
        .as_ref()
        .is_some_and(|(s, dep, _, _)| Arc::ptr_eq(s, &schema) && *dep == deprecate_eof);
    if !col_hit {
        let (hdr_bytes, next_seq) = build_col_defs_wire(&schema, deprecate_eof);
        state.cached_cols = Some((Arc::clone(&schema), deprecate_eof, next_seq, hdr_bytes));
    }
    shared.sql_ts.sync_cursor_frontier();
    let read_ts = shared.sql_ts.now();
    state.out_buf.clear();
    let mut seq = {
        let Some((_, _, next_seq, hdr_bytes)) = state.cached_cols.as_ref() else {
            return false;
        };
        state.out_buf.extend_from_slice(hdr_bytes);
        *next_seq
    };
    if super::fast_wire_cache::try_append_cached_range(&shared.store, &schema, read_ts, lo, hi, &mut seq, &mut state.out_buf, &mut state.dense_rows) {
        put_eof_packet(&mut state.out_buf, &mut seq, deprecate_eof, true);
        return true;
    }
    if lo == hi {
        let key = latest_int_key(schema.id, lo);
        let Ok(Some(buf)) = crate::store::get_physical_bytes(&shared.store, &key) else {
            state.out_buf.clear();
            return false;
        };
        let Some((ts, raw)) = decode_shadow(&buf) else {
            state.out_buf.clear();
            return false;
        };
        if ts > read_ts || crate::sql::storage::row::is_prepared(raw) {
            state.out_buf.clear();
            return false;
        }
        if append_raw_row_packet(&schema, raw, &mut seq, &mut state.out_buf).is_err() {
            state.out_buf.clear();
            return false;
        }
    } else if hi >= lo {
        let Some(span) = hi.checked_sub(lo) else {
            state.out_buf.clear();
            return false;
        };
        if span > MAX_FAST_RANGE_SPAN {
            state.out_buf.clear();
            return false;
        }
        state.key_buf.clear();
        for id in lo..=hi {
            state.key_buf.extend_from_slice(&latest_int_key(schema.id, id));
        }
        let refs: Vec<&[u8]> = state.key_buf.as_chunks::<14>().0.iter().map(|k| k.as_slice()).collect();
        let Ok(fetched) = crate::store::multi_get_physical_slices(&shared.store, &refs) else {
            state.out_buf.clear();
            return false;
        };
        for maybe_buf in fetched {
            let Some(buf) = maybe_buf else { continue };
            let Some((ts, raw)) = decode_shadow(&buf) else {
                state.out_buf.clear();
                return false;
            };
            if ts > read_ts || crate::sql::storage::row::is_prepared(raw) {
                state.out_buf.clear();
                return false;
            }
            if append_raw_row_packet(&schema, raw, &mut seq, &mut state.out_buf).is_err() {
                state.out_buf.clear();
                return false;
            }
        }
    }
    put_eof_packet(&mut state.out_buf, &mut seq, deprecate_eof, true);
    true
}

fn try_encode_fast_sec_idx<'a>(
    shared: &Shared,
    schema: &Arc<TableSchema>,
    col_tok: &str,
    op_tok: &str,
    mut it: impl Iterator<Item = &'a str>,
    client_caps: u32,
    state: &mut FastWireState,
) -> bool {
    if op_tok != "=" { return false; }
    let (Some(val_tok), None) = (it.next(), it.next()) else { return false };
    let Some(cidx) = schema.column_index(col_tok) else { return false };
    let val = match schema.columns[cidx].sql_type {
        SqlType::Int => {
            let Some(n) = parse_i64_tok(val_tok) else { return false };
            Value::Int(n)
        }
        SqlType::VarChar => {
            if val_tok.len() < 2 || !val_tok.starts_with('\'') || !val_tok.ends_with('\'') {
                return false;
            }
            let inner = &val_tok[1..val_tok.len() - 1];
            if inner.contains('\'') || inner.contains('\\') { return false; }
            Value::Str(inner.to_string())
        }
        _ => return false,
    };
    let Some(idx_def) = schema.indexes.iter().find(|d| {
        d.vector.is_none()
            && d.predicate.is_none()
            && !d.unique
            && d.effective_columns().len() == 1
            && d.effective_columns()[0].expr_sql.is_none()
            && d.effective_columns()[0].name.eq_ignore_ascii_case(col_tok)
    }) else {
        return false;
    };
    let ns_id = composite::index_ns_id(schema, idx_def);
    if shared.sql_ts.is_index_dirty(&shared.store, schema.id, ns_id) {
        return false;
    }
    let Ok(ck) = keys::col_key_of(&val) else { return false };
    let idx_prefix = keys::secondary_key_for(schema, ns_id, &ck, b"");
    let Ok(entries) = ops::prefix_iter_collect(&shared.store, &idx_prefix, 256) else {
        return false;
    };
    if entries.len() >= 256 { return false; }

    let deprecate_eof = (client_caps & CLIENT_DEPRECATE_EOF) != 0;
    let col_hit = state
        .cached_cols
        .as_ref()
        .is_some_and(|(s, dep, _, _)| Arc::ptr_eq(s, schema) && *dep == deprecate_eof);
    if !col_hit {
        let (hdr_bytes, next_seq) = build_col_defs_wire(schema, deprecate_eof);
        state.cached_cols = Some((Arc::clone(schema), deprecate_eof, next_seq, hdr_bytes));
    }
    shared.sql_ts.sync_cursor_frontier();
    let read_ts = shared.sql_ts.now();
    state.out_buf.clear();
    let mut seq = {
        let Some((_, _, next_seq, hdr_bytes)) = state.cached_cols.as_ref() else {
            return false;
        };
        state.out_buf.extend_from_slice(hdr_bytes);
        *next_seq
    };
    for (ik, _) in entries {
        let Some(pk_slice) = ik.get(idx_prefix.len()..) else { state.out_buf.clear(); return false; };
        let mut lk = Vec::with_capacity(5 + pk_slice.len());
        lk.push(LATEST_ROW_TAG);
        lk.extend_from_slice(&schema.id.to_be_bytes());
        lk.extend_from_slice(pk_slice);
        let Ok(Some(buf)) = crate::store::get_physical_bytes(&shared.store, &lk) else { continue };
        let Some((ts, raw)) = decode_shadow(&buf) else { state.out_buf.clear(); return false; };
        if ts > read_ts || crate::sql::storage::row::is_prepared(raw) {
            state.out_buf.clear();
            return false;
        }
        if append_raw_row_packet(schema, raw, &mut seq, &mut state.out_buf).is_err() {
            state.out_buf.clear();
            return false;
        }
    }
    put_eof_packet(&mut state.out_buf, &mut seq, deprecate_eof, true);
    true
}
