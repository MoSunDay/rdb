//! Pure-Rust embedded database handle (`EmbeddedDb`), opening modes (`open`,
//! `open_memory`, `open_reader`), durable local catalog hydration (zero Raft
//! threads), secondary reader catch-up, and online `hot_backup_to(dest)`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use crate::cluster_port::ClusterMode;
use crate::conf::Config;
use crate::ds;
use crate::lite;
use crate::monitor;
use crate::sql::tx;
use crate::state::{self, Mode, RaftState, Shared, EMBEDDED_CATALOG_PREFIX};
use crate::storage_port::keyspace::KeyspaceLayout;
use crate::storage_port::{from_legacy_store, tx_backup};
use crate::store;
use crate::topology;

use super::conn::EmbeddedConn;
use super::value::EmbeddedError;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration options for [`open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedOpts {
    pub read_only: bool,
    pub keyspace_layout: KeyspaceLayout,
    pub synchronous: store::SyncMode,
}

impl Default for EmbeddedOpts {
    fn default() -> Self {
        Self {
            read_only: false,
            keyspace_layout: KeyspaceLayout::OrderedNative,
            synchronous: store::SyncMode::Full,
        }
    }
}

/// RAII temporary directory guard for `open_memory()` and secondary reader logs.
struct TempDirGuard {
    path: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// In-process embedded `rdb` database handle (cloneable, `Send + Sync`).
/// Multiple concurrent [`EmbeddedConn`] handles spawned from one [`EmbeddedDb`]
/// execute independent MVCC snapshots and transactions in parallel.
#[derive(Clone)]
pub struct EmbeddedDb {
    pub(crate) shared: Arc<Shared>,
    pub(crate) read_only: bool,
    pub(crate) is_secondary: bool,
    _temp_dir: Option<Arc<TempDirGuard>>,
}

impl EmbeddedDb {
    /// Open or create a durable embedded database at `path`.
    pub fn open(path: impl AsRef<Path>, opts: EmbeddedOpts) -> Result<Self, EmbeddedError> {
        open(path, opts)
    }

    /// Open an ephemeral in-memory-lifecycle embedded database (cleaned on drop).
    pub fn open_memory() -> Result<Self, EmbeddedError> {
        open_memory()
    }

    /// Open an existing database in read-only secondary mode (coexists with a
    /// live writer process and catches up to committed writes automatically).
    pub fn open_reader(path: impl AsRef<Path>) -> Result<Self, EmbeddedError> {
        open_reader(path)
    }

    /// Create an independent connection with its own `SqlSession` and MVCC
    /// transaction slot (never serialized by a database-wide `tx_lock`).
    pub fn connect(&self) -> EmbeddedConn {
        EmbeddedConn::new(self.clone())
    }

    /// Refresh a secondary reader from the primary writer's latest commits.
    pub fn refresh_reader(&self) -> Result<(), EmbeddedError> {
        refresh_reader(self)
    }

    /// Create an online consistent hot-backup checkpoint at `dest` (includes
    /// rows, indexes, MVCC timestamp floor, and durable local SQL catalog).
    pub fn hot_backup_to(
        &self,
        dest: impl AsRef<Path>,
    ) -> Result<crate::storage_port::types::BackupSummary, EmbeddedError> {
        hot_backup_to(self, dest)
    }

    /// True if this handle was opened read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Borrow a clone of the underlying shared server state.
    pub fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Bind an in-process Hrana HTTP v2/v3 Unix Domain Socket (`0600`) backed by
    /// this embedded database so sibling OS processes can share concurrent MVCC
    /// read/write access to the exact same local database directory.
    #[cfg(unix)]
    pub fn serve_unix_socket(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<UdsServerGuard, EmbeddedError> {
        serve_unix_socket(self, path.as_ref())
    }
}

/// RAII guard for an embedded Hrana Unix Domain Socket listener; drains any
/// active in-flight UDS transactions briefly before aborting & unlinking.
#[cfg(unix)]
pub struct UdsServerGuard {
    path: PathBuf,
    rt: Arc<crate::sql::hrana::baton::HranaRuntime>,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for UdsServerGuard {
    fn drop(&mut self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            let conns = self.in_flight.load(Ordering::Acquire);
            let open_tx = self
                .rt
                .sessions
                .iter()
                .any(|entry| entry.value().sql_sess.txn.is_some());
            if conns == 0 && !open_tx {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
pub fn serve_unix_socket(db: &EmbeddedDb, path: &Path) -> Result<UdsServerGuard, EmbeddedError> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| EmbeddedError::Io(format!("mkdir {}: {e}", parent.display())))?;
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener = tokio::net::UnixListener::bind(path)
        .map_err(|e| EmbeddedError::Io(format!("bind uds {}: {e}", path.display())))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    let shared = Arc::clone(&db.shared);
    let rt = crate::sql::hrana::baton::create_runtime(1024, std::time::Duration::from_secs(300));
    let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rt_task = Arc::clone(&rt);
    let if_task = Arc::clone(&in_flight);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let sh = Arc::clone(&shared);
            let hrt = Arc::clone(&rt_task);
            let infl = Arc::clone(&if_task);
            infl.fetch_add(1, Ordering::AcqRel);
            tokio::spawn(async move {
                crate::sql::hrana::http::handle_stream(stream, sh, hrt, "unix".to_string()).await;
                infl.fetch_sub(1, Ordering::AcqRel);
            });
        }
    });
    Ok(UdsServerGuard {
        path: path.to_path_buf(),
        rt,
        in_flight,
        task,
    })
}

/// Open or create an embedded database at `path` (free-function entry point).
pub fn open(path: impl AsRef<Path>, opts: EmbeddedOpts) -> Result<EmbeddedDb, EmbeddedError> {
    if opts.read_only {
        return open_reader_with_layout(path, opts.keyspace_layout);
    }
    let dir = path.as_ref();
    std::fs::create_dir_all(dir)
        .map_err(|e| EmbeddedError::Io(format!("mkdir {}: {e}", dir.display())))?;
    let path_str = dir.to_string_lossy().into_owned();
    let st =
        Arc::new(store::open_with_sync(&path_str, opts.synchronous).map_err(EmbeddedError::Io)?);
    let shared = build_embedded_shared(st, &path_str, opts.keyspace_layout, false);
    Ok(EmbeddedDb {
        shared,
        read_only: false,
        is_secondary: false,
        _temp_dir: None,
    })
}

/// Open a temporary embedded database automatically cleaned on final drop.
pub fn open_memory() -> Result<EmbeddedDb, EmbeddedError> {
    let dir = unique_temp_dir("mem")?;
    let path_str = dir.path.to_string_lossy().into_owned();
    let st = Arc::new(store::open(&path_str).map_err(EmbeddedError::Io)?);
    let shared = build_embedded_shared(st, &path_str, KeyspaceLayout::OrderedNative, false);
    Ok(EmbeddedDb {
        shared,
        read_only: false,
        is_secondary: false,
        _temp_dir: Some(Arc::new(dir)),
    })
}

/// Open an existing embedded database directory in secondary read-only mode.
pub fn open_reader(path: impl AsRef<Path>) -> Result<EmbeddedDb, EmbeddedError> {
    open_reader_with_layout(path, KeyspaceLayout::OrderedNative)
}

fn open_reader_with_layout(
    path: impl AsRef<Path>,
    layout: KeyspaceLayout,
) -> Result<EmbeddedDb, EmbeddedError> {
    let dir = path.as_ref();
    let path_str = dir.to_string_lossy().into_owned();
    let sec_dir = unique_temp_dir("sec")?;
    let sec_str = sec_dir.path.to_string_lossy().into_owned();
    let (st, is_secondary) = match store::open_secondary(&path_str, &sec_str) {
        Ok(s) => {
            let _ = store::try_catch_up(&s);
            (Arc::new(s), true)
        }
        Err(_) => (
            Arc::new(store::open_read_only(&path_str).map_err(EmbeddedError::Io)?),
            false,
        ),
    };
    let shared = build_embedded_shared(st, &path_str, layout, true);
    Ok(EmbeddedDb {
        shared,
        read_only: true,
        is_secondary,
        _temp_dir: Some(Arc::new(sec_dir)),
    })
}

/// Pull latest primary writer commits into a secondary reader handle and
/// re-hydrate the SQL catalog and MVCC timestamp floor.
pub fn refresh_reader(db: &EmbeddedDb) -> Result<(), EmbeddedError> {
    if !db.is_secondary {
        return Ok(());
    }
    store::try_catch_up(&db.shared.store).map_err(EmbeddedError::Io)?;
    hydrate_catalog_and_floor(&db.shared.store, &db.shared.raft, &db.shared.sql_ts);
    Ok(())
}

/// Produce a self-contained consistent checkpoint copy of `db` at `dest`.
pub fn hot_backup_to(
    db: &EmbeddedDb,
    dest: impl AsRef<Path>,
) -> Result<crate::storage_port::types::BackupSummary, EmbeddedError> {
    let port = from_legacy_store(Arc::clone(&db.shared.store));
    tx_backup::create_checkpoint(&port, dest.as_ref()).map_err(|e| EmbeddedError::Io(e.to_string()))
}

fn build_embedded_shared(
    st: Arc<store::Store>,
    path_str: &str,
    layout: KeyspaceLayout,
    read_only: bool,
) -> Arc<Shared> {
    let conf = Config {
        store_path: path_str.to_string(),
        bind: "embedded".to_string(),
        raft_tcp_address: "embedded".to_string(),
        keyspace_layout: layout,
        cluster_mode: ClusterMode::Standalone,
        ..Default::default()
    };
    let mut raft = state::stub_raft(&conf);
    raft.is_leader = !read_only;
    raft.local_sink = (!read_only).then(|| Arc::clone(&st));
    let raft_lock = Arc::new(RwLock::new(raft));
    let oracle = Arc::new(tx::Oracle::new());
    hydrate_catalog_and_floor(&st, &raft_lock, &oracle);

    Arc::new(Shared {
        conf,
        mode: Mode::Normal,
        store: st,
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: raft_lock,
        monitor: Arc::new(monitor::new_collector()),
        latch: ds::latch::Latch::new(),
        wait_hub: ds::wait::WaitHub::new(),
        lite: Arc::new(lite::new_runtime()),
        sql_ts: oracle,
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
    })
}

fn hydrate_catalog_and_floor(st: &store::Store, raft: &RwLock<RaftState>, oracle: &tx::Oracle) {
    let floor = tx::floor::recover(st);
    if floor > 0 {
        oracle.advance_to(floor);
    }
    let entries = store::iter_prefix(st, EMBEDDED_CATALOG_PREFIX);
    let mut guard = raft
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (k, v) in entries {
        let logical = k.strip_prefix(EMBEDDED_CATALOG_PREFIX).unwrap_or(&k);
        if let (Ok(ks), Ok(vs)) = (std::str::from_utf8(logical), String::from_utf8(v)) {
            guard.kv.insert(ks.to_string(), vs);
        }
    }
}

fn unique_temp_dir(tag: &str) -> Result<TempDirGuard, EmbeddedError> {
    let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "rdb-embedded-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path)
        .map_err(|e| EmbeddedError::Io(format!("mkdir {}: {e}", path.display())))?;
    Ok(TempDirGuard { path })
}
