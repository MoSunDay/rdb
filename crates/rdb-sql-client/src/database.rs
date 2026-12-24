//! Unified multi-mode [`RdbDatabase`], [`RdbConnection`], and [`RdbTransaction`]
//! bridging `Embedded`/`Memory`, `UnixSocket`, and `Cluster` Hrana HTTP modes.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use rdb::embedded::{EmbeddedConn, EmbeddedDb, EmbeddedOpts, EmbeddedValue};
use tokio::sync::Mutex;

use crate::endpoint::{from_env, BackupInfo, RdbEndpoint, TransactionBehavior};
use crate::hrana_client::{
    hrana_close_baton, hrana_execute, hrana_execute_pipeline, hrana_sequence, HranaTransport,
    PipelineStmtResult, TransportKind,
};
use crate::types::{to_embedded_value, IntoParams, RdbError, RdbRow, RdbRows, RdbValue};

/// Multi-mode `rdb` database handle (cheaply cloneable, `Send + Sync`).
#[derive(Clone)]
pub struct RdbDatabase {
    inner: DbBackend,
}

#[derive(Clone)]
enum DbBackend {
    Embedded(EmbeddedDb),
    Remote(Arc<HranaTransport>),
}

impl RdbDatabase {
    /// Open a database using an explicit [`RdbEndpoint`].
    pub fn open(endpoint: RdbEndpoint) -> Result<Self, RdbError> {
        Self::open_with_database(endpoint, None)
    }

    /// Open a database endpoint scoped to an optional remote logical database
    /// namespace (`X-Rdb-Database`, `11-4`).
    pub fn open_with_database(
        endpoint: RdbEndpoint,
        database: Option<String>,
    ) -> Result<Self, RdbError> {
        let inner = match endpoint {
            RdbEndpoint::Memory => DbBackend::Embedded(EmbeddedDb::open_memory()?),
            RdbEndpoint::Embedded { path, read_only } => {
                let opts = EmbeddedOpts {
                    read_only,
                    ..Default::default()
                };
                DbBackend::Embedded(EmbeddedDb::open(path, opts)?)
            }
            RdbEndpoint::UnixSocket { path, token } => {
                DbBackend::Remote(Arc::new(HranaTransport {
                    kind: TransportKind::Unix { path },
                    token,
                    database,
                }))
            }
            RdbEndpoint::Cluster {
                urls,
                token,
                read_preference,
            } => {
                if urls.is_empty() {
                    return Err(RdbError::InvalidArgument(
                        "cluster endpoint requires at least one URL".into(),
                    ));
                }
                DbBackend::Remote(Arc::new(HranaTransport {
                    kind: TransportKind::Cluster {
                        urls,
                        primary_idx: AtomicUsize::new(0),
                        replica_rr: AtomicUsize::new(0),
                        read_preference,
                    },
                    token,
                    database,
                }))
            }
        };
        Ok(Self { inner })
    }

    /// Open a local SQLite proxy descriptor file (`RDBSQLITEPROXY01`) or route
    /// any path transparently through `RDB_SQLITE_SERVER` (`11-4`).
    pub fn open_sqlite_proxy(path: impl AsRef<Path>) -> Result<Self, RdbError> {
        let p = path.as_ref();
        let token = std::env::var("RDB_AUTH_TOKEN")
            .or_else(|_| std::env::var("RDB_SQLITE_TOKEN"))
            .unwrap_or_default();
        if let Ok(raw) = std::fs::read_to_string(p) {
            if let Some(body) = raw.strip_prefix("RDBSQLITEPROXY01\n") {
                let v: serde_json::Value = serde_json::from_str(body.trim())
                    .map_err(|e| RdbError::InvalidArgument(format!("bad proxy descriptor: {e}")))?;
                let ep_str = v["endpoint"]
                    .as_str()
                    .ok_or_else(|| RdbError::InvalidArgument("proxy missing endpoint".into()))?;
                let db_id = v["database_id"].as_str().map(str::to_string);
                let ep = crate::endpoint::parse_database_url(
                    ep_str,
                    &token,
                    crate::endpoint::ReadPreference::Primary,
                )?;
                return Self::open_with_database(ep, db_id);
            }
        }
        if let Ok(srv) = std::env::var("RDB_SQLITE_SERVER") {
            if !srv.trim().is_empty() {
                let ep = crate::endpoint::parse_database_url(
                    &srv,
                    &token,
                    crate::endpoint::ReadPreference::Primary,
                )?;
                let mut h: u64 = 0xcbf29ce484222325;
                for b in p.to_string_lossy().as_bytes() {
                    h ^= u64::from(*b);
                    h = h.wrapping_mul(0x100000001b3);
                }
                let db_id = format!("proxy_{h:016x}");
                return Self::open_with_database(ep, Some(db_id));
            }
        }
        Self::open_local(p)
    }

