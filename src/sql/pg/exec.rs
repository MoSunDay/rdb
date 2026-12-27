//! PostgreSQL v3 session state, `I`/`T`/`E` transaction state machine, RAII
//! MVCC disconnect cleanup guard, Simple Query (`Q`), and message dispatcher.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use bytes::BytesMut;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::sql::exec::{self, ColMeta, ExecOutcome, SessionInfo, SqlSession};
use crate::sql::hrana::params::split_sql_sequence;
use crate::sql::parse::ast::Statement;
use crate::sql::parse::{ast_cache, bind_placeholders, placeholder_count};
use crate::sql::exec::select_fast;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::sql::tx::{self, Oracle};
use crate::state::Shared;

use super::cancel::{
    push_pg_sleep_row, run_cancellable_sleep, try_parse_pg_sleep, PgCancelHandle,
    MSG_QUERY_CANCELED, SQLSTATE_QUERY_CANCELED,
};
use super::extended::{
    handle_bind_buffered, handle_close_buffered, handle_describe_buffered,
    handle_execute_buffered, handle_parse_buffered,
};
use super::params::{result_fmt_for, RewrittenPgSql};
use super::types::{command_tag, sql_error_to_sqlstate, sql_type_to_pg};
use super::wire::{
    flush_out_buf, maybe_flush_out_buf, push_command_complete, push_data_row, push_error,
    push_ready_for_query, push_row_description, read_cstr, write_empty_query, write_error,
    write_ready_for_query, ClientMsg, PgColDesc, PG_OUT_FLUSH_THRESHOLD,
};

/// Parsed prepared statement stored on one PG connection.
#[derive(Debug, Clone)]
pub struct PreparedStmt {
    pub rewritten: RewrittenPgSql,
    pub parsed_template: Arc<Statement>,
    pub param_oids: Vec<i32>,
    pub fast_pk_plan: Option<(String, String)>,
}

/// Cached rowset for a Describe-executed or cursor-suspended portal.
#[derive(Debug, Clone)]
pub struct PortalRows {
    pub cols: Vec<ColMeta>,
    pub rows: Vec<Vec<Value>>,
    pub cursor: usize,
    pub tag: String,
}

/// Bound portal ready for `Describe('P')` and `Execute('E')`.
#[derive(Debug, Clone)]
pub struct BoundPortal {
    pub stmt: Arc<PreparedStmt>,
    pub bound_values: Vec<Value>,
    pub result_fmts: Vec<i16>,
    pub cached_rows: Option<PortalRows>,
    pub fast_pk_val: Option<i64>,
}

/// Per-connection PGv3 execution state.
pub type FastWireDesc = Option<(Arc<TableSchema>, Option<Vec<usize>>, Vec<u8>)>;

pub struct PgConnState {
    pub sql_sess: SqlSession,
    pub in_failed_txn: bool,
    pub skip_until_sync: bool,
    pub stmts: HashMap<String, Arc<PreparedStmt>>,
    pub portals: HashMap<String, BoundPortal>,
    pub out_buf: BytesMut,
    /// Single-slot pre-encoded PG `RowDescription` wire cache (`15-5`).
    pub last_row_desc: Option<(Vec<ColMeta>, Vec<u8>)>,
    pub fast_wire_desc: FastWireDesc,
    pub pg_fast_wire: super::fast_wire::PgFastWireState,
    pub cancel: Arc<PgCancelHandle>,
}

/// RAII guard guaranteeing uncommitted MVCC snapshots and row latches are
/// rolled back whenever a PG connection closes, errors, or is cancelled.
pub struct PgSessionGuard<'a> {
    pub oracle: &'a Oracle,
    pub state: PgConnState,
}

impl Drop for PgSessionGuard<'_> {
    fn drop(&mut self) {
        tx::pipeline_elr::abort_deferred_horizons(self.oracle, &mut self.state.sql_sess);
        if let Some(txn) = self.state.sql_sess.txn.take() {
            tx::rollback(self.oracle, txn);
        }
    }
}

