//! Per-connection embedded SQL execution (`EmbeddedConn`) with independent
//! `SqlSession`, MVCC snapshot isolation, `?`/`?N`/`$N` parameter binding, and
//! guaranteed RAII rollback on drop.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::sql::exec::{self, ExecOutcome, SessionInfo, SqlSession};
use crate::sql::hrana::params::{rewrite_params, split_sql_sequence};
use crate::sql::parse::ast::Statement;
use crate::sql::parse::ast_cache::{self, AstCache};
use crate::sql::parse::bind_placeholders;
use crate::sql::pg::params::{bind_pg_values, rewrite_pg_sql};
use crate::sql::storage::schema::Value;
use crate::sql::tx;

use super::db::{refresh_reader, EmbeddedDb};
use super::tx::EmbeddedTx;
use super::value::{
    from_sql_value, map_sql_error, next_row, to_sql_value, EmbeddedError, EmbeddedRow,
    EmbeddedRows, EmbeddedValue, TxBehavior,
};

static NEXT_CONN_ID: AtomicI64 = AtomicI64::new(1);

/// Independent embedded SQL connection. Each connection holds its own
/// [`SqlSession`] so concurrent connections execute parallel MVCC transactions
/// without sharing any database-wide transaction lock.
pub struct EmbeddedConn {
    pub(crate) db: EmbeddedDb,
    pub(crate) sess: Arc<Mutex<SqlSession>>,
    pub(crate) last_insert_id: AtomicI64,
    pub(crate) last_changes: AtomicU64,
}

impl Drop for EmbeddedConn {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.sess.try_lock() {
            if let Some(txn) = guard.txn.take() {
                tx::rollback(&self.db.shared.sql_ts, txn);
            }
        }
    }
}

impl EmbeddedConn {
    pub(crate) fn new(db: EmbeddedDb) -> Self {
        let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        let mut sess = SqlSession {
            info: SessionInfo {
                user: "embedded@local".to_string(),
                connection_id: conn_id,
            },
            strict_pk: true,
            ..Default::default()
        };
        sess.pragmas.synchronous = crate::store::open_sync_mode(&db.shared.store).as_pragma_level();
        Self {
            db,
            sess: Arc::new(Mutex::new(sess)),
            last_insert_id: AtomicI64::new(0),
            last_changes: AtomicU64::new(0),
        }
    }

    /// Execute one DML/DDL statement with positional (`?`, `?N`, `$N`) params.
    pub async fn execute(&self, sql: &str, params: &[EmbeddedValue]) -> Result<u64, EmbeddedError> {
        conn_execute(self, sql, params).await
    }

    /// Execute a semicolon-separated SQL script (DDL / seed batches).
    pub async fn execute_batch(&self, sql: &str) -> Result<(), EmbeddedError> {
        conn_execute_batch(self, sql).await
    }

    /// Direct zero-parse bulk INSERT bypassing SQL parsing & binding (`10-5` T17).
    pub async fn bulk_insert_rows(
        &self,
        table: &str,
        cols: &[String],
        rows: Vec<Vec<EmbeddedValue>>,
    ) -> Result<u64, EmbeddedError> {
        if self.db.read_only {
            return Err(EmbeddedError::ReadOnly(
                "write statement refused on read-only embedded database".to_string(),
            ));
        }
        let sql_rows: Vec<Vec<Value>> = rows
            .into_iter()
            .map(|r| r.iter().map(to_sql_value).collect())
            .collect();
        let mut sess = self.sess.lock().await;
        let n = exec::write::insert_rows_direct(&self.db.shared, &mut sess, table, cols, sql_rows)
            .await
            .map_err(|e| map_sql_error(&e))?;
        self.last_changes.store(n, Ordering::Relaxed);
        Ok(n)
    }

    /// Execute a row-producing query (`SELECT` / `RETURNING` / `PRAGMA` / `SHOW`).
    pub async fn query(
        &self,
        sql: &str,
        params: &[EmbeddedValue],
    ) -> Result<EmbeddedRows, EmbeddedError> {
        conn_query(self, sql, params).await
    }

    /// Execute a query and return its first row or [`EmbeddedError::QueryReturnedNoRows`].
    pub async fn query_row(
        &self,
        sql: &str,
        params: &[EmbeddedValue],
    ) -> Result<EmbeddedRow, EmbeddedError> {
        let mut rows = conn_query(self, sql, params).await?;
        next_row(&mut rows).ok_or(EmbeddedError::QueryReturnedNoRows)
    }

