//! Unified `Store` handle dispatching statically to `ORkv` (default in Stage 2
//! `06-1`) or optional `LegacyRocks` (`--features backend-rocksdb`).
//!
//! Preserves 100% of the legacy `store::rocksdb::*` function surface so upper
//! protocol layers stay unaffected while running natively on ORkv.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::storage_port::types::PortBackendKind;

#[cfg(not(any(feature = "backend-orkv", feature = "backend-rocksdb")))]
compile_error!(
    "at least one storage backend feature (`backend-orkv` or `backend-rocksdb`) must be enabled"
);

/// WAL durability policy mapping SQLite `PRAGMA synchronous` (`10-3` T10).
/// Defaults strictly to [`SyncMode::Full`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Strict per-commit WAL sync (`ORkv SyncPolicy::GroupCommitSync`, `PRAGMA synchronous = FULL`).
    #[default]
    Full,
    /// SQLite WAL `NORMAL` semantics (`ORkv SyncPolicy::PeriodicMs(100)`): crash-safe against process exit.
    Normal,
    /// Buffered WAL without fsync (`ORkv SyncPolicy::NoSync`, `PRAGMA synchronous = OFF`).
    Off,
}

impl SyncMode {
    #[inline]
    pub const fn from_pragma_level(level: i64) -> Self {
        match level {
            0 => Self::Off,
            1 => Self::Normal,
            _ => Self::Full,
        }
    }

    #[inline]
    pub const fn as_pragma_level(self) -> i64 {
        match self {
            Self::Off => 0,
            Self::Normal => 1,
            Self::Full => 2,
        }
    }
}

/// Unified storage handle: ORkv by default; optional RocksDB when `backend-rocksdb` is compiled.
pub enum Store {
    #[cfg(feature = "backend-orkv")]
    Orkv(super::orkv_store::OrkvStore),
    #[cfg(feature = "backend-rocksdb")]
    LegacyRocks(super::rocks_legacy::RocksStore),
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Store>();
};

/// Default compiled backend (`PortBackendKind::Orkv` whenever `backend-orkv` is enabled).
pub const fn default_backend_kind() -> PortBackendKind {
    #[cfg(feature = "backend-orkv")]
    {
        PortBackendKind::Orkv
    }
    #[cfg(all(not(feature = "backend-orkv"), feature = "backend-rocksdb"))]
    {
        PortBackendKind::LegacyRocks
    }
}

pub const fn default_backend_name() -> &'static str {
    match default_backend_kind() {
        PortBackendKind::Orkv => "orkv",
        PortBackendKind::LegacyRocks => "legacy_rocks",
    }
}

/// Open (or create) a store at `path` using the default backend (`ORkv`, strict `SyncMode::Full`).
pub fn open(path: &str) -> Result<Store, String> {
    open_with_backend(path, default_backend_kind())
}

/// Open (or create) a store at `path` with an explicit WAL [`SyncMode`] (`10-3` T10).
pub fn open_with_sync(path: &str, sync: SyncMode) -> Result<Store, String> {
    match default_backend_kind() {
        PortBackendKind::Orkv => {
            #[cfg(feature = "backend-orkv")]
            {
                super::orkv_store::open_with_sync(path, sync).map(Store::Orkv)
            }
            #[cfg(not(feature = "backend-orkv"))]
            {
                let _ = (path, sync);
                Err("backend-orkv feature is not compiled into this binary".to_string())
            }
        }
        PortBackendKind::LegacyRocks => {
            let _ = sync;
            open_with_backend(path, PortBackendKind::LegacyRocks)
        }
    }
}

/// Return the WAL [`SyncMode`] with which `store` was opened.
pub fn open_sync_mode(store: &Store) -> SyncMode {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::open_sync_mode(s),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(_) => SyncMode::Full,
    }
}

/// Open (or create) a store at `path` with an explicit backend selector.
pub fn open_with_backend(path: &str, kind: PortBackendKind) -> Result<Store, String> {
    match kind {
        PortBackendKind::Orkv => {
            #[cfg(feature = "backend-orkv")]
            {
                super::orkv_store::open(path).map(Store::Orkv)
            }
            #[cfg(not(feature = "backend-orkv"))]
            {
                let _ = path;
                Err("backend-orkv feature is not compiled into this binary".to_string())
            }
        }
        PortBackendKind::LegacyRocks => {
            #[cfg(feature = "backend-rocksdb")]
            {
                super::rocks_legacy::open(path).map(Store::LegacyRocks)
            }
            #[cfg(not(feature = "backend-rocksdb"))]
            {
                let _ = path;
                Err("backend-rocksdb feature is not compiled into this binary".to_string())
            }
        }
    }
}

/// Parse a CLI/config backend name (`"orkv"` / `"legacy_rocks"`) and open it.
pub fn open_named_backend(path: &str, name: &str) -> Result<Store, String> {
    match name {
        "" | "orkv" => open_with_backend(path, PortBackendKind::Orkv),
        "legacy_rocks" => open_with_backend(path, PortBackendKind::LegacyRocks),
        other => Err(format!(
            "unsupported storage backend '{other}' (expected orkv|legacy_rocks)"
        )),
    }
}

