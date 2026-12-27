//! Sync + Async SQLite file proxy session (`SqliteFileProxy`) forwarding all
//! queries, transactions, bindings, PRAGMAs, and `VACUUM INTO` to `rdb` Server
//! (single-node ORkv or ORkv NativeCluster) via pooled Hrana HTTP/1.1 Keep-Alive.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

#[cfg(unix)]
use rdb_sql_client::hrana_bin_codec::SyncUdsRdbpConn;
#[cfg(unix)]
use rdb_sql_client::hrana_client::{hrana_execute_pipeline_sync_uds, hrana_execute_sync_uds};
use rdb_sql_client::hrana_client::{
    hrana_close_baton, hrana_drop_database, hrana_execute, hrana_execute_pipeline, HranaTransport,
    PipelineStmtResult, TransportKind,
};
use rdb_sql_client::{parse_database_url, RdbEndpoint, RdbError, RdbValue, ReadPreference};
use tokio::runtime::Runtime;

use crate::descriptor::{
    open_or_create_descriptor, remove_proxy_file, resolve_auth_token, ProxyDescriptor,
};
use crate::sql_lex::{is_mutating_sql, split_sql_statements};

fn is_dml_sql(sql: &str) -> bool {
    let mut s = sql.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map_or("", |(_, r)| r).trim_start();
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map_or("", |(_, r)| r).trim_start();
        } else {
            break;
        }
    }
    let kw: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    matches!(kw.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE")
}

fn sql_leading_keyword(sql: &str) -> String {
    let mut s = sql.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map_or("", |(_, r)| r).trim_start();
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map_or("", |(_, r)| r).trim_start();
        } else {
            break;
        }
    }
    s.chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

fn is_stale_baton_err(err: &RdbError) -> bool {
    match err {
        RdbError::Protocol(s) => {
            s.contains("STREAM_EXPIRED")
                || s.contains("BATON_INVALID")
                || s.contains("baton stream")
                || s.contains("invalid baton")
        }
        _ => false,
    }
}

static SHARED_RT: OnceLock<Runtime> = OnceLock::new();

fn proxy_runtime() -> &'static Runtime {
    SHARED_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("rdb-sqlite-proxy")
            .build()
            .expect("build rdb-sqlite-proxy tokio runtime")
    })
}

/// Materialized query output returned by [`SqliteFileProxy`].
#[derive(Debug, Clone)]
pub struct ProxyQueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<RdbValue>>,
    pub affected: u64,
    pub last_insert_rowid: Option<i64>,
}

/// File-backed SQLite proxy session forwarding transparently to `rdb` Server.
pub struct SqliteFileProxy {
    pub file_path: Option<PathBuf>,
    pub descriptor: ProxyDescriptor,
    pub read_only: bool,
    transport: Arc<HranaTransport>,
    #[cfg(unix)]
    sync_uds: Option<Arc<std::sync::Mutex<SyncUdsRdbpConn>>>,
    baton: std::sync::Mutex<Option<String>>,
    last_changes: AtomicU64,
    last_rowid: AtomicI64,
    busy_timeout_ms: AtomicU64,
    in_txn: std::sync::atomic::AtomicBool,
    closed: std::sync::atomic::AtomicBool,
}

impl SqliteFileProxy {
    /// Open or create a SQLite proxy handle using `RDB_SQLITE_SERVER` or an
    /// existing `RDBSQLITEPROXY01` file on disk.
    pub fn open(path: &str, read_only: bool, create_if_missing: bool) -> Result<Self, RdbError> {
        Self::open_with_server(path, None, read_only, create_if_missing)
    }

