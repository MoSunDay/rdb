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
use crate::sql::storage::schema::Value;
use crate::sql::tx::{self, Oracle};
use crate::state::Shared;

use super::extended::{handle_bind, handle_close, handle_describe, handle_execute, handle_parse};
use super::params::{result_fmt_for, RewrittenPgSql};
use super::types::{command_tag, sql_error_to_sqlstate, sql_type_to_pg};
use super::wire::{
    flush_out_buf, push_command_complete, push_data_row, push_row_description, read_cstr,
    write_empty_query, write_error, write_ready_for_query, ClientMsg,
    PgColDesc, PG_OUT_FLUSH_THRESHOLD,
};

/// Parsed prepared statement stored on one PG connection.
#[derive(Debug, Clone)]
pub struct PreparedStmt {
    pub rewritten: RewrittenPgSql,
    pub parsed_template: Arc<Statement>,
    pub param_oids: Vec<i32>,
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
    pub stmt: PreparedStmt,
    pub bound_values: Vec<Value>,
    pub result_fmts: Vec<i16>,
    pub cached_rows: Option<PortalRows>,
}

/// Per-connection PGv3 execution state.
pub struct PgConnState {
    pub sql_sess: SqlSession,
    pub in_failed_txn: bool,
    pub skip_until_sync: bool,
    pub stmts: HashMap<String, PreparedStmt>,
    pub portals: HashMap<String, BoundPortal>,
    pub out_buf: BytesMut,
    /// Single-slot pre-encoded PG `RowDescription` wire cache (`15-5`).
    pub last_row_desc: Option<(Vec<ColMeta>, Vec<u8>)>,
}

/// RAII guard guaranteeing uncommitted MVCC snapshots and row latches are
/// rolled back whenever a PG connection closes, errors, or is cancelled.
pub struct PgSessionGuard<'a> {
    pub oracle: &'a Oracle,
    pub state: PgConnState,
}

impl Drop for PgSessionGuard<'_> {
    fn drop(&mut self) {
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
    if msg.tag == b'X' {
        return Ok(false);
    }
    if msg.tag == b'S' {
        state.skip_until_sync = false;
        write_ready_for_query(w, tx_status(state)).await?;
        w.flush().await?;
        return Ok(true);
    }
    if msg.tag == b'Q' {
        state.skip_until_sync = false;
        handle_simple_query(shared, state, &msg.payload, w).await?;
        return Ok(true);
    }
    if state.skip_until_sync {
        return Ok(true);
    }
    let res = match msg.tag {
        b'P' => handle_parse(shared, state, &msg.payload, w).await,
        b'B' => handle_bind(state, &msg.payload, w).await,
        b'D' => handle_describe(shared, state, &msg.payload, w).await,
        b'E' => handle_execute(shared, state, &msg.payload, w).await,
        b'C' => handle_close(state, &msg.payload, w).await,
        b'H' => {
            w.flush().await?;
            Ok(())
        }
        other => Err((
            "08P01",
            format!("unsupported frontend message tag 0x{other:02x}"),
        )),
    };
    if let Err((sqlstate, err_msg)) = res {
        state.skip_until_sync = true;
        write_error(w, "ERROR", sqlstate, &err_msg).await?;
    }
    Ok(true)
}

async fn handle_simple_query<W: AsyncWrite + Unpin>(
    shared: &Shared,
    state: &mut PgConnState,
    payload: &[u8],
    w: &mut W,
) -> io::Result<()> {
    let raw = read_cstr(payload, 0)
        .map(|(s, _)| s)
        .unwrap_or_else(|| std::str::from_utf8(payload).unwrap_or(""));
    let stmts = split_sql_sequence(raw);
    if stmts.is_empty() {
        write_empty_query(w).await?;
        write_ready_for_query(w, tx_status(state)).await?;
        return w.flush().await;
    }
    for sql in stmts {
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
                let out = exec::execute(shared, &mut state.sql_sess, parsed.clone())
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
    let out = exec::execute(shared, &mut state.sql_sess, parsed.clone())
        .await
        .map_err(|e| {
            mark_txn_failed(state);
            (sql_error_to_sqlstate(&e), e.msg)
        })?;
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