/// Open an existing store directory in read-only mode (does not acquire the exclusive writer lock).
pub fn open_read_only(path: &str) -> Result<Store, String> {
    #[cfg(feature = "backend-orkv")]
    {
        if is_orkv_dir(Path::new(path)) || !is_rocks_dir(Path::new(path)) {
            return super::orkv_store::open_read_only(path).map(Store::Orkv);
        }
    }
    #[cfg(feature = "backend-rocksdb")]
    {
        return super::rocks_legacy::open_read_only(path).map(Store::LegacyRocks);
    }
    #[allow(unreachable_code)]
    Err(format!(
        "cannot open {path} read-only: no matching backend compiled"
    ))
}

/// Open an existing store directory as a secondary reader able to catch up with a live writer.
pub fn open_secondary(path: &str, secondary_path: &str) -> Result<Store, String> {
    #[cfg(feature = "backend-orkv")]
    {
        if is_orkv_dir(Path::new(path)) || !is_rocks_dir(Path::new(path)) {
            let _ = secondary_path;
            return super::orkv_store::open_read_only(path).map(Store::Orkv);
        }
    }
    #[cfg(feature = "backend-rocksdb")]
    {
        return super::rocks_legacy::open_secondary(path, secondary_path).map(Store::LegacyRocks);
    }
    #[allow(unreachable_code)]
    Err(format!(
        "cannot open {path} secondary: no matching backend compiled"
    ))
}

#[cfg(feature = "backend-orkv")]
fn is_orkv_dir(p: &Path) -> bool {
    p.join("MANIFEST").is_file() || p.join("wal").is_dir()
}

#[cfg(feature = "backend-orkv")]
fn is_rocks_dir(p: &Path) -> bool {
    p.join("CURRENT").is_file()
}

/// Refresh a secondary reader from the primary writer's latest committed state.
pub fn try_catch_up(store: &Store) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::try_catch_up(s),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::try_catch_up(s),
    }
}

/// Explicitly close a store and release its file handles / locks.
pub fn close(store: Store) {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::close(s),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => drop(s),
    }
}

pub fn db_path(store: &Store) -> &Path {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::db_path(s),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::db_path(s),
    }
}

pub fn latest_sequence_number(store: &Store) -> u64 {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::latest_sequence_number(s),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::latest_sequence_number(s),
    }
}

pub fn backend_kind(store: &Store) -> PortBackendKind {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(_) => PortBackendKind::Orkv,
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(_) => PortBackendKind::LegacyRocks,
    }
}

pub fn backend_name(store: &Store) -> &'static str {
    match backend_kind(store) {
        PortBackendKind::Orkv => "orkv",
        PortBackendKind::LegacyRocks => "legacy_rocks",
    }
}

#[cfg(feature = "backend-orkv")]
pub fn as_orkv_db(store: &Store) -> Option<&orkv::OrkvDb> {
    match store {
        Store::Orkv(s) => super::orkv_store::inner_db(s),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(_) => None,
    }
}

/// Mirror Go's `filepath.Join(store_path, bind)`: join with `/` and clean
/// duplicate slashes / `.` / `..`.
pub fn data_path(store_path: &str, bind: &str) -> PathBuf {
    let raw = match (store_path.is_empty(), bind.is_empty()) {
        (true, true) => return PathBuf::new(),
        (true, false) => bind.to_string(),
        (false, true) => store_path.to_string(),
        (false, false) => format!("{}/{}", store_path, bind),
    };
    let abs = raw.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = String::new();
    if abs {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        out.push('.');
    }
    PathBuf::from(out)
}

pub fn get(store: &Store, prefix: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::get(s, prefix, key),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::get(s, prefix, key),
    }
}

pub fn set(store: &Store, prefix: &[u8], key: &[u8], val: &[u8]) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::set(s, prefix, key, val),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::set(s, prefix, key, val),
    }
}

pub fn del(store: &Store, prefix: &[u8], key: &[u8]) -> Result<bool, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::del(s, prefix, key),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::del(s, prefix, key),
    }
}

pub fn mget(store: &Store, prefix: &[u8], keys: &[Vec<u8>]) -> Vec<Vec<u8>> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::mget(s, prefix, keys),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::mget(s, prefix, keys),
    }
}

pub fn get_physical_bytes(
    store: &Store,
    physical: &[u8],
) -> Result<Option<bytes::Bytes>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::get_physical_bytes(s, physical),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::get_physical(s, physical)
            .map(|o| o.map(bytes::Bytes::from)),
    }
}

pub fn multi_get_physical_slices(
    store: &Store,
    keys: &[&[u8]],
) -> Result<Vec<Option<bytes::Bytes>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::multi_get_physical_slices(s, keys),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => {
            let owned: Vec<Vec<u8>> = keys.iter().map(|k| k.to_vec()).collect();
            super::rocks_legacy::multi_get_physical(s, &owned)
                .map(|v| v.into_iter().map(|o| o.map(bytes::Bytes::from)).collect())
        }
    }
}