    /// Open or create a SQLite proxy handle with an explicit server endpoint override.
    pub fn open_with_server(
        path: &str,
        server_override: Option<&str>,
        read_only: bool,
        create_if_missing: bool,
    ) -> Result<Self, RdbError> {
        let (file_path, descriptor) =
            open_or_create_descriptor(path, server_override, create_if_missing && !read_only)?;
        let token = resolve_auth_token();
        let pref = match descriptor.read_preference.to_ascii_lowercase().as_str() {
            "prefer_replica" | "replica" => ReadPreference::PreferReplica,
            "replica_only" => ReadPreference::ReplicaOnly,
            _ => ReadPreference::Primary,
        };
        let ep = parse_database_url(&descriptor.endpoint, &token, pref)?;
        let transport = build_transport(ep, Some(descriptor.database_id.clone()))?;
        #[cfg(unix)]
        let sync_uds = match &transport.kind {
            TransportKind::Unix { path } => Some(Arc::new(std::sync::Mutex::new(
                SyncUdsRdbpConn::new(
                    path.clone(),
                    transport.token.clone(),
                    transport.database.clone(),
                ),
            ))),
            _ => None,
        };
        Ok(Self {
            file_path,
            descriptor,
            read_only,
            transport: Arc::new(transport),
            #[cfg(unix)]
            sync_uds,
            baton: std::sync::Mutex::new(None),
            last_changes: AtomicU64::new(0),
            last_rowid: AtomicI64::new(0),
            busy_timeout_ms: AtomicU64::new(5_000),
            in_txn: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn database_id(&self) -> &str {
        &self.descriptor.database_id
    }

    pub fn changes(&self) -> u64 {
        self.last_changes.load(Ordering::Relaxed)
    }

    pub fn last_insert_rowid(&self) -> i64 {
        self.last_rowid.load(Ordering::Relaxed)
    }

    pub fn set_busy_timeout_ms(&self, ms: u64) {
        self.busy_timeout_ms.store(ms, Ordering::Relaxed);
    }

    /// Async single parameterized statement execution over persistent Hrana baton.
    /// On `unix://`, shares the pinned `SyncUdsRdbpConn` with `execute_sync` (`18-1`)
    /// so mixed sync/async transactions never hit `400 BadBaton`.
    fn update_txn_state(&self, sql: &str) {
        match sql_leading_keyword(sql).as_str() {
            "BEGIN" => self.in_txn.store(true, Ordering::Release),
            "COMMIT" | "END" => self.in_txn.store(false, Ordering::Release),
            "ROLLBACK" if !sql.to_ascii_uppercase().contains(" TO ") => {
                self.in_txn.store(false, Ordering::Release);
            }
            _ => {}
        }
    }

    fn reset_stale_session(&self) -> bool {
        *self.baton.lock().unwrap_or_else(|e| e.into_inner()) = None;
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            uds_mu.lock().unwrap_or_else(|e| e.into_inner()).close_stream();
        }
        self.in_txn.swap(false, Ordering::AcqRel)
    }

    pub async fn execute_async(
        &self,
        sql: &str,
        params: &[RdbValue],
    ) -> Result<ProxyQueryResult, RdbError> {
        if self.read_only && is_mutating_sql(sql) {
            return Err(RdbError::Sql(
                "SQLITE_READONLY: attempt to write a readonly database".into(),
            ));
        }
        let cur_baton = self.baton.lock().unwrap_or_else(|e| e.into_inner()).clone();
        #[cfg(unix)]
        let out = if let Some(uds_mu) = &self.sync_uds {
            let uds = Arc::clone(uds_mu);
            let sql_owned = sql.to_string();
            let params_owned = params.to_vec();
            tokio::task::spawn_blocking(move || {
                let mut conn = uds.lock().unwrap_or_else(|e| e.into_inner());
                hrana_execute_sync_uds(&mut conn, cur_baton.as_deref(), true, &sql_owned, &params_owned)
            })
            .await
            .map_err(|e| RdbError::Io(format!("sync_uds execute join: {e}")))??
        } else {
            hrana_execute(&self.transport, cur_baton.as_deref(), true, sql, params).await?
        };
        #[cfg(not(unix))]
        let out = hrana_execute(&self.transport, cur_baton.as_deref(), true, sql, params).await?;
        *self.baton.lock().unwrap_or_else(|e| e.into_inner()) = out.baton;
        self.update_txn_state(sql);
        if is_dml_sql(sql) || out.affected > 0 {
            self.last_changes.store(out.affected, Ordering::Relaxed);
        }
        if let Some(id) = out.last_insert_rowid {
            if id != 0 {
                self.last_rowid.store(id, Ordering::Relaxed);
            }
        }
        Ok(ProxyQueryResult {
            columns: out.rows.columns,
            rows: out.rows.rows,
            affected: out.affected,
            last_insert_rowid: out.last_insert_rowid,
        })
    }

    /// Async single-RTT multi-statement pipeline execution.
    pub async fn execute_pipeline_async(
        &self,
        stmts: &[(&str, Vec<RdbValue>)],
    ) -> Result<Vec<PipelineStmtResult>, RdbError> {
        if self.read_only && stmts.iter().any(|(s, _)| is_mutating_sql(s)) {
            return Err(RdbError::Sql(
                "SQLITE_READONLY: attempt to write a readonly database".into(),
            ));
        }
        let cur_baton = self.baton.lock().unwrap_or_else(|e| e.into_inner()).clone();
        #[cfg(unix)]
        let out = if let Some(uds_mu) = &self.sync_uds {
            let uds = Arc::clone(uds_mu);
            let owned: Vec<(String, Vec<RdbValue>)> =
                stmts.iter().map(|(s, p)| ((*s).to_string(), p.clone())).collect();
            tokio::task::spawn_blocking(move || {
                let refs: Vec<(&str, Vec<RdbValue>)> =
                    owned.iter().map(|(s, p)| (s.as_str(), p.clone())).collect();
                let mut conn = uds.lock().unwrap_or_else(|e| e.into_inner());
                hrana_execute_pipeline_sync_uds(&mut conn, cur_baton.as_deref(), true, &refs)
            })
            .await
            .map_err(|e| RdbError::Io(format!("sync_uds pipeline join: {e}")))??
        } else {
            hrana_execute_pipeline(&self.transport, cur_baton.as_deref(), true, stmts).await?
        };
        #[cfg(not(unix))]
        let out = hrana_execute_pipeline(&self.transport, cur_baton.as_deref(), true, stmts).await?;
        *self.baton.lock().unwrap_or_else(|e| e.into_inner()) = out.baton;
        for ((stmt_sql, _), res) in stmts.iter().zip(&out.results) {
            if is_dml_sql(stmt_sql) || res.affected > 0 {
                self.last_changes.store(res.affected, Ordering::Relaxed);
            }
            if let Some(id) = res.last_insert_rowid {
                if id != 0 {
                    self.last_rowid.store(id, Ordering::Relaxed);
                }
            }
        }
        Ok(out.results)
    }

    /// Blocking single-statement execution (safe from sync Rust & C-ABI callers).
    /// Uses direct synchronous `RDBP` UnixSocket I/O when connected via `unix://` (`17-5`).
    pub fn execute_sync(
        &self,
        sql: &str,
        params: &[RdbValue],
    ) -> Result<ProxyQueryResult, RdbError> {
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            if self.read_only && is_mutating_sql(sql) {
                return Err(RdbError::Sql(
                    "SQLITE_READONLY: attempt to write a readonly database".into(),
                ));
            }
            let cur_baton = self.baton.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let first_res = {
                let mut conn = uds_mu.lock().unwrap_or_else(|e| e.into_inner());
                hrana_execute_sync_uds(&mut conn, cur_baton.as_deref(), true, sql, params)
            };
            let out = match first_res {
                Ok(ok) => ok,
                Err(err) if cur_baton.is_some() && is_stale_baton_err(&err) => {
                    if self.reset_stale_session() {
                        return Err(err);
                    }
                    let mut conn = uds_mu.lock().unwrap_or_else(|e| e.into_inner());
                    hrana_execute_sync_uds(&mut conn, None, true, sql, params)?
                }
                Err(err) => return Err(err),
            };
            *self.baton.lock().unwrap_or_else(|e| e.into_inner()) = out.baton;
            self.update_txn_state(sql);
            if is_dml_sql(sql) || out.affected > 0 {
                self.last_changes.store(out.affected, Ordering::Relaxed);
            }
            if let Some(id) = out.last_insert_rowid {
                if id != 0 {
                    self.last_rowid.store(id, Ordering::Relaxed);
                }
            }
            return Ok(ProxyQueryResult {
                columns: out.rows.columns,
                rows: out.rows.rows,
                affected: out.affected,
                last_insert_rowid: out.last_insert_rowid,
            });
        }
        proxy_runtime().block_on(self.execute_async(sql, params))
    }

    /// Blocking single-RTT multi-statement pipeline execution (`15-5`/`17-5`).
    pub fn execute_pipeline_sync(
        &self,
        stmts: &[(&str, Vec<RdbValue>)],
    ) -> Result<Vec<PipelineStmtResult>, RdbError> {
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            if self.read_only && stmts.iter().any(|(s, _)| is_mutating_sql(s)) {
                return Err(RdbError::Sql(
                    "SQLITE_READONLY: attempt to write a readonly database".into(),
                ));
            }
            let cur_baton = self.baton.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let first_res = {
                let mut conn = uds_mu.lock().unwrap_or_else(|e| e.into_inner());
                hrana_execute_pipeline_sync_uds(&mut conn, cur_baton.as_deref(), true, stmts)
            };
            let out = match first_res {
                Ok(ok) => ok,
                Err(err) if cur_baton.is_some() && is_stale_baton_err(&err) => {
                    if self.reset_stale_session() {
                        return Err(err);
                    }
                    let mut conn = uds_mu.lock().unwrap_or_else(|e| e.into_inner());
                    hrana_execute_pipeline_sync_uds(&mut conn, None, true, stmts)?
                }
                Err(err) => return Err(err),
            };
            *self.baton.lock().unwrap_or_else(|e| e.into_inner()) = out.baton;
            for (s, _) in stmts {
                self.update_txn_state(s);
            }
            for ((stmt_sql, _), res) in stmts.iter().zip(&out.results) {
                if is_dml_sql(stmt_sql) || res.affected > 0 {
                    self.last_changes.store(res.affected, Ordering::Relaxed);
                }
                if let Some(id) = res.last_insert_rowid {
                    if id != 0 {
                        self.last_rowid.store(id, Ordering::Relaxed);
                    }
                }
            }
            return Ok(out.results);
        }
        proxy_runtime().block_on(self.execute_pipeline_async(stmts))
    }

