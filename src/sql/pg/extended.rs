//! PostgreSQL v3 Extended Query Protocol handlers (`Parse`, `Bind`, `Describe`,
//! `Execute`, `Close`) with bounded prepared-statement/portal tables and cursor
//! row-limit (`PortalSuspended`) support.

use std::io;

use tokio::io::AsyncWrite;

use crate::sql::exec::ExecOutcome;
use crate::sql::parse::ast::Statement;
use crate::sql::parse::ast_cache;
use crate::state::Shared;

use super::exec::{
    col_metas_to_pg, normalize_pg_stmt, run_bound_stmt, BoundPortal, PgConnState, PortalRows,
    PreparedStmt,
};
use super::params::{
    bind_pg_values, infer_describe_cols, result_fmt_for, rewrite_pg_sql, stmt_returns_rows,
};
use super::types::{command_tag, decode_pg_param, sql_error_to_sqlstate, OID_TEXT};
use super::wire::{
    flush_out_buf, push_command_complete, push_data_row, push_portal_suspended, read_cstr,
    write_bind_complete, write_close_complete, write_command_complete, write_no_data,
    write_param_description, write_parse_complete, write_row_description, PG_OUT_FLUSH_THRESHOLD,
};

const MAX_PREPARED: usize = 256;
const MAX_PORTALS: usize = 256;

/// Handle `Parse ('P')`: validate and cache a prepared statement template.
pub async fn handle_parse<W: AsyncWrite + Unpin>(
    shared: &Shared,
    state: &mut PgConnState,
    payload: &[u8],
    w: &mut W,
) -> Result<(), (&'static str, String)> {
    let (name, p1) = read_cstr(payload, 0).ok_or(("08P01", "malformed Parse name".into()))?;
    let (query, p2) = read_cstr(payload, p1).ok_or(("08P01", "malformed Parse query".into()))?;
    if !name.is_empty() && state.stmts.contains_key(name) {
        return Err((
            "42P05",
            format!("prepared statement \"{name}\" already exists"),
        ));
    }
    if !state.stmts.contains_key(name) && state.stmts.len() >= MAX_PREPARED {
        return Err(("53400", "prepared statement limit exceeded".into()));
    }
    let num_oids = read_nonneg_count(payload, p2, 4096, 4)?;
    let mut oids = Vec::with_capacity(num_oids);
    let mut pos = p2 + 2;
    for _ in 0..num_oids {
        oids.push(read_i32(payload, pos)?);
        pos += 4;
    }
    let normalized = normalize_pg_stmt(query);
    let rewritten = rewrite_pg_sql(normalized).map_err(|m| ("42601", m))?;
    let parsed_template =
        ast_cache::get_or_parse(crate::state::sql_ast_cache(shared), &rewritten.sql)
            .map_err(|e| (sql_error_to_sqlstate(&e), e.msg))?
            .stmt;
    let oids = super::param_infer::infer_pg_param_oids(shared, &parsed_template, &rewritten, &oids);
    state.stmts.insert(
        name.to_string(),
        PreparedStmt {
            fast_pk_plan: super::fast_wire::parse_fast_pk_template(normalized),
            rewritten,
            parsed_template,
            param_oids: oids,
        },
    );
    write_parse_complete(w).await.map_err(io_err)
}

/// Handle `Bind ('B')`: decode text/binary parameters and bind a portal.
pub async fn handle_bind<W: AsyncWrite + Unpin>(
    state: &mut PgConnState,
    payload: &[u8],
    w: &mut W,
) -> Result<(), (&'static str, String)> {
    let (portal, p1) = read_cstr(payload, 0).ok_or(("08P01", "malformed Bind portal".into()))?;
    let (stmt_name, p2) =
        read_cstr(payload, p1).ok_or(("08P01", "malformed Bind stmt name".into()))?;
    let stmt = state.stmts.get(stmt_name).cloned().ok_or_else(|| {
        (
            "26000",
            format!("prepared statement \"{stmt_name}\" does not exist"),
        )
    })?;
    if !state.portals.contains_key(portal) && state.portals.len() >= MAX_PORTALS {
        return Err(("53400", "portal limit exceeded".into()));
    }
    let (param_fmts, p3) = read_i16_vec(payload, p2)?;
    let num_params = read_nonneg_count(payload, p3, 4096, 4)?;
    let mut pos = p3 + 2;
    let mut decoded = Vec::with_capacity(num_params);
    for idx in 0..num_params {
        let len = read_i32(payload, pos)?;
        pos += 4;
        let raw = if len < 0 {
            None
        } else {
            let end = pos + len as usize;
            let slice = payload
                .get(pos..end)
                .ok_or(("08P01", "truncated Bind param".into()))?;
            pos = end;
            Some(slice)
        };
        let fmt = result_fmt_for(&param_fmts, idx);
        let oid = stmt.param_oids.get(idx).copied().unwrap_or(0);
        let val = decode_pg_param(raw, fmt, oid).map_err(|m| ("22P02", m))?;
        decoded.push(val);
    }
    let (result_fmts, _) = read_i16_vec(payload, pos)?;
    let bound_values = bind_pg_values(&stmt.rewritten, &decoded).map_err(|m| ("08P01", m))?;
    let fast_pk_val = if stmt.fast_pk_plan.is_some()
        && bound_values.len() == 1
        && result_fmts.iter().all(|&f| f == 0)
    {
        match bound_values.first() {
            Some(crate::sql::storage::schema::Value::Int(n)) => Some(*n),
            Some(crate::sql::storage::schema::Value::Str(s)) => s.parse::<i64>().ok(),
            _ => None,
        }
    } else {
        None
    };
    state.portals.insert(
        portal.to_string(),
        BoundPortal {
            stmt,
            bound_values,
            result_fmts,
            cached_rows: None,
            fast_pk_val,
        },
    );
    write_bind_complete(w).await.map_err(io_err)
}

