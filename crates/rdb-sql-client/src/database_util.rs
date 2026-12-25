//! Database endpoint opening, proxy resolution, hot-backup, and stream recovery helpers (14-4).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use rdb::embedded::{EmbeddedDb, EmbeddedOpts};
use tokio::sync::Mutex;

use crate::database::{ConnBackend, DbBackend, RdbConnection, RdbDatabase};
use crate::endpoint::{from_env, BackupInfo, RdbEndpoint};
use crate::hrana_client::{hrana_close_baton, hrana_execute, HranaTransport, TransportKind};
use crate::types::RdbError;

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


pub(crate) fn is_stream_lost(err: &RdbError) -> bool {
    match err {
        RdbError::Io(_) => true,
        RdbError::Protocol(msg) => {
            msg.contains("STREAM_EXPIRED") || msg.contains("baton stream not found")
        }
        _ => false,
    }
}

pub(crate) async fn reset_and_replay_pragmas(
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

pub(crate) fn close_remote_baton_best_effort(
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