    /// Ergonomic local embedded database open (`Builder::new_local` equivalent).
    pub fn open_local(path: impl AsRef<Path>) -> Result<Self, RdbError> {
        Self::open(RdbEndpoint::Embedded {
            path: path.as_ref().to_path_buf(),
            read_only: false,
        })
    }

    /// Open an existing local embedded database in read-only secondary mode.
    pub fn open_local_readonly(path: impl AsRef<Path>) -> Result<Self, RdbError> {
        Self::open(RdbEndpoint::Embedded {
            path: path.as_ref().to_path_buf(),
            read_only: true,
        })
    }

    /// Open an ephemeral in-memory-lifecycle embedded database.
    pub fn open_memory() -> Result<Self, RdbError> {
        Self::open(RdbEndpoint::Memory)
    }

    /// Open a local embedded database with an explicit WAL [`rdb::store::SyncMode`] (`10-5` T17).
    pub fn open_local_with_sync(
        path: impl AsRef<Path>,
        sync_mode: rdb::store::SyncMode,
    ) -> Result<Self, RdbError> {
        let opts = EmbeddedOpts {
            synchronous: sync_mode,
            ..Default::default()
        };
        Ok(Self {
            inner: DbBackend::Embedded(EmbeddedDb::open(path, opts)?),
        })
    }

    /// True when backed by an in-process [`EmbeddedDb`] (vs remote UDS/Cluster Hrana).
    pub fn is_embedded(&self) -> bool {
        matches!(self.inner, DbBackend::Embedded(_))
    }

    /// Open using `RDB_DATABASE_URL` (falling back to `TURSO_DATABASE_URL`).
    pub fn open_from_env() -> Result<Self, RdbError> {
        Self::open(from_env()?)
    }

    /// Create an independent [`RdbConnection`] with its own MVCC session.
    pub fn connect(&self) -> Result<RdbConnection, RdbError> {
        let inner = match &self.inner {
            DbBackend::Embedded(db) => ConnBackend::Embedded(db.connect()),
            DbBackend::Remote(rt) => ConnBackend::Remote {
                transport: Arc::clone(rt),
                baton: Arc::new(Mutex::new(None)),
                pragmas: Arc::new(Mutex::new(Vec::new())),
                last_insert_id: AtomicI64::new(0),
                last_changes: AtomicU64::new(0),
                in_tx: AtomicBool::new(false),
            },
        };
        Ok(RdbConnection { inner })
    }