/// Construct a fresh [`PgConnState`] for an authenticated session.
pub fn new_conn_state(user: &str, peer_host: &str, conn_id: i64) -> PgConnState {
    PgConnState {
        sql_sess: SqlSession {
            info: SessionInfo {
                user: format!("{user}@{peer_host}"),
                connection_id: conn_id,
            },
            ..Default::default()
        },
        in_failed_txn: false,
        skip_until_sync: false,
        stmts: HashMap::new(),
        portals: HashMap::new(),
        out_buf: BytesMut::with_capacity(8192),
        last_row_desc: None,
        fast_wire_desc: None,
        pg_fast_wire: super::fast_wire::PgFastWireState::new(),
        cancel: Arc::new(PgCancelHandle::new()),
    }
}

/// ReadyForQuery transaction status byte: `'I'` idle, `'T'` in txn, `'E'` failed txn.
pub fn tx_status(state: &PgConnState) -> u8 {
    if state.in_failed_txn {
        b'E'
    } else if state.sql_sess.txn.is_some() {
        b'T'
    } else {
        b'I'
    }
}

/// Dispatch one PGv3 frontend message; returns `Ok(false)` on `Terminate ('X')`.
pub async fn dispatch_msg<W: AsyncWrite + Unpin>(
    shared: &Shared,
    state: &mut PgConnState,
    msg: ClientMsg,
    w: &mut W,
) -> io::Result<bool> {
    dispatch_msg_slice(shared, state, msg.tag, &msg.payload, w).await
}

/// Zero-copy borrowed-slice dispatcher for PGv3 frontend messages (`21-2`).
pub async fn dispatch_msg_slice<W: AsyncWrite + Unpin>(
    shared: &Shared,
    state: &mut PgConnState,
    tag: u8,
    payload: &[u8],
    w: &mut W,
) -> io::Result<bool> {
    if tag == b'X' {
        state.sql_sess.defer_elr_sync = false;
        let _ = tx::pipeline_elr::flush_deferred_elr(shared, &mut state.sql_sess).await;
        return Ok(false);
    }
    if tag == b'S' {
        state.sql_sess.defer_elr_sync = false;
        if let Err(e) = tx::pipeline_elr::flush_deferred_elr(shared, &mut state.sql_sess).await {
            push_error(&mut state.out_buf, "ERROR", "58030", &e.msg);
        }
        state.skip_until_sync = false;
        let st = tx_status(state);
        push_ready_for_query(&mut state.out_buf, st);
        flush_out_buf(w, &mut state.out_buf).await?;
        w.flush().await?;
        return Ok(true);
    }
    if tag == b'Q' {
        state.sql_sess.defer_elr_sync = false;
        if let Err(e) = tx::pipeline_elr::flush_deferred_elr(shared, &mut state.sql_sess).await {
            push_error(&mut state.out_buf, "ERROR", "58030", &e.msg);
        }
        state.skip_until_sync = false;
        flush_out_buf(w, &mut state.out_buf).await?;
        handle_simple_query(shared, state, payload, w).await?;
        return Ok(true);
    }
    if state.skip_until_sync {
        return Ok(true);
    }
    let res = match tag {
        b'P' => handle_parse_buffered(shared, state, payload, w).await,
        b'B' => handle_bind_buffered(state, payload, w).await,
        b'D' => handle_describe_buffered(shared, state, payload, w).await,
        b'E' => {
            state.sql_sess.defer_elr_sync = state.sql_sess.txn.is_none();
            let r = handle_execute_buffered(shared, state, payload, w).await;
            state.sql_sess.defer_elr_sync = false;
            r
        }
        b'C' => handle_close_buffered(state, payload, w).await,
        b'H' => {
            state.sql_sess.defer_elr_sync = false;
            if let Err(e) = tx::pipeline_elr::flush_deferred_elr(shared, &mut state.sql_sess).await {
                Err(("58030", e.msg))
            } else {
                flush_out_buf(w, &mut state.out_buf).await?;
                w.flush().await?;
                Ok(())
            }
        }
        other => Err((
            "08P01",
            format!("unsupported frontend message tag 0x{other:02x}"),
        )),
    };
    if let Err((sqlstate, err_msg)) = res {
        state.sql_sess.defer_elr_sync = false;
        let _ = tx::pipeline_elr::flush_deferred_elr(shared, &mut state.sql_sess).await;
        state.skip_until_sync = true;
        push_error(&mut state.out_buf, "ERROR", sqlstate, &err_msg);
        maybe_flush_out_buf(w, &mut state.out_buf).await?;
    }
    Ok(true)
}