    /// Blocking multi-statement script execution (`;` separated, quote-aware).
    /// Automatically pipelines `>= 2` statements into single-RTT Hrana batches (`15-5`/`17-5`).
    pub fn execute_batch_sync(&self, script: &str) -> Result<Vec<ProxyQueryResult>, RdbError> {
        #[cfg(unix)]
        if self.sync_uds.is_some() {
            let stmts = split_sql_statements(script);
            if stmts.is_empty() {
                return Ok(Vec::new());
            }
            if stmts.len() == 1 {
                return Ok(vec![self.execute_sync(&stmts[0], &[])?]);
            }
            if self.read_only && stmts.iter().any(|s| is_mutating_sql(s)) {
                return Err(RdbError::Sql(
                    "SQLITE_READONLY: attempt to write a readonly database".into(),
                ));
            }
            const CHUNK: usize = 128;
            let mut out = Vec::with_capacity(stmts.len());
            for chunk in stmts.chunks(CHUNK) {
                let batch: Vec<(&str, Vec<RdbValue>)> =
                    chunk.iter().map(|s| (s.as_str(), Vec::new())).collect();
                let results = self.execute_pipeline_sync(&batch)?;
                for r in results {
                    out.push(ProxyQueryResult {
                        columns: r.rows.columns,
                        rows: r.rows.rows,
                        affected: r.affected,
                        last_insert_rowid: r.last_insert_rowid,
                    });
                }
            }
            return Ok(out);
        }
        proxy_runtime().block_on(self.execute_batch_async(script))
    }