    /// Begin an explicit MVCC snapshot transaction on this connection.
    pub async fn transaction(&self, behavior: TxBehavior) -> Result<EmbeddedTx<'_>, EmbeddedError> {
        super::tx::begin_tx(self, behavior).await
    }

    /// Most recent `AUTO_INCREMENT` row id generated on this connection.
    pub fn last_insert_rowid(&self) -> i64 {
        self.last_insert_id.load(Ordering::Relaxed)
    }

    /// Most recent DML affected row count on this connection.
    pub fn changes(&self) -> u64 {
        self.last_changes.load(Ordering::Relaxed)
    }

    /// True when this connection has no active explicit transaction.
    pub async fn is_autocommit(&self) -> bool {
        self.sess.lock().await.txn.is_none()
    }

    /// Best-effort synchronous check of autocommit state (returns `true` if uncontended and no open tx).
    pub fn is_autocommit_sync(&self) -> bool {
        self.sess
            .try_lock()
            .map(|g| g.txn.is_none())
            .unwrap_or(false)
    }

    /// Synchronously roll back any uncommitted transaction on this connection
    /// (used by RAII transaction drop guards in `rdb-sql-client`).
    pub fn rollback_if_open_sync(&self) {
        if let Ok(mut guard) = self.sess.try_lock() {
            if let Some(txn) = guard.txn.take() {
                tx::rollback(&self.db.shared.sql_ts, txn);
            }
        }
    }

    /// Synchronously set SQLite `PRAGMA busy_timeout` (in milliseconds) on this session.
    pub fn set_busy_timeout_ms(&self, ms: i64) {
        if let Ok(mut guard) = self.sess.try_lock() {
            guard.pragmas.busy_timeout = ms;
        }
    }
}