async fn handle_simple_query<W: AsyncWrite + Unpin>(
    shared: &Shared,
    state: &mut PgConnState,
    payload: &[u8],
    w: &mut W,
) -> io::Result<()> {
    if !state.in_failed_txn
        && !state.cancel.is_cancelled()
        && state.sql_sess.txn.is_none()
        && state.sql_sess.trigger_depth == 0
        && (state.sql_sess.db.is_empty() || state.sql_sess.db.eq_ignore_ascii_case("rdb"))
        && super::fast_wire::try_encode_pg_simple_query(
            shared,
            payload,
            tx_status(state),
            &mut state.pg_fast_wire,
            &mut state.out_buf,
        )
    {
        state.sql_sess.last_row_count = -1;
        flush_out_buf(w, &mut state.out_buf).await?;
        return w.flush().await;
    }
    let raw = read_cstr(payload, 0)
        .map(|(s, _)| s)
        .unwrap_or_else(|| std::str::from_utf8(payload).unwrap_or(""));
    let trimmed = raw.trim().trim_end_matches(';').trim();
    if !state.in_failed_txn && !state.cancel.is_cancelled() && !trimmed.contains(';') {
        if let Some(res) = select_fast::try_fast_wire_read(shared, &state.sql_sess, trimmed) {
            match res {
                Ok((schema, proj, rows)) => {
                    let hit = state
                        .fast_wire_desc
                        .as_ref()
                        .is_some_and(|(s, p, _)| Arc::ptr_eq(s, &schema) && *p == proj);
                    if !hit {
                        let metas = select_fast::col_metas_for_wire(&schema, proj.as_deref());
                        let descs = col_metas_to_pg(&metas, &[]);
                        let mut encoded = BytesMut::with_capacity(64 + metas.len() * 32);
                        push_row_description(&mut encoded, &descs);
                        state.fast_wire_desc = Some((schema, proj, encoded.to_vec()));
                    }
                    if let Some((_, _, bytes)) = &state.fast_wire_desc {
                        state.out_buf.extend_from_slice(bytes);
                    }
                    for row in &rows {
                        push_data_row(&mut state.out_buf, row, &[]);
                        if state.out_buf.len() >= PG_OUT_FLUSH_THRESHOLD {
                            flush_out_buf(w, &mut state.out_buf).await?;
                        }
                    }
                    let mut tag_buf = [0u8; 32];
                    let tag_len = format_select_tag(rows.len() as u64, &mut tag_buf);
                    let tag_str = std::str::from_utf8(&tag_buf[..tag_len]).unwrap_or("SELECT 0");
                    push_command_complete(&mut state.out_buf, tag_str);
                    state.out_buf.extend_from_slice(&[b'Z', 0, 0, 0, 5, tx_status(state)]);
                    flush_out_buf(w, &mut state.out_buf).await?;
                    return w.flush().await;
                }
                Err(e) => {
                    mark_txn_failed(state);
                    flush_out_buf(w, &mut state.out_buf).await?;
                    write_error(w, "ERROR", sql_error_to_sqlstate(&e), &e.msg).await?;
                    state.out_buf.extend_from_slice(&[b'Z', 0, 0, 0, 5, tx_status(state)]);
                    flush_out_buf(w, &mut state.out_buf).await?;
                    return w.flush().await;
                }
            }
        }
    }
    let stmts = split_sql_sequence(raw);
    if stmts.is_empty() {
        write_empty_query(w).await?;
        write_ready_for_query(w, tx_status(state)).await?;
        return w.flush().await;
    }
    for sql in stmts {
        if state.cancel.take_cancelled() {
            mark_txn_failed(state);
            flush_out_buf(w, &mut state.out_buf).await?;
            write_error(w, "ERROR", SQLSTATE_QUERY_CANCELED, MSG_QUERY_CANCELED).await?;
            break;
        }
        if let Some(sleep_res) = match try_parse_pg_sleep(&sql) {
            Ok(Some(dur)) => Some(run_cancellable_sleep(dur, &state.cancel).await),
            Err(e) => Some(Err(e)),
            Ok(None) => None,
        } {
            match sleep_res {
                Ok(()) => { push_pg_sleep_row(&mut state.out_buf); continue; }
                Err((sqlstate, err_msg)) => {
                    mark_txn_failed(state);
                    flush_out_buf(w, &mut state.out_buf).await?;
                    write_error(w, "ERROR", sqlstate, &err_msg).await?;
                    break;
                }
            }
        }
        match run_parsed_sql(shared, state, &sql, &[]).await {
            Ok((stmt, ExecOutcome::Rows { columns, rows })) => {
                let hit = state
                    .last_row_desc
                    .as_ref()
                    .is_some_and(|(m, _)| *m == columns);
                if !hit {
                    let descs = col_metas_to_pg(&columns, &[]);
                    let mut encoded = BytesMut::with_capacity(64 + columns.len() * 32);
                    push_row_description(&mut encoded, &descs);
                    state.last_row_desc = Some((columns, encoded.to_vec()));
                }
                if let Some((_, bytes)) = &state.last_row_desc {
                    state.out_buf.extend_from_slice(bytes);
                }
                for row in &rows {
                    push_data_row(&mut state.out_buf, row, &[]);
                    if state.out_buf.len() >= PG_OUT_FLUSH_THRESHOLD {
                        flush_out_buf(w, &mut state.out_buf).await?;
                    }
                }
                let tag = command_tag(&stmt, rows.len() as u64);
                push_command_complete(&mut state.out_buf, &tag);
            }
            Ok((stmt, ExecOutcome::Affected(n))) => {
                push_command_complete(&mut state.out_buf, &command_tag(&stmt, n));
            }
            Ok((stmt, ExecOutcome::Ok)) => {
                push_command_complete(&mut state.out_buf, &command_tag(&stmt, 0));
            }
            Err((sqlstate, err_msg)) => {
                flush_out_buf(w, &mut state.out_buf).await?;
                write_error(w, "ERROR", sqlstate, &err_msg).await?;
                break;
            }
        }
    }
    // Coalesce trailing ReadyForQuery ('Z') into the same single write_all (`15-5`).
    state.out_buf.extend_from_slice(&[b'Z', 0, 0, 0, 5, tx_status(state)]);
    flush_out_buf(w, &mut state.out_buf).await?;
    w.flush().await
}