/// Handle `Describe ('D')` for Statement (`'S'`) or Portal (`'P'`).
pub async fn handle_describe<W: AsyncWrite + Unpin>(
    shared: &Shared,
    state: &mut PgConnState,
    payload: &[u8],
    w: &mut W,
) -> Result<(), (&'static str, String)> {
    let kind = *payload.first().ok_or(("08P01", "empty Describe".into()))?;
    let (name, _) = read_cstr(payload, 1).ok_or(("08P01", "malformed Describe name".into()))?;
    match kind {
        b'S' => {
            let stmt = state.stmts.get(name).ok_or_else(|| {
                (
                    "26000",
                    format!("prepared statement \"{name}\" does not exist"),
                )
            })?;
            let oids: Vec<i32> = stmt
                .param_oids
                .iter()
                .map(|&o| if o == 0 { OID_TEXT } else { o })
                .collect();
            write_param_description(w, &oids).await.map_err(io_err)?;
            if stmt_returns_rows(&stmt.parsed_template) {
                let cols = infer_describe_cols(shared, &stmt.parsed_template, &[]);
                write_row_description(w, &cols).await.map_err(io_err)
            } else {
                write_no_data(w).await.map_err(io_err)
            }
        }
        b'P' => {
            let portal = state
                .portals
                .get(name)
                .cloned()
                .ok_or_else(|| ("34000", format!("portal \"{name}\" does not exist")))?;
            if !stmt_returns_rows(&portal.stmt.parsed_template) {
                return write_no_data(w).await.map_err(io_err);
            }
            if matches!(
                portal.stmt.parsed_template.as_ref(),
                Statement::Select(_) | Statement::SelectCompound(_)
            ) {
                let (stmt, out) =
                    run_bound_stmt(shared, state, &portal.stmt, &portal.bound_values).await?;
                if let ExecOutcome::Rows { columns, rows } = out {
                    let descs = col_metas_to_pg(&columns, &portal.result_fmts);
                    let tag = command_tag(&stmt, rows.len() as u64);
                    if let Some(p) = state.portals.get_mut(name) {
                        p.cached_rows = Some(PortalRows {
                            cols: columns,
                            rows,
                            cursor: 0,
                            tag,
                        });
                    }
                    return write_row_description(w, &descs).await.map_err(io_err);
                }
            }
            let cols =
                infer_describe_cols(shared, &portal.stmt.parsed_template, &portal.result_fmts);
            write_row_description(w, &cols).await.map_err(io_err)
        }
        _ => Err(("08P01", format!("invalid Describe target 0x{kind:02x}"))),
    }
}