/// Core free function executing one parameterized statement on `conn`.
pub async fn conn_run(
    conn: &EmbeddedConn,
    sql: &str,
    params: &[EmbeddedValue],
) -> Result<ExecOutcome, EmbeddedError> {
    if conn.db.is_secondary {
        refresh_reader(&conn.db)?;
    }
    let mut sess = conn.sess.lock().await;
    let out = if params.is_empty() {
        let trimmed = sql.trim();
        let core = trimmed.strip_suffix(';').unwrap_or(trimmed).trim_end();
        if core.eq_ignore_ascii_case("BEGIN") {
            static STMT_BEGIN: Statement = Statement::Begin;
            exec::execute_ref(&conn.db.shared, &mut sess, &STMT_BEGIN)
                .await
                .map_err(|e| map_sql_error(&e))?
        } else if core.eq_ignore_ascii_case("COMMIT") {
            static STMT_COMMIT: Statement = Statement::Commit;
            exec::execute_ref(&conn.db.shared, &mut sess, &STMT_COMMIT)
                .await
                .map_err(|e| map_sql_error(&e))?
        } else if core.eq_ignore_ascii_case("ROLLBACK") {
            static STMT_ROLLBACK: Statement = Statement::Rollback;
            exec::execute_ref(&conn.db.shared, &mut sess, &STMT_ROLLBACK)
                .await
                .map_err(|e| map_sql_error(&e))?
        } else if !conn.db.read_only
            && !sess.pragmas.query_only
            && sess.txn.is_none()
            && core.len() >= 64
            && matches!(core.as_bytes()[0], b'I' | b'i')
        {
            if let Some(fast_out) = crate::sql::exec::insert_stream::try_direct_bulk_insert_sql(
                &conn.db.shared,
                &mut sess,
                core,
            )
            .await
            .map_err(|e| map_sql_error(&e))?
            {
                fast_out
            } else {
                let parsed = parse_and_bind_cached(
                    crate::state::sql_ast_cache(&conn.db.shared),
                    sql,
                    params,
                )?;
                exec::execute(&conn.db.shared, &mut sess, parsed)
                    .await
                    .map_err(|e| map_sql_error(&e))?
            }
        } else if !conn.db.read_only
            && core.len() >= 36
            && matches!(core.as_bytes()[0], b'I' | b'i')
            && !core.as_bytes().iter().any(|b| matches!(b, b'?' | b'$' | b':' | b'@'))
        {
            let stmt = if let Some(s) = crate::sql::parse::insert_fast::try_fast_parse_insert(core) {
                s
            } else {
                parse_and_bind_cached(crate::state::sql_ast_cache(&conn.db.shared), sql, params)?
            };
            exec::execute(&conn.db.shared, &mut sess, stmt)
                .await
                .map_err(|e| map_sql_error(&e))?
        } else if let Some(fast_stmt) = ast_cache::try_fast_literal_point(core) {
            if conn.db.read_only && !is_read_only_stmt(&fast_stmt) {
                return Err(EmbeddedError::ReadOnly(
                    "write statement refused on read-only embedded database".to_string(),
                ));
            }
            exec::execute(&conn.db.shared, &mut sess, fast_stmt)
                .await
                .map_err(|e| map_sql_error(&e))?
        } else if !core
            .as_bytes()
            .iter()
            .any(|b| matches!(b, b'?' | b'$' | b':' | b'@'))
        {
            let cached = ast_cache::get_or_parse(crate::state::sql_ast_cache(&conn.db.shared), sql)
                .map_err(|e| map_sql_error(&e))?;
            if conn.db.read_only && !is_read_only_stmt(&cached.stmt) {
                return Err(EmbeddedError::ReadOnly(
                    "write statement refused on read-only embedded database".to_string(),
                ));
            }
            if cached.placeholders == 0 {
                exec::execute_ref(&conn.db.shared, &mut sess, &cached.stmt)
                    .await
                    .map_err(|e| map_sql_error(&e))?
            } else {
                let parsed = parse_and_bind_cached(
                    crate::state::sql_ast_cache(&conn.db.shared),
                    sql,
                    params,
                )?;
                exec::execute(&conn.db.shared, &mut sess, parsed)
                    .await
                    .map_err(|e| map_sql_error(&e))?
            }
        } else {
            let parsed =
                parse_and_bind_cached(crate::state::sql_ast_cache(&conn.db.shared), sql, params)?;
            if conn.db.read_only && !is_read_only_stmt(&parsed) {
                return Err(EmbeddedError::ReadOnly(
                    "write statement refused on read-only embedded database".to_string(),
                ));
            }
            exec::execute(&conn.db.shared, &mut sess, parsed)
                .await
                .map_err(|e| map_sql_error(&e))?
        }
    } else {
        // Zero-clone parameterized execution fast path (`19-1`): borrow cached `&Statement`
        // directly with `&[Value]` (zero AST clone, zero `bind_placeholders` tree rewrite).
        let cached = ast_cache::get_or_parse(crate::state::sql_ast_cache(&conn.db.shared), sql)
            .map_err(|e| map_sql_error(&e))?;
        if conn.db.read_only && !is_read_only_stmt(&cached.stmt) {
            return Err(EmbeddedError::ReadOnly(
                "write statement refused on read-only embedded database".to_string(),
            ));
        }
        let vals: Vec<crate::sql::storage::schema::Value> =
            params.iter().map(to_sql_value).collect();
        if cached.placeholders == vals.len() {
            if let Some(fast_out) = crate::sql::exec::param_fast::try_execute_param_fast(
                &conn.db.shared,
                &mut sess,
                &cached.stmt,
                &vals,
            )
            .await
            .map_err(|e| map_sql_error(&e))?
            {
                fast_out
            } else {
                let mut stmt = (*cached.stmt).clone();
                crate::sql::parse::bind_placeholders(&mut stmt, &vals)
                    .map_err(|e| map_sql_error(&e))?;
                exec::execute(&conn.db.shared, &mut sess, stmt)
                    .await
                    .map_err(|e| map_sql_error(&e))?
            }
        } else {
            let parsed =
                parse_and_bind_cached(crate::state::sql_ast_cache(&conn.db.shared), sql, params)?;
            exec::execute(&conn.db.shared, &mut sess, parsed)
                .await
                .map_err(|e| map_sql_error(&e))?
        }
    };
    conn.last_insert_id
        .store(sess.last_insert_id, Ordering::Relaxed);
    match &out {
        ExecOutcome::Affected(n) => conn.last_changes.store(*n, Ordering::Relaxed),
        ExecOutcome::Rows { rows, .. } => {
            if sess.last_row_count >= 0 {
                conn.last_changes
                    .store(sess.last_row_count as u64, Ordering::Relaxed);
            } else {
                conn.last_changes
                    .store(rows.len() as u64, Ordering::Relaxed);
            }
        }
        ExecOutcome::Ok => conn.last_changes.store(0, Ordering::Relaxed),
    }
    Ok(out)
}

/// Execute one statement and return affected row count.
pub async fn conn_execute(
    conn: &EmbeddedConn,
    sql: &str,
    params: &[EmbeddedValue],
) -> Result<u64, EmbeddedError> {
    match conn_run(conn, sql, params).await? {
        ExecOutcome::Affected(n) => Ok(n),
        ExecOutcome::Rows { rows, .. } => Ok(rows.len() as u64),
        ExecOutcome::Ok => Ok(0),
    }
}