    pub async fn execute_batch_async(
        &self,
        script: &str,
    ) -> Result<Vec<ProxyQueryResult>, RdbError> {
        let stmts = split_sql_statements(script);
        if stmts.is_empty() {
            return Ok(Vec::new());
        }
        if stmts.len() == 1 {
            return Ok(vec![self.execute_async(&stmts[0], &[]).await?]);
        }
        if self.read_only && stmts.iter().any(|s| is_mutating_sql(s)) {
            return Err(RdbError::Sql(
                "SQLITE_READONLY: attempt to write a readonly database".into(),
            ));
        }
        const CHUNK: usize = 128;
        let mut out = Vec::with_capacity(stmts.len());
        for chunk in stmts.chunks(CHUNK) {
            let batch: Vec<(&str, Vec<RdbValue>)> =
                chunk.iter().map(|s| (s.as_str(), Vec::new())).collect();
            let results = self.execute_pipeline_async(&batch).await?;
            for r in results {
                out.push(ProxyQueryResult {
                    columns: r.rows.columns,
                    rows: r.rows.rows,
                    affected: r.affected,
                    last_insert_rowid: r.last_insert_rowid,
                });
            }
        }
        Ok(out)
    }

    /// Logical `VACUUM INTO` snapshot into another proxy `.db` file on the same server.
    pub async fn vacuum_into_proxy_async(&self, dest_path: &Path) -> Result<usize, RdbError> {
        let dest = Self::open_with_server(
            &dest_path.to_string_lossy(),
            Some(&self.descriptor.endpoint),
            false,
            true,
        )?;
        let tables = self
            .execute_async(
                "SELECT name, sql FROM sqlite_master WHERE type = 'table'",
                &[],
            )
            .await?;
        let mut copied_rows = 0usize;
        for row in &tables.rows {
            let Some(RdbValue::Text(name)) = row.first() else {
                continue;
            };
            let Some(RdbValue::Text(ddl)) = row.get(1) else {
                continue;
            };
            if name.starts_with("sqlite_") {
                continue;
            }
            dest.execute_async(ddl, &[]).await?;
            let data = self
                .execute_async(&format!("SELECT * FROM \"{name}\""), &[])
                .await?;
            if data.rows.is_empty() {
                continue;
            }
            let placeholders = vec!["?"; data.columns.len()].join(", ");
            let ins = format!("INSERT INTO \"{name}\" VALUES ({placeholders})");
            let mut batch: Vec<(&str, Vec<RdbValue>)> = Vec::with_capacity(data.rows.len());
            for r in &data.rows {
                batch.push((ins.as_str(), r.clone()));
            }
            copied_rows += batch.len();
            dest.execute_pipeline_async(&batch).await?;
        }
        dest.close_async().await;
        Ok(copied_rows)
    }

