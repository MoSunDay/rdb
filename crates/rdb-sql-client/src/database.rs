//! Unified multi-mode [`RdbDatabase`], [`RdbConnection`], and [`RdbTransaction`]
//! bridging `Embedded`/`Memory`, `UnixSocket`, and `Cluster` Hrana HTTP modes.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use rdb::embedded::{EmbeddedConn, EmbeddedDb, EmbeddedOpts, EmbeddedValue};
use tokio::sync::Mutex;

use crate::endpoint::{from_env, BackupInfo, RdbEndpoint, TransactionBehavior};
use crate::hrana_client::{
    hrana_close_baton, hrana_execute, hrana_sequence, HranaTransport, TransportKind,
};
use crate::types::{to_embedded_value, IntoParams, RdbError, RdbRow, RdbRows};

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
                }))
            }
        };
        Ok(Self { inner })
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
                let keep_open = guard.is_some() || is_begin || is_pragma;
                let out = hrana_execute(transport, guard.as_deref(), keep_open, sql, &p).await?;
                *guard = out.baton;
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

    /// Execute a semicolon-separated SQL batch.
    pub async fn execute_batch(&self, sql: &str) -> Result<(), RdbError> {
        match &self.inner {
            ConnBackend::Embedded(c) => c.execute_batch(sql).await.map_err(Into::into),
            ConnBackend::Remote {
                transport, baton, ..
            } => {
                let mut guard = baton.lock().await;
                let keep_open = guard.is_some();
                let next = hrana_sequence(transport, guard.as_deref(), keep_open, sql).await?;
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
                last_insert_id,
                last_changes,
                in_tx: _,
            } => {
                let mut guard = baton.lock().await;
                let keep_open = guard.is_some();
                let out = hrana_execute(transport, guard.as_deref(), keep_open, sql, &p).await?;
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
                in_tx,
                ..
            } => {
                let mut guard = baton.lock().await;
                let out = hrana_execute(transport, guard.as_deref(), true, begin_sql, &[]).await?;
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
                transport, baton, ..
            } => {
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
            transport, baton, ..
        } = &self.inner
        {
            let mut guard = baton.lock().await;
            let cur = guard.take();
            let out = hrana_execute(transport, cur.as_deref(), false, sql, &[]).await?;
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

impl Drop for RdbTransaction<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        match &self.conn.inner {
            ConnBackend::Embedded(c) => c.rollback_if_open_sync(),
            ConnBackend::Remote {
                transport, baton, ..
            } => {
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
        }
    }
}

impl RdbTransaction<'_> {
    pub async fn execute(&self, sql: &str, params: impl IntoParams) -> Result<u64, RdbError> {
        self.conn.execute(sql, params).await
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