/// Execute one query and materialize all columns & rows.
pub async fn conn_query(
    conn: &EmbeddedConn,
    sql: &str,
    params: &[EmbeddedValue],
) -> Result<EmbeddedRows, EmbeddedError> {
    match conn_run(conn, sql, params).await? {
        ExecOutcome::Rows { columns, rows } => Ok(EmbeddedRows {
            columns: columns.into_iter().map(|c| c.name).collect(),
            rows: rows
                .into_iter()
                .map(|r| r.iter().map(from_sql_value).collect())
                .collect(),
            cursor: 0,
        }),
        ExecOutcome::Affected(_) | ExecOutcome::Ok => Ok(EmbeddedRows {
            columns: Vec::new(),
            rows: Vec::new(),
            cursor: 0,
        }),
    }
}

/// Execute a semicolon-separated SQL batch sequentially on `conn`.
pub async fn conn_execute_batch(conn: &EmbeddedConn, sql: &str) -> Result<(), EmbeddedError> {
    for part in split_sql_sequence(sql) {
        conn_run(conn, &part, &[]).await?;
    }
    Ok(())
}

fn parse_and_bind_cached(
    cache: &AstCache,
    sql: &str,
    params: &[EmbeddedValue],
) -> Result<Statement, EmbeddedError> {
    if params.is_empty() {
        if sql.len() >= 64 {
            if let Some(stmt) = crate::sql::parse::insert_fast::try_fast_parse_insert(sql) {
                return Ok(stmt);
            }
        }
        if !sql
            .as_bytes()
            .iter()
            .any(|b| matches!(b, b'?' | b'$' | b':' | b'@'))
        {
            let cached = ast_cache::get_or_parse(cache, sql).map_err(|e| map_sql_error(&e))?;
            if cached.placeholders == 0 {
                return Ok(std::sync::Arc::unwrap_or_clone(cached.stmt));
            }
        }
    }
    let vals: Vec<Value> = params.iter().map(to_sql_value).collect();
    let plain_qmark = !sql
        .as_bytes()
        .iter()
        .any(|b| matches!(b, b'$' | b':' | b'@' | b'\'' | b'"'))
        && !sql
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'?' && w[1].is_ascii_digit());
    if plain_qmark {
        let cached = ast_cache::get_or_parse(cache, sql).map_err(|e| map_sql_error(&e))?;
        let mut stmt = (*cached.stmt).clone();
        if !vals.is_empty() || cached.placeholders > 0 {
            bind_placeholders(&mut stmt, &vals).map_err(|e| map_sql_error(&e))?;
        }
        return Ok(stmt);
    }
    let (rewritten, bound) = if contains_dollar_digits(sql) {
        let rw = rewrite_pg_sql(sql).map_err(EmbeddedError::InvalidArgument)?;
        let b = bind_pg_values(&rw, &vals).map_err(EmbeddedError::InvalidArgument)?;
        (rw.sql, b)
    } else {
        rewrite_params(sql, &vals, &[]).map_err(EmbeddedError::InvalidArgument)?
    };
    let cached = ast_cache::get_or_parse(cache, &rewritten).map_err(|e| map_sql_error(&e))?;
    let mut stmt = (*cached.stmt).clone();
    if !bound.is_empty() || cached.placeholders > 0 {
        bind_placeholders(&mut stmt, &bound).map_err(|e| map_sql_error(&e))?;
    }
    Ok(stmt)
}

fn contains_dollar_digits(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    bytes
        .windows(2)
        .any(|w| w[0] == b'$' && w[1].is_ascii_digit())
}

fn is_read_only_stmt(stmt: &Statement) -> bool {
    if stmt.metric_kind() == "vacuum" {
        return true;
    }
    match stmt {
        Statement::Select(_)
        | Statement::SelectCompound(_)
        | Statement::Explain(_)
        | Statement::ExplainQueryPlan(_)
        | Statement::ShowTables
        | Statement::ShowColumns(_)
        | Statement::ShowFullColumns(_)
        | Statement::ShowIndexes(_)
        | Statement::ShowCreateTable(_)
        | Statement::ShowDatabases
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. }
        | Statement::Begin
        | Statement::Commit
        | Statement::Rollback => true,
        Statement::Pragma { name, is_set, .. } => {
            if !is_set {
                return true;
            }
            matches!(
                name.to_ascii_lowercase().as_str(),
                "query_only"
                    | "foreign_keys"
                    | "synchronous"
                    | "cache_size"
                    | "busy_timeout"
                    | "temp_store"
                    | "mmap_size"
                    | "page_size"
                    | "read_uncommitted"
                    | "recursive_triggers"
                    | "case_sensitive_like"
                    | "defer_foreign_keys"
            )
        }
        _ => false,
    }
}