    /// Explicitly close the remote Hrana baton (rolling back any uncommitted txn).
    pub async fn close_async(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let tok = self.baton.lock().unwrap_or_else(|e| e.into_inner()).take();
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            let uds = Arc::clone(uds_mu);
            let _ = tokio::task::spawn_blocking(move || {
                uds.lock().unwrap_or_else(|e| e.into_inner()).close_stream();
            })
            .await;
            if self.descriptor.ephemeral_memory {
                let _ = hrana_drop_database(&self.transport).await;
            }
            return;
        }
        if let Some(b) = tok {
            hrana_close_baton(&self.transport, &b).await;
        }
        if self.descriptor.ephemeral_memory {
            let _ = hrana_drop_database(&self.transport).await;
        }
    }

    pub fn close_sync(&self) {
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            if !self.descriptor.ephemeral_memory {
                if !self.closed.swap(true, Ordering::AcqRel) {
                    let _ = self.baton.lock().unwrap_or_else(|e| e.into_inner()).take();
                    uds_mu.lock().unwrap_or_else(|e| e.into_inner()).close_stream();
                }
                return;
            }
        }
        proxy_runtime().block_on(self.close_async());
    }

    /// Drop remote namespace tables on `rdb` Server and remove local proxy file.
    pub async fn drop_database_async(&self) -> Result<(), RdbError> {
        self.close_async().await;
        hrana_drop_database(&self.transport).await?;
        if let Some(ref p) = self.file_path {
            remove_proxy_file(p)?;
        }
        Ok(())
    }
}

impl Drop for SqliteFileProxy {
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut tok = self.baton.get_mut().unwrap_or_else(|e| e.into_inner()).take();
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            uds_mu.lock().unwrap_or_else(|e| e.into_inner()).close_stream();
            tok = None;
        }
        let transport = Arc::clone(&self.transport);
        let drop_mem = self.descriptor.ephemeral_memory;
        if tok.is_some() || drop_mem {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Some(b) = tok {
                        hrana_close_baton(&transport, &b).await;
                    }
                    if drop_mem {
                        let _ = hrana_drop_database(&transport).await;
                    }
                });
            } else {
                proxy_runtime().block_on(async move {
                    if let Some(b) = tok {
                        hrana_close_baton(&transport, &b).await;
                    }
                    if drop_mem {
                        let _ = hrana_drop_database(&transport).await;
                    }
                });
            }
        }
    }
}

fn build_transport(ep: RdbEndpoint, database: Option<String>) -> Result<HranaTransport, RdbError> {
    match ep {
        RdbEndpoint::UnixSocket { path, token } => Ok(HranaTransport {
            kind: TransportKind::Unix { path },
            token,
            database,
        }),
        RdbEndpoint::Cluster {
            urls,
            token,
            read_preference,
        } => Ok(HranaTransport {
            kind: TransportKind::Cluster {
                urls,
                primary_idx: std::sync::atomic::AtomicUsize::new(0),
                replica_rr: std::sync::atomic::AtomicUsize::new(0),
                read_preference,
            },
            token,
            database,
        }),
        _ => Err(RdbError::InvalidArgument(
            "sqlite proxy endpoint must be http://, https://, rdb://, libsql://, or unix://".into(),
        )),
    }
}

// Lexical SQL splitting & read-only guard live in `crate::sql_lex`.