/// Parse and execute one raw SQL string with PG `I`/`T`/`E` txn tracking.
pub async fn run_parsed_sql(
    shared: &Shared,
    state: &mut PgConnState,
    sql: &str,
    bound: &[Value],
) -> Result<(Statement, ExecOutcome), (&'static str, String)> {
    let normalized = normalize_pg_stmt(sql);
    if bound.is_empty() {
        let t = normalized.trim().trim_end_matches(';').trim();
        if let Some(parsed) = ast_cache::try_fast_literal_point(t) {
            return execute_with_tx_state(shared, state, parsed).await;
        }
    }
    let parsed = ast_cache::parse_and_bind(crate::state::sql_ast_cache(shared), normalized, bound)
        .map_err(|e| {
            mark_txn_failed(state);
            (sql_error_to_sqlstate(&e), e.msg)
        })?;
    execute_with_tx_state(shared, state, parsed).await
}

/// Bind and execute one prepared statement template with PG txn tracking.
pub async fn run_bound_stmt(
    shared: &Shared,
    state: &mut PgConnState,
    stmt: &PreparedStmt,
    bound: &[Value],
) -> Result<(Statement, ExecOutcome), (&'static str, String)> {
    if !state.in_failed_txn && !bound.is_empty() {
        match exec::param_fast::try_execute_param_fast(
            shared,
            &mut state.sql_sess,
            &stmt.parsed_template,
            bound,
        )
        .await
        {
            Ok(Some(out)) => return Ok(((*stmt.parsed_template).clone(), out)),
            Err(e) => {
                mark_txn_failed(state);
                return Err((sql_error_to_sqlstate(&e), e.msg));
            }
            Ok(None) => {}
        }
    }
    let mut parsed = (*stmt.parsed_template).clone();
    if !bound.is_empty() || placeholder_count(&parsed) > 0 {
        bind_placeholders(&mut parsed, bound).map_err(|e| {
            mark_txn_failed(state);
            (sql_error_to_sqlstate(&e), e.msg)
        })?;
    }
    execute_with_tx_state(shared, state, parsed).await
}

