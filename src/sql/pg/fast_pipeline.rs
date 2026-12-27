//! Zero-copy PostgreSQL v3 Extended pipeline batch fast path (`30-3`).
//!
//! Consumes consecutive complete `(Bind + Execute)` pairs (plus optional trailing
//! `Sync`) straight from the socket `BufReader` slice for eligible single-INT-PK
//! prepared queries, emitting `[BindComplete | DataRow? | CommandComplete]* [+ ReadyForQuery]`
//! directly into `state.out_buf` with ONE schema lookup, ONE snapshot frontier sync,
//! and ZERO per-op `Vec`/`String`/`HashMap` allocations. Any non-eligible frame
//! cleanly stops at its exact frame boundary so `dispatch_msg_slice` handles it
//! with 100% PostgreSQL v3 semantics (`skip_until_sync`, `I`/`T`/`E`, DML, binary).

use std::sync::Arc;

use crate::sql::storage::catalog;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::state::Shared;

use super::exec::{BoundPortal, PgConnState, PreparedStmt};
use super::fast_wire::{
    append_shadow_row, latest_int_key, parse_i64_tok, push_select_tag, schema_eligible,
};
use super::fast_wire_cache::try_append_pg_dense;
use super::types::{OID_INT2, OID_INT4, OID_INT8};
use super::wire::{push_bind_complete, push_ready_for_query, read_cstr};

#[inline]
fn read_i16_be(buf: &[u8], pos: usize) -> Option<i16> {
    let s = buf.get(pos..pos + 2)?;
    Some(i16::from_be_bytes([s[0], s[1]]))
}