    /// Bind an in-process `0600` Hrana Unix Domain Socket backed by this Embedded database.
    #[cfg(unix)]
    pub fn serve_unix_socket(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<rdb::embedded::UdsServerGuard, RdbError> {
        match &self.inner {
            DbBackend::Embedded(db) => db.serve_unix_socket(path).map_err(Into::into),
            DbBackend::Remote(_) => Err(RdbError::InvalidArgument(
                "serve_unix_socket is only supported on local Embedded databases".into(),
            )),
        }
    }

    /// Create an online consistent hot-backup checkpoint (Embedded mode).
    pub fn hot_backup_to(&self, dest: impl AsRef<Path>) -> Result<BackupInfo, RdbError> {
        match &self.inner {
            DbBackend::Embedded(db) => db
                .hot_backup_to(dest)
                .map(BackupInfo::from)
                .map_err(Into::into),
            DbBackend::Remote(_) => Err(RdbError::InvalidArgument(
                "hot_backup_to is only supported on local Embedded databases".into(),
            )),
        }
    }
}

/// Independent SQL connection over Embedded, UnixSocket, or Cluster mode.
pub struct RdbConnection {
    inner: ConnBackend,
}

enum ConnBackend {
    Embedded(EmbeddedConn),
    Remote {
        transport: Arc<HranaTransport>,
        baton: Arc<Mutex<Option<String>>>,
        pragmas: Arc<Mutex<Vec<String>>>,
        last_insert_id: AtomicI64,
        last_changes: AtomicU64,
        in_tx: AtomicBool,
    },
}

impl RdbConnection {
    /// Execute a DML/DDL statement with positional parameters.
    pub async fn execute(&self, sql: &str, params: impl IntoParams) -> Result<u64, RdbError> {
        let p = params.into_params();
        match &self.inner {
            ConnBackend::Embedded(c) => {
                let ev: Vec<EmbeddedValue> = p.iter().map(to_embedded_value).collect();
                c.execute(sql, &ev).await.map_err(Into::into)
            }
            ConnBackend::Remote {
                transport,
                baton,
                pragmas,
                last_insert_id,
                last_changes,
                in_tx,
            } => {
                let mut guard = baton.lock().await;
                let trimmed = sql.trim_start();
                let head = trimmed.split_whitespace().next().unwrap_or("");
                let is_begin = head.eq_ignore_ascii_case("begin");
                let is_end =
                    head.eq_ignore_ascii_case("commit") || head.eq_ignore_ascii_case("rollback");
                let is_pragma = head.eq_ignore_ascii_case("pragma");
                let was_in_tx = in_tx.load(Ordering::Relaxed);
                let had_baton = guard.is_some();
                let keep_open = if is_end {
                    !pragmas.lock().await.is_empty()
                } else {
                    had_baton || is_begin || is_pragma
                };
                let out = match hrana_execute(transport, guard.as_deref(), keep_open, sql, &p).await
                {
                    Ok(v) => v,
                    Err(err) if is_stream_lost(&err) => {
                        if !was_in_tx && (had_baton || is_begin || is_pragma) {
                            reset_and_replay_pragmas(transport, &mut guard, pragmas).await?;
                            let retry_keep = guard.is_some() || is_begin || is_pragma;
                            hrana_execute(transport, guard.as_deref(), retry_keep, sql, &p).await?
                        } else {
                            *guard = None;
                            in_tx.store(false, Ordering::Relaxed);
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                };
                *guard = out.baton;
                if is_pragma && trimmed.contains('=') {
                    let mut saved = pragmas.lock().await;
                    let norm = trimmed.trim_end_matches(';').trim().to_string();
                    if !saved.iter().any(|s| s.eq_ignore_ascii_case(&norm)) {
                        saved.push(norm);
                    }
                }
                if is_begin {
                    in_tx.store(true, Ordering::Relaxed);
                } else if is_end {
                    in_tx.store(false, Ordering::Relaxed);
                }
                if let Some(id) = out.last_insert_rowid {
                    last_insert_id.store(id, Ordering::Relaxed);
                }
                last_changes.store(out.affected, Ordering::Relaxed);
                Ok(out.affected)
            }
        }
    }

    /// Execute multiple parameterized statements in ONE Hrana `/v2/pipeline` RTT
    /// (or sequentially on an embedded connection) (`10-4` T14).
    pub async fn execute_pipeline(
        &self,
        stmts: &[(&str, Vec<RdbValue>)],
    ) -> Result<Vec<PipelineStmtResult>, RdbError> {
        if stmts.is_empty() {
            return Ok(Vec::new());
        }
        match &self.inner {
            ConnBackend::Embedded(c) => {
                let mut out = Vec::with_capacity(stmts.len());
                for (sql, params) in stmts {
                    let ev: Vec<EmbeddedValue> = params.iter().map(to_embedded_value).collect();
                    let first = sql.split_whitespace().next().unwrap_or("");
                    if first.eq_ignore_ascii_case("SELECT")
                        || first.eq_ignore_ascii_case("PRAGMA")
                        || first.eq_ignore_ascii_case("SHOW")
                        || first.eq_ignore_ascii_case("EXPLAIN")
                        || first.eq_ignore_ascii_case("WITH")
                    {
                        let rows = c.query(sql, &ev).await.map(RdbRows::from)?;
                        out.push(PipelineStmtResult {
                            rows,
                            affected: c.changes(),
                            last_insert_rowid: None,
                        });
                    } else {
                        let affected = c.execute(sql, &ev).await?;
                        let lid = c.last_insert_rowid();
                        out.push(PipelineStmtResult {
                            rows: RdbRows {
                                columns: Vec::new(),
                                rows: Vec::new(),
                                cursor: 0,
                            },
                            affected,
                            last_insert_rowid: (lid > 0).then_some(lid),
                        });
                    }
                }
                Ok(out)
            }
            ConnBackend::Remote {
                transport,
                baton,
                pragmas,
                last_insert_id,
                last_changes,
                in_tx,
            } => {
                let mut guard = baton.lock().await;
                let was_in_tx = in_tx.load(Ordering::Relaxed);
                let had_baton = guard.is_some();
                let mut next_in_tx = was_in_tx;
                let mut has_pragma = false;
                for (sql, _) in stmts {
                    let head = sql.split_whitespace().next().unwrap_or("");
                    if head.eq_ignore_ascii_case("begin") {
                        next_in_tx = true;
                    } else if head.eq_ignore_ascii_case("commit")
                        || head.eq_ignore_ascii_case("rollback")
                    {
                        next_in_tx = false;
                    } else if head.eq_ignore_ascii_case("pragma") {
                        has_pragma = true;
                    }
                }
                let saved_pragmas_non_empty = !pragmas.lock().await.is_empty();
                let keep_open = next_in_tx || has_pragma || saved_pragmas_non_empty;
                let out =
                    match hrana_execute_pipeline(transport, guard.as_deref(), keep_open, stmts)
                        .await
                    {
                        Ok(v) => v,
                        Err(err) if is_stream_lost(&err) => {
                            if !was_in_tx && had_baton {
                                reset_and_replay_pragmas(transport, &mut guard, pragmas).await?;
                                let retry_keep = next_in_tx || has_pragma || guard.is_some();
                                hrana_execute_pipeline(
                                    transport,
                                    guard.as_deref(),
                                    retry_keep,
                                    stmts,
                                )
                                .await?
                            } else {
                                *guard = None;
                                in_tx.store(false, Ordering::Relaxed);
                                return Err(err);
                            }
                        }
                        Err(err) => return Err(err),
                    };
                *guard = out.baton;
                in_tx.store(next_in_tx, Ordering::Relaxed);
                if has_pragma {
                    let mut saved = pragmas.lock().await;
                    for (sql, _) in stmts {
                        let trimmed = sql.trim_start();
                        let head = trimmed.split_whitespace().next().unwrap_or("");
                        if head.eq_ignore_ascii_case("pragma") && trimmed.contains('=') {
                            let norm = trimmed.trim_end_matches(';').trim().to_string();
                            if !saved.iter().any(|s| s.eq_ignore_ascii_case(&norm)) {
                                saved.push(norm);
                            }
                        }
                    }
                }
                if let Some(last) = out.results.last() {
                    if let Some(id) = last.last_insert_rowid {
                        last_insert_id.store(id, Ordering::Relaxed);
                    }
                    last_changes.store(last.affected, Ordering::Relaxed);
                }
                Ok(out.results)
            }
        }
    }

    /// Bulk-insert pre-typed rows directly into `table` (`10-5` T17):
    /// uses zero-parse `EmbeddedConn::bulk_insert_rows` on Embedded targets,
    /// and multi-row chunks on Remote Hrana targets.
    pub async fn bulk_insert_rows(
        &self,
        table: &str,
        cols: &[String],
        rows: Vec<Vec<RdbValue>>,
    ) -> Result<u64, RdbError> {
        if rows.is_empty() {
            return Ok(0);
        }
        match &self.inner {
            ConnBackend::Embedded(c) => {
                let ev: Vec<Vec<EmbeddedValue>> = rows
                    .into_iter()
                    .map(|r| r.iter().map(to_embedded_value).collect())
                    .collect();
                c.bulk_insert_rows(table, cols, ev)
                    .await
                    .map_err(Into::into)
            }
            ConnBackend::Remote { .. } => {
                let cols_sql = cols
                    .iter()
                    .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(", ");
                let tbl_q = format!("\"{}\"", table.replace('"', "\"\""));
                let row_ph = format!("({})", vec!["?"; cols.len()].join(", "));
                let mut total = 0u64;
                for chunk in rows.chunks(250) {
                    let values_clause = vec![row_ph.as_str(); chunk.len()].join(", ");
                    let sql = format!("INSERT INTO {tbl_q} ({cols_sql}) VALUES {values_clause}");
                    let mut params = Vec::with_capacity(chunk.len() * cols.len());
                    for r in chunk {
                        params.extend(r.iter().cloned());
                    }
                    total += self.execute(&sql, params).await?;
                }
                Ok(total)
            }
        }
    }

    /// Execute a semicolon-separated SQL batch.
    pub async fn execute_batch(&self, sql: &str) -> Result<(), RdbError> {
        match &self.inner {
            ConnBackend::Embedded(c) => c.execute_batch(sql).await.map_err(Into::into),
            ConnBackend::Remote {
                transport,
                baton,
                pragmas,
                in_tx,
                ..
            } => {
                let mut guard = baton.lock().await;
                let was_in_tx = in_tx.load(Ordering::Relaxed);
                let had_baton = guard.is_some();
                let next = match hrana_sequence(transport, guard.as_deref(), had_baton, sql).await {
                    Ok(v) => v,
                    Err(err) if is_stream_lost(&err) => {
                        if !was_in_tx && had_baton {
                            reset_and_replay_pragmas(transport, &mut guard, pragmas).await?;
                            let retry_keep = guard.is_some();
                            hrana_sequence(transport, guard.as_deref(), retry_keep, sql).await?
                        } else {
                            *guard = None;
                            in_tx.store(false, Ordering::Relaxed);
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                };
                *guard = next;
                Ok(())
            }
        }
    }

    /// Execute a row-producing query.
    pub async fn query(&self, sql: &str, params: impl IntoParams) -> Result<RdbRows, RdbError> {
        let p = params.into_params();
        match &self.inner {
            ConnBackend::Embedded(c) => {
                let ev: Vec<EmbeddedValue> = p.iter().map(to_embedded_value).collect();
                c.query(sql, &ev)
                    .await
                    .map(RdbRows::from)
                    .map_err(Into::into)
            }
            ConnBackend::Remote {
                transport,
                baton,
                pragmas,
                last_insert_id,
                last_changes,
                in_tx,
            } => {
                let mut guard = baton.lock().await;
                let was_in_tx = in_tx.load(Ordering::Relaxed);
                let had_baton = guard.is_some();
                let out = match hrana_execute(transport, guard.as_deref(), had_baton, sql, &p).await
                {
                    Ok(v) => v,
                    Err(err) if is_stream_lost(&err) => {
                        if !was_in_tx && had_baton {
                            reset_and_replay_pragmas(transport, &mut guard, pragmas).await?;
                            let retry_keep = guard.is_some();
                            hrana_execute(transport, guard.as_deref(), retry_keep, sql, &p).await?
                        } else {
                            *guard = None;
                            in_tx.store(false, Ordering::Relaxed);
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                };
                *guard = out.baton;
                if let Some(id) = out.last_insert_rowid {
                    last_insert_id.store(id, Ordering::Relaxed);
                }
                last_changes.store(out.affected, Ordering::Relaxed);
                Ok(out.rows)
            }
        }
    }

    /// Execute a query and return its first row.
    pub async fn query_row(&self, sql: &str, params: impl IntoParams) -> Result<RdbRow, RdbError> {
        let mut rows = self.query(sql, params).await?;
        rows.next_row().ok_or(RdbError::QueryReturnedNoRows)
    }

    pub async fn transaction(&self) -> Result<RdbTransaction<'_>, RdbError> {
        self.transaction_with_behavior(TransactionBehavior::Deferred)
            .await
    }

    pub async fn transaction_with_behavior(
        &self,
        behavior: TransactionBehavior,
    ) -> Result<RdbTransaction<'_>, RdbError> {
        let begin_sql = match behavior {
            TransactionBehavior::Deferred => "BEGIN",
            TransactionBehavior::Immediate => "BEGIN IMMEDIATE",
            TransactionBehavior::Exclusive => "BEGIN EXCLUSIVE",
            TransactionBehavior::Concurrent => "BEGIN CONCURRENT",
        };
        match &self.inner {
            ConnBackend::Embedded(c) => {
                c.execute(begin_sql, &[]).await?;
            }
            ConnBackend::Remote {
                transport,
                baton,
                pragmas,
                in_tx,
                ..
            } => {
                let mut guard = baton.lock().await;
                let had_baton = guard.is_some();
                let out = match hrana_execute(transport, guard.as_deref(), true, begin_sql, &[])
                    .await
                {
                    Ok(v) => v,
                    Err(err)
                        if is_stream_lost(&err) && had_baton && !in_tx.load(Ordering::Relaxed) =>
                    {
                        reset_and_replay_pragmas(transport, &mut guard, pragmas).await?;
                        hrana_execute(transport, guard.as_deref(), true, begin_sql, &[]).await?
                    }
                    Err(err) => {
                        if is_stream_lost(&err) {
                            *guard = None;
                            in_tx.store(false, Ordering::Relaxed);
                        }
                        return Err(err);
                    }
                };
                *guard = out.baton;
                in_tx.store(true, Ordering::Relaxed);
            }
        }
        Ok(RdbTransaction {
            conn: self,
            finished: false,
        })
    }

    pub fn last_insert_rowid(&self) -> i64 {
        match &self.inner {
            ConnBackend::Embedded(c) => c.last_insert_rowid(),
            ConnBackend::Remote { last_insert_id, .. } => last_insert_id.load(Ordering::Relaxed),
        }
    }

    /// True when this connection has no active explicit transaction.
    pub fn is_autocommit(&self) -> bool {
        match &self.inner {
            ConnBackend::Embedded(c) => c.is_autocommit_sync(),
            ConnBackend::Remote { in_tx, .. } => !in_tx.load(Ordering::Relaxed),
        }
    }

    /// Best-effort synchronous rollback for RAII transaction drop guards.
    pub fn rollback_if_open_sync(&self) {
        match &self.inner {
            ConnBackend::Embedded(c) => c.rollback_if_open_sync(),
            ConnBackend::Remote {
                transport,
                baton,
                in_tx,
                ..
            } => close_remote_baton_best_effort(transport, baton, in_tx),
        }
    }

    /// Synchronously set SQLite `PRAGMA busy_timeout` (ms) on embedded connections.
    pub fn set_busy_timeout_ms(&self, ms: i64) {
        if let ConnBackend::Embedded(c) = &self.inner {
            c.set_busy_timeout_ms(ms);
        }
    }

    pub fn changes(&self) -> u64 {
        match &self.inner {
            ConnBackend::Embedded(c) => c.changes(),
            ConnBackend::Remote { last_changes, .. } => last_changes.load(Ordering::Relaxed),
        }
    }

    async fn end_remote_tx(&self, sql: &str) -> Result<(), RdbError> {
        if let ConnBackend::Remote {
            transport,
            baton,
            pragmas,
            in_tx,
            ..
        } = &self.inner
        {
            let mut guard = baton.lock().await;
            let cur = guard.take();
            in_tx.store(false, Ordering::Relaxed);
            let keep_open = !pragmas.lock().await.is_empty();
            let out = hrana_execute(transport, cur.as_deref(), keep_open, sql, &[]).await?;
            *guard = out.baton;
        }
        Ok(())
    }
}

/// Active explicit MVCC transaction across Embedded, UnixSocket, or Cluster mode.
/// Dropping without `commit()` rolls back uncommitted state cleanly.
pub struct RdbTransaction<'a> {
    conn: &'a RdbConnection,
    finished: bool,
}

impl Drop for RdbConnection {
    fn drop(&mut self) {
        if let ConnBackend::Remote {
            transport,
            baton,
            in_tx,
            ..
        } = &self.inner
        {
            close_remote_baton_best_effort(transport, baton, in_tx);
        }
    }
}

impl Drop for RdbTransaction<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.conn.rollback_if_open_sync();
    }
}

impl RdbTransaction<'_> {
    pub async fn execute(&self, sql: &str, params: impl IntoParams) -> Result<u64, RdbError> {
        self.conn.execute(sql, params).await
    }