pub fn multi_get_physical_bytes(
    store: &Store,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<bytes::Bytes>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::multi_get_physical_bytes(s, keys),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::multi_get_physical(s, keys)
            .map(|v| v.into_iter().map(|o| o.map(bytes::Bytes::from)).collect()),
    }
}

pub fn multi_get_physical_published_bytes(
    store: &Store,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<bytes::Bytes>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::multi_get_physical_published_bytes(s, keys),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::multi_get_physical(s, keys)
            .map(|v| v.into_iter().map(|o| o.map(bytes::Bytes::from)).collect()),
    }
}

pub fn multi_get_physical(store: &Store, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::multi_get_physical(s, keys),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::multi_get_physical(s, keys),
    }
}

pub fn mset(store: &Store, prefix: &[u8], pairs: &[Vec<u8>]) -> Result<(), String> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::mset(s, prefix, pairs),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::mset(s, prefix, pairs),
    }
}

pub async fn set_async(
    store: Arc<Store>,
    prefix: Vec<u8>,
    key: Vec<u8>,
    val: Vec<u8>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || set(&store, &prefix, &key, &val))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn del_async(store: Arc<Store>, prefix: Vec<u8>, key: Vec<u8>) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || del(&store, &prefix, &key))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn mset_async(
    store: Arc<Store>,
    prefix: Vec<u8>,
    pairs: Vec<Vec<u8>>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || mset(&store, &prefix, &pairs))
        .await
        .map_err(|e| e.to_string())?
}

pub fn size(store: &Store) -> u64 {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::size(s),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::size(s),
    }
}

/// Exclusive upper bound for prefix `b` (last byte `< 0xff` bumped by 1).
pub fn key_upper_bound(b: &[u8]) -> Option<Vec<u8>> {
    for i in (0..b.len()).rev() {
        if b[i] < 0xff {
            let mut upper = b[..=i].to_vec();
            upper[i] += 1;
            return Some(upper);
        }
    }
    None
}

pub fn iter_prefix(store: &Store, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => super::orkv_store::iter_prefix(s, prefix),
        #[cfg(feature = "backend-rocksdb")]
        Store::LegacyRocks(s) => super::rocks_legacy::iter_prefix(s, prefix),
    }
}

pub fn slot_prefix(slot: u16) -> Vec<u8> {
    format!("{slot}/").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_tmp() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = open(dir.path().to_str().unwrap()).expect("open");
        (dir, store)
    }

    #[test]
    fn get_set_del_roundtrip() {
        let (_dir, store) = open_tmp();
        let p = slot_prefix(7);
        assert_eq!(get(&store, &p, b"k"), Ok(None));
        set(&store, &p, b"k", b"v").unwrap();
        assert_eq!(get(&store, &p, b"k"), Ok(Some(b"v".to_vec())));
        assert_eq!(del(&store, &p, b"k"), Ok(true));
        assert_eq!(del(&store, &p, b"k"), Ok(false));
        assert_eq!(get(&store, &p, b"k"), Ok(None));
    }

    #[test]
    fn mget_mset_and_iter_prefix() {
        let (_dir, store) = open_tmp();
        let p = slot_prefix(12);
        mset(
            &store,
            &p,
            &[b"a".to_vec(), b"1".to_vec(), b"b".to_vec(), b"2".to_vec()],
        )
        .unwrap();
        assert_eq!(
            mget(
                &store,
                &p,
                &[b"a".to_vec(), b"miss".to_vec(), b"b".to_vec()]
            ),
            vec![b"1".to_vec(), Vec::new(), b"2".to_vec()]
        );
        let pairs = iter_prefix(&store, &p);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], (b"12/a".to_vec(), b"1".to_vec()));
        assert_eq!(pairs[1], (b"12/b".to_vec(), b"2".to_vec()));
    }

    #[test]
    fn key_upper_bound_cases() {
        assert_eq!(key_upper_bound(b"abc"), Some(b"abd".to_vec()));
        assert_eq!(key_upper_bound(&[0x01, 0xff]), Some(vec![0x02]));
        assert_eq!(key_upper_bound(&[0xff, 0xff]), None);
        assert_eq!(key_upper_bound(b""), None);
    }

    #[test]
    fn data_path_mirrors_go_filepath_join() {
        assert_eq!(
            data_path("/tmp/", "127.0.0.1:32681"),
            PathBuf::from("/tmp/127.0.0.1:32681")
        );
        assert_eq!(data_path("/tmp", "x"), PathBuf::from("/tmp/x"));
        assert_eq!(data_path("/tmp//", "x/"), PathBuf::from("/tmp/x"));
        assert_eq!(data_path("/tmp/a", ".."), PathBuf::from("/tmp"));
    }

    #[test]
    fn close_drops_store_and_reopens() {
        let (dir, store) = open_tmp();
        assert_eq!(backend_kind(&store), default_backend_kind());
        set(&store, b"70/", b"k", b"v").unwrap();
        close(store);
        let store2 = open(dir.path().to_str().unwrap()).expect("reopen");
        assert_eq!(get(&store2, b"70/", b"k"), Ok(Some(b"v".to_vec())));
    }
}