#[inline]
fn read_i32_be(buf: &[u8], pos: usize) -> Option<i32> {
    let s = buf.get(pos..pos + 4)?;
    Some(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// Parse one fast-eligible `Bind ('B')` payload: 1 INT-compatible param, text results.
fn parse_fast_bind<'a>(
    state: &PgConnState,
    pay: &'a [u8],
) -> Option<(&'a str, Arc<PreparedStmt>, i64)> {
    let (portal, p1) = read_cstr(pay, 0)?;
    let (stmt_name, p2) = read_cstr(pay, p1)?;
    let stmt = state.stmts.get(stmt_name)?;
    stmt.fast_pk_plan.as_ref()?;
    let oid = stmt.param_oids.first().copied().unwrap_or(0);
    if !matches!(oid, 0 | OID_INT2 | OID_INT4 | OID_INT8) {
        return None;
    }
    let n_fmts = read_i16_be(pay, p2)?;
    let (param_fmt, p3) = match n_fmts {
        0 => (0i16, p2 + 2),
        1 => (read_i16_be(pay, p2 + 2)?, p2 + 4),
        _ => return None,
    };
    if read_i16_be(pay, p3)? != 1 {
        return None;
    }
    let plen = read_i32_be(pay, p3 + 2)?;
    if plen < 0 {
        return None;
    }
    let pstart = p3 + 6;
    let pend = pstart.checked_add(plen as usize)?;
    let pbytes = pay.get(pstart..pend)?;
    let pk_val = match param_fmt {
        0 => std::str::from_utf8(pbytes).ok().and_then(parse_i64_tok)?,
        1 if pbytes.len() == 8 => {
            i64::from_be_bytes(pbytes.try_into().ok()?)
        }
        1 if pbytes.len() == 4 => {
            i64::from(i32::from_be_bytes(pbytes.try_into().ok()?))
        }
        1 if pbytes.len() == 2 => {
            i64::from(i16::from_be_bytes(pbytes.try_into().ok()?))
        }
        _ => return None,
    };
    let n_res = read_i16_be(pay, pend)?;
    if n_res < 0 {
        return None;
    }
    let mut rpos = pend + 2;
    for _ in 0..n_res {
        if read_i16_be(pay, rpos)? != 0 {
            return None;
        }
        rpos += 2;
    }
    if rpos != pay.len() {
        return None;
    }
    Some((portal, Arc::clone(stmt), pk_val))
}

/// Parse one fast-eligible `Execute ('E')` payload matching `expected_portal` & `max_rows <= 0`.
fn matches_fast_execute(pay: &[u8], expected_portal: &str) -> bool {
    let Some((portal, p1)) = read_cstr(pay, 0) else { return false };
    if portal != expected_portal {
        return false;
    }
    matches!(read_i32_be(pay, p1), Some(max_rows) if max_rows <= 0)
}

/// Try to consume a prefix of `buf` consisting of fast-PK `(Bind + Execute)` pairs
/// (and an optional trailing `Sync ('S')`). Returns `Some((consumed_bytes, saw_sync))`.
pub fn try_consume_pg_extended_pipeline(
    shared: &Shared,
    state: &mut PgConnState,
    buf: &[u8],
) -> Option<(usize, bool)> {
    if buf.len() < 5
        || buf[0] != b'B'
        || state.in_failed_txn
        || state.skip_until_sync
        || state.cancel.is_cancelled()
        || state.sql_sess.txn.is_some()
        || state.sql_sess.trigger_depth != 0
        || !(state.sql_sess.db.is_empty() || state.sql_sess.db.eq_ignore_ascii_case("rdb"))
    {
        return None;
    }

    let mut pos = 0usize;
    let mut ops_done = 0usize;
    let mut read_ts: Option<u64> = None;
    let mut cached_tbl: Option<(String, String, Arc<TableSchema>)> = None;
    let mut last_portal: Option<(String, Arc<PreparedStmt>, i64)> = None;

    while pos + 5 <= buf.len() && buf[pos] == b'B' {
        let blen = u32::from_be_bytes([buf[pos + 1], buf[pos + 2], buf[pos + 3], buf[pos + 4]]) as usize;
        if blen < 4 || pos + 1 + blen > buf.len() {
            break;
        }
        let b_end = pos + 1 + blen;
        if b_end + 5 > buf.len() || buf[b_end] != b'E' {
            break;
        }
        let elen = u32::from_be_bytes([
            buf[b_end + 1],
            buf[b_end + 2],
            buf[b_end + 3],
            buf[b_end + 4],
        ]) as usize;
        if elen < 4 || b_end + 1 + elen > buf.len() {
            break;
        }
        let e_end = b_end + 1 + elen;

        let Some((portal, stmt, pk_val)) = parse_fast_bind(state, &buf[pos + 5..b_end]) else {
            break;
        };
        if !matches_fast_execute(&buf[b_end + 5..e_end], portal) {
            break;
        }
        let Some((tbl, col)) = stmt.fast_pk_plan.as_ref() else {
            break;
        };

        let schema = match cached_tbl.as_ref() {
            Some((ct, cc, sc)) if ct == tbl && cc == col => Arc::clone(sc),
            _ => {
                let Ok(Some(sc)) = catalog::lookup_arc(shared, tbl) else { break };
                if !schema_eligible(shared, &sc) || !sc.pk[0].eq_ignore_ascii_case(col) {
                    break;
                }
                let Some(pk_idx) = sc.column_index(&sc.pk[0]) else { break };
                if sc.columns[pk_idx].sql_type != SqlType::Int {
                    break;
                }
                cached_tbl = Some((tbl.clone(), col.clone(), Arc::clone(&sc)));
                sc
            }
        };

        let ts = *read_ts.get_or_insert_with(|| {
            shared.sql_ts.sync_cursor_frontier();
            shared.sql_ts.now()
        });

        let pair_start = state.out_buf.len();
        push_bind_complete(&mut state.out_buf);
        let ok = if let Some(cnt) = try_append_pg_dense(
            &shared.store,
            &schema,
            ts,
            pk_val,
            pk_val,
            &mut state.out_buf,
            &mut state.pg_fast_wire.dense_rows,
        ) {
            push_select_tag(&mut state.out_buf, cnt);
            true
        } else {
            let key = latest_int_key(schema.id, pk_val);
            match crate::store::get_physical_bytes(&shared.store, &key) {
                Ok(Some(raw)) => match append_shadow_row(&schema, &raw, ts, &mut state.out_buf) {
                    Ok(cnt) => {
                        push_select_tag(&mut state.out_buf, cnt);
                        true
                    }
                    Err(()) => false,
                },
                Ok(None) => {
                    push_select_tag(&mut state.out_buf, 0);
                    true
                }
                Err(_) => false,
            }
        };
        if !ok {
            state.out_buf.truncate(pair_start);
            break;
        }
        if !portal.is_empty() {
            last_portal = Some((portal.to_string(), stmt, pk_val));
        } else {
            last_portal = Some((String::new(), stmt, pk_val));
        }
        pos = e_end;
        ops_done += 1;
    }

    if ops_done == 0 {
        return None;
    }

    let mut saw_sync = false;
    if pos + 5 <= buf.len()
        && buf[pos] == b'S'
        && u32::from_be_bytes([buf[pos + 1], buf[pos + 2], buf[pos + 3], buf[pos + 4]]) == 4
    {
        pos += 5;
        state.skip_until_sync = false;
        push_ready_for_query(&mut state.out_buf, b'I');
        saw_sync = true;
    }

    if let Some((pname, stmt, pk_val)) = last_portal {
        if !pname.is_empty() || !saw_sync {
            state.portals.insert(
                pname,
                BoundPortal {
                    stmt,
                    bound_values: vec![Value::Int(pk_val)],
                    result_fmts: Vec::new(),
                    cached_rows: None,
                    fast_pk_val: Some(pk_val),
                },
            );
        }
    }
    state.sql_sess.last_row_count = -1;
    Some((pos, saw_sync))
}