/// Handle `Execute ('E')`: execute portal (or resume cached rows up to `max_rows`).
pub async fn handle_execute<W: AsyncWrite + Unpin>(
    shared: &Shared,
    state: &mut PgConnState,
    payload: &[u8],
    w: &mut W,
) -> Result<(), (&'static str, String)> {
    let (name, p1) = read_cstr(payload, 0).ok_or(("08P01", "malformed Execute portal".into()))?;
    let max_rows = read_i32(payload, p1)?;
    if state.cancel.take_cancelled() {
        if state.sql_sess.txn.is_some() {
            state.in_failed_txn = true;
        }
        return Err((
            super::cancel::SQLSTATE_QUERY_CANCELED,
            super::cancel::MSG_QUERY_CANCELED.into(),
        ));
    }
    if max_rows <= 0
        && !state.in_failed_txn
        && state.sql_sess.txn.is_none()
        && state.sql_sess.trigger_depth == 0
        && (state.sql_sess.db.is_empty() || state.sql_sess.db.eq_ignore_ascii_case("rdb"))
    {
        if let Some((tbl, col, pk_val)) = state.portals.get(name).and_then(|p| {
            if p.cached_rows.is_none() {
                p.fast_pk_val.and_then(|v| {
                    p.stmt.fast_pk_plan.as_ref().map(|(t, c)| (t.clone(), c.clone(), v))
                })
            } else {
                None
            }
        }) {
            if super::fast_wire::try_encode_pg_extended_pk(
                shared,
                &tbl,
                &col,
                pk_val,
                &mut state.pg_fast_wire,
                &mut state.out_buf,
            ) {
                state.sql_sess.last_row_count = -1;
                return flush_out_buf(w, &mut state.out_buf).await.map_err(io_err);
            }
        }
    }
    let portal = state
        .portals
        .get(name)
        .cloned()
        .ok_or_else(|| ("34000", format!("portal \"{name}\" does not exist")))?;
    let cached = if let Some(c) = portal.cached_rows {
        c
    } else {
        match run_bound_stmt(shared, state, &portal.stmt, &portal.bound_values).await? {
            (stmt, ExecOutcome::Rows { columns, rows }) => PortalRows {
                tag: command_tag(&stmt, rows.len() as u64),
                cols: columns,
                rows,
                cursor: 0,
            },
            (stmt, ExecOutcome::Affected(n)) => {
                return write_command_complete(w, &command_tag(&stmt, n))
                    .await
                    .map_err(io_err);
            }
            (stmt, ExecOutcome::Ok) => {
                return write_command_complete(w, &command_tag(&stmt, 0))
                    .await
                    .map_err(io_err);
            }
        }
    };
    let limit = if max_rows <= 0 {
        usize::MAX
    } else {
        max_rows as usize
    };
    let end = cached.rows.len().min(cached.cursor.saturating_add(limit));
    for row in &cached.rows[cached.cursor..end] {
        push_data_row(&mut state.out_buf, row, &portal.result_fmts);
        if state.out_buf.len() >= PG_OUT_FLUSH_THRESHOLD {
            flush_out_buf(w, &mut state.out_buf).await.map_err(io_err)?;
        }
    }
    if end < cached.rows.len() {
        if let Some(p) = state.portals.get_mut(name) {
            p.cached_rows = Some(PortalRows {
                cursor: end,
                ..cached
            });
        }
        push_portal_suspended(&mut state.out_buf);
    } else {
        if let Some(p) = state.portals.get_mut(name) {
            p.cached_rows = None;
        }
        push_command_complete(&mut state.out_buf, &cached.tag);
    }
    flush_out_buf(w, &mut state.out_buf).await.map_err(io_err)
}

/// Handle `Close ('C')` for Statement (`'S'`) or Portal (`'P'`).
pub async fn handle_close<W: AsyncWrite + Unpin>(
    state: &mut PgConnState,
    payload: &[u8],
    w: &mut W,
) -> Result<(), (&'static str, String)> {
    let kind = *payload.first().ok_or(("08P01", "empty Close".into()))?;
    let (name, _) = read_cstr(payload, 1).ok_or(("08P01", "malformed Close name".into()))?;
    match kind {
        b'S' => {
            state.stmts.remove(name);
        }
        b'P' => {
            state.portals.remove(name);
        }
        _ => return Err(("08P01", format!("invalid Close target 0x{kind:02x}"))),
    }
    write_close_complete(w).await.map_err(io_err)
}

fn read_i16(buf: &[u8], pos: usize) -> Result<i16, (&'static str, String)> {
    let slice = buf
        .get(pos..pos + 2)
        .ok_or(("08P01", "truncated i16 field".into()))?;
    Ok(i16::from_be_bytes([slice[0], slice[1]]))
}

fn read_i32(buf: &[u8], pos: usize) -> Result<i32, (&'static str, String)> {
    let slice = buf
        .get(pos..pos + 4)
        .ok_or(("08P01", "truncated i32 field".into()))?;
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub(crate) fn read_nonneg_count(
    buf: &[u8],
    pos: usize,
    max_cap: usize,
    elem_bytes: usize,
) -> Result<usize, (&'static str, String)> {
    let raw = read_i16(buf, pos)?;
    if raw < 0 {
        return Err(("08P01", format!("negative element count {raw} in PG frame")));
    }
    let count = raw as usize;
    let rem = buf.len().saturating_sub(pos + 2);
    if count > max_cap || count.saturating_mul(elem_bytes) > rem {
        return Err(("08P01", format!("out-of-bounds element count {count} in PG frame")));
    }
    Ok(count)
}

fn read_i16_vec(buf: &[u8], pos: usize) -> Result<(Vec<i16>, usize), (&'static str, String)> {
    let count = read_nonneg_count(buf, pos, 4096, 2)?;
    let mut cur = pos + 2;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(read_i16(buf, cur)?);
        cur += 2;
    }
    Ok((out, cur))
}

fn io_err(e: io::Error) -> (&'static str, String) {
    ("08006", e.to_string())
}