async fn execute_with_tx_state(
    shared: &Shared,
    state: &mut PgConnState,
    parsed: Statement,
) -> Result<(Statement, ExecOutcome), (&'static str, String)> {
    if state.in_failed_txn {
        match &parsed {
            Statement::Rollback | Statement::Commit => {
                if let Some(txn) = state.sql_sess.txn.take() {
                    tx::rollback(&shared.sql_ts, txn);
                }
                state.in_failed_txn = false;
                return Ok((Statement::Rollback, ExecOutcome::Ok));
            }
            Statement::RollbackTo { .. } => {
                let out = exec::execute_ref(shared, &mut state.sql_sess, &parsed)
                    .await
                    .map_err(|e| (sql_error_to_sqlstate(&e), e.msg))?;
                state.in_failed_txn = false;
                return Ok((parsed, out));
            }
            _ => {
                return Err((
                    "25P02",
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .to_string(),
                ));
            }
        }
    }
    if state.cancel.take_cancelled() {
        mark_txn_failed(state);
        return Err((SQLSTATE_QUERY_CANCELED, MSG_QUERY_CANCELED.into()));
    }
    let cancel = Arc::clone(&state.cancel);
    let out = tokio::select! {
        biased;
        () = cancel.wait_cancelled() => {
            mark_txn_failed(state);
            return Err((SQLSTATE_QUERY_CANCELED, MSG_QUERY_CANCELED.into()));
        }
        res = exec::execute_ref(shared, &mut state.sql_sess, &parsed) => {
            res.map_err(|e| {
                mark_txn_failed(state);
                (sql_error_to_sqlstate(&e), e.msg)
            })?
        }
    };
    if matches!(
        parsed,
        Statement::CreateTable { .. }
            | Statement::DropTable { .. }
            | Statement::AddColumn { .. }
            | Statement::DropColumn { .. }
            | Statement::RenameColumn { .. }
            | Statement::RenameTable { .. }
            | Statement::TruncateTable { .. }
            | Statement::CreateIndex { .. }
            | Statement::DropIndex { .. }
    ) {
        state.last_row_desc = None;
        state.pg_fast_wire.clear_desc();
        state.fast_wire_desc = None;
    }
    Ok((parsed, out))
}

fn mark_txn_failed(state: &mut PgConnState) {
    if state.sql_sess.txn.is_some() {
        state.in_failed_txn = true;
    }
}

/// Normalize PG-specific transaction aliases (`ABORT` -> `ROLLBACK`, `END` -> `COMMIT`).
pub fn normalize_pg_stmt(sql: &str) -> &str {
    let t = sql.trim().trim_end_matches(';').trim();
    if t.eq_ignore_ascii_case("ABORT") {
        "ROLLBACK"
    } else if t.eq_ignore_ascii_case("END") {
        "COMMIT"
    } else {
        sql
    }
}

/// Convert `rdb` executor [`ColMeta`] entries into PG `RowDescription` descriptors.
pub fn col_metas_to_pg(cols: &[ColMeta], fmts: &[i16]) -> Vec<PgColDesc> {
    cols.iter()
        .enumerate()
        .map(|(i, c)| {
            let (oid, type_len) = sql_type_to_pg(c.sql_type);
            PgColDesc {
                name: c.name.clone(),
                oid,
                type_len,
                format: result_fmt_for(fmts, i),
            }
        })
        .collect()
}

fn format_select_tag(count: u64, out: &mut [u8; 32]) -> usize {
    out[..7].copy_from_slice(b"SELECT ");
    let mut tmp = [0u8; 20];
    let mut n = count;
    let mut pos = tmp.len();
    loop {
        pos -= 1;
        tmp[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let dlen = tmp.len() - pos;
    out[7..7 + dlen].copy_from_slice(&tmp[pos..]);
    7 + dlen
}
