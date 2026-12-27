//! Connection IDs, database catalog/options, statement runner & wire outcome writers split from `sql::front::shim` (`29-3`).

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};

use opensrv_mysql::{ErrorKind, IntermediaryOptions, OkResponse, QueryResultWriter};
use tokio::io::AsyncWrite;

use crate::sql::exec::{self, ColMeta, ExecOutcome, SqlSession};
use crate::sql::front::{conv, conv_bin, vars};
use crate::sql::parse::ast::Statement;
use crate::sql::parse::ast_cache;
use crate::sql::parse::error::SqlResult;
use crate::state::Shared;

use super::SERVER_VERSION;

/// Derive a connection id from the unix-epoch-second base and the
/// connection's sequence number within that second. Connections in one
/// second differ in `seq`; a restart at least one second later derives
/// from a higher base, so pre-restart ids are never reissued while a
/// second's connection burst stays below the restart gap in seconds
/// (MySQL's own persisted counter is out of scope here). Wraps at
/// u32::MAX; 0 is never handed out (MySQL ids start at 1).
pub fn connection_id(epoch_secs: u32, seq: u32) -> u32 {
    match epoch_secs.wrapping_add(seq) {
        0 => 1,
        id => id,
    }
}

/// Last issued connection id: the compare-and-swap source of truth of
/// [`alloc_connection_id`], keeping concurrent accepts strictly
/// increasing (never a shared id) within the process.
static LAST_CONN_ID: AtomicU32 = AtomicU32::new(0);

/// Fresh connection id for one incoming connection (see
/// [`connection_id`]). A new epoch second rebases the sequence at 0,
/// so ids hug the clock instead of drifting upwards with the
/// process lifetime's connection count.
pub(super) fn alloc_connection_id() -> u32 {
    let mut last = LAST_CONN_ID.load(Ordering::Relaxed);
    loop {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as u32);
        // Ids already issued in this second occupy seq 0..gap; an id
        // from an earlier second restarts the sequence.
        let seq = last.checked_sub(now).map_or(0, |gap| gap + 1);
        let next = connection_id(now, seq);
        match LAST_CONN_ID.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(cur) => last = cur,
        }
    }
}

/// `USER()` renders the EFFECTIVE login user ("root" for the empty
/// configured name), matching `serve::effective_user`.
pub(super) fn serve_user_of(user: &str) -> &str {
    if user.is_empty() {
        "root"
    } else {
        user
    }
}

/// The databases this engine hosts: the executor's [`exec::DEFAULT_DB`]
/// always, plus any `turso_*` library FILE while the embedded turso
/// engine is enabled (the name prefix IS the engine marker; see
/// `sql::turso`). Turso libraries must EXIST: auto-creation happens
/// only via CREATE DATABASE, so USE of a never-created name keeps the
/// unknown-database error.
pub(super) fn is_known_db(conf: &crate::conf::Config, db: &str) -> bool {
    exec::is_known_db(conf, db)
}

/// Intermediary options: `USE` is routed to `on_init` (not parsed as a
/// query), and connections without a database name are accepted -- the
/// engine is single-(default-)database, `sess.db` starts empty.
pub fn intermediary_options() -> IntermediaryOptions {
    IntermediaryOptions {
        process_use_statement_on_query: false,
        reject_connection_on_dbname_absence: false,
    }
}

/// Parse + execute one query text (shared by on_query's direct path).
/// Returns the outcome plus whether the statement was an INSERT (the
/// caller gates the OK packet's `last_insert_id` on it). `SELECT @@...`
/// system-variable probes are answered by the frontend's compatibility
/// table before the engine sees them (see `vars.rs`).
pub(super) async fn run_statement(
    shared: &Shared,
    sess: &mut SqlSession,
    query: &str,
) -> (SqlResult<ExecOutcome>, bool) {
    let trimmed = query.trim().trim_end_matches(';').trim();
    if let Some(stmt) = ast_cache::try_fast_literal_point(trimmed) {
        let is_insert = matches!(stmt, Statement::Insert { .. });
        return (exec::execute(shared, sess, stmt).await, is_insert);
    }
    if trimmed.contains("@@") || trimmed.contains('(') {
        if let Some(names) = vars::parse_sysvar_query(trimmed) {
            let session_vars = vars::SessionVars {
                isolation: sess.isolation.clone(),
            };
            return (
                vars::sysvar_outcome(&names, SERVER_VERSION, &session_vars),
                false,
            );
        }
    }
    match ast_cache::get_or_parse(crate::state::sql_ast_cache(shared), trimmed) {
        Ok(cached) => {
            let is_insert = matches!(cached.stmt.as_ref(), Statement::Insert { .. });
            (
                exec::execute_ref(shared, sess, cached.stmt.as_ref()).await,
                is_insert,
            )
        }
        Err(e) => (Err(e), false),
    }
}

/// OK-packet insert id: the id this connection's most recent INSERT
/// generated (u64 on the wire; 0 when the session value is out of the
/// wire field's range).
pub(super) fn wire_insert_id(sess: &SqlSession) -> u64 {
    u64::try_from(sess.last_insert_id).unwrap_or(0)
}

/// Encode one executor outcome (or error) as a MySQL response. Shared by
/// the text and binary (prepared) paths. `insert_id` rides the OK
/// packet's `last_insert_id` field (0 for non-INSERT statements).
///
/// `binary` marks the prepared path: the binary resultset is
/// type-tagged by the announced columns, so before any resultset bytes
/// go out every cell is pre-flighted against its column (see
/// `conv_bin::preflight_binary`) -- a runtime value without a faithful
/// spelling (the static result typing is best-effort) answers a loud
/// 1292 ERR instead of an encoder io error dropping the connection;
/// encodable mismatches coerce compatibly (an Int bound into a
/// VAR_STRING placeholder column ships as the text "42").
pub(super) type CachedMysqlCols = Option<(Vec<ColMeta>, Vec<opensrv_mysql::Column>)>;

pub(super) async fn write_outcome<W>(
    last_cols: &mut CachedMysqlCols,
    results: QueryResultWriter<'_, W>,
    out: SqlResult<ExecOutcome>,
    insert_id: u64,
    binary: bool,
) -> io::Result<()>
where
    W: AsyncWrite + Send + Unpin,
{
    match out {
        Ok(ExecOutcome::Ok) => {
            results
                .completed(OkResponse {
                    last_insert_id: insert_id,
                    ..Default::default()
                })
                .await
        }
        Ok(ExecOutcome::Affected(n)) => {
            results
                .completed(OkResponse {
                    affected_rows: n,
                    last_insert_id: insert_id,
                    ..Default::default()
                })
                .await
        }
        Ok(ExecOutcome::Rows { columns, rows }) => {
            let hit = last_cols.as_ref().is_some_and(|(m, _)| *m == columns);
            let cols = if let Some((_, c)) = last_cols.as_ref().filter(|_| hit) {
                c
            } else {
                let built = conv::colmetas_to_columns(&columns);
                &last_cols.insert((columns, built)).1
            };
            if binary {
                if let Err(e) = conv_bin::preflight_binary(&rows, cols) {
                    results
                        .error(
                            ErrorKind::ER_TRUNCATED_WRONG_VALUE,
                            e.to_string().as_bytes(),
                        )
                        .await?;
                    return Ok(());
                }
            }
            let mut w = results.start(cols).await?;
            for row in rows {
                for cell in &row {
                    conv_bin::write_value(&mut w, cell)?;
                }
                w.end_row().await?;
            }
            w.finish().await
        }
        Err(e) => results.error(e.kind(), e.msg.as_bytes()).await,
    }
}