    pub async fn execute_pipeline(
        &self,
        stmts: &[(&str, Vec<RdbValue>)],
    ) -> Result<Vec<PipelineStmtResult>, RdbError> {
        self.conn.execute_pipeline(stmts).await
    }

    pub async fn query(&self, sql: &str, params: impl IntoParams) -> Result<RdbRows, RdbError> {
        self.conn.query(sql, params).await
    }

    pub async fn query_row(&self, sql: &str, params: impl IntoParams) -> Result<RdbRow, RdbError> {
        self.conn.query_row(sql, params).await
    }

    pub async fn commit(mut self) -> Result<(), RdbError> {
        self.finished = true;
        match &self.conn.inner {
            ConnBackend::Embedded(c) => {
                c.execute("COMMIT", &[]).await?;
                Ok(())
            }
            ConnBackend::Remote { .. } => self.conn.end_remote_tx("COMMIT").await,
        }
    }

    pub async fn rollback(mut self) -> Result<(), RdbError> {
        self.finished = true;
        match &self.conn.inner {
            ConnBackend::Embedded(c) => {
                c.execute("ROLLBACK", &[]).await?;
                Ok(())
            }
            ConnBackend::Remote { .. } => self.conn.end_remote_tx("ROLLBACK").await,
        }
    }
}

fn is_stream_lost(err: &RdbError) -> bool {
    match err {
        RdbError::Io(_) => true,
        RdbError::Protocol(msg) => {
            msg.contains("STREAM_EXPIRED") || msg.contains("baton stream not found")
        }
        _ => false,
    }
}

async fn reset_and_replay_pragmas(
    transport: &HranaTransport,
    guard: &mut Option<String>,
    pragmas: &Mutex<Vec<String>>,
) -> Result<(), RdbError> {
    *guard = None;
    let saved = pragmas.lock().await.clone();
    for stmt in saved {
        let out = hrana_execute(transport, guard.as_deref(), true, &stmt, &[]).await?;
        *guard = out.baton;
    }
    Ok(())
}

fn close_remote_baton_best_effort(
    transport: &Arc<HranaTransport>,
    baton: &Arc<Mutex<Option<String>>>,
    in_tx: &AtomicBool,
) {
    in_tx.store(false, Ordering::Relaxed);
    if let Ok(mut guard) = baton.try_lock() {
        if let Some(tok) = guard.take() {
            let rt = Arc::clone(transport);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    hrana_close_baton(&rt, &tok).await;
                });
            }
        }
    }
}
