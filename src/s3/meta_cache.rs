//! Bounded `DashMap` metadata cache for S3 objects (`15-3`).
//!
//! Caches parsed [`ObjectMeta`] keyed by `(store_root, bucket, key)` alongside
//! the sidecar file's nanosecond mtime. Lookups validate the sidecar via a
//! single kernel `lstat` (`symlink_metadata`) with zero file open/read/JSON
//! parse, so external deletion or modification of `.s3meta.json` degrades
//! cleanly while steady-state `HEAD` and `GET` hit memory in < 1us.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use dashmap::{DashMap, DashSet};

use super::object::{object_path, sidecar_path, ObjectMeta, ObjectStore};

const MAX_CACHE_ENTRIES: usize = 16_384;

#[derive(Hash, PartialEq, Eq, Clone)]
struct MetaKey {
    root: PathBuf,
    bucket: String,
    key: String,
}

#[derive(Clone)]
struct CachedMeta {
    meta: ObjectMeta,
    sidecar_mtime_ns: i128,
}

fn cache() -> &'static DashMap<MetaKey, CachedMeta> {
    static MAP: OnceLock<DashMap<MetaKey, CachedMeta>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

/// Extract nanosecond mtime from filesystem metadata (0 if unavailable).
#[inline]
pub(crate) fn mtime_ns(md: &fs::Metadata) -> i128 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// Lookup cached [`ObjectMeta`] verified against current sidecar `lstat` mtime.
/// Returns `None` on miss or if the sidecar was removed/changed externally.
pub(crate) fn get(store: &ObjectStore, bucket: &str, key: &str) -> Option<ObjectMeta> {
    let mk = MetaKey {
        root: store.root.clone(),
        bucket: bucket.to_string(),
        key: key.to_string(),
    };
    let entry = cache().get(&mk)?;
    let cached = entry.value().clone();
    drop(entry);
    let obj_p = object_path(store, bucket, key)?;
    let sc_p = sidecar_path(&obj_p);
    match fs::symlink_metadata(&sc_p) {
        Ok(md) if md.file_type().is_file() && mtime_ns(&md) == cached.sidecar_mtime_ns => {
            Some(cached.meta)
        }
        _ => {
            cache().remove(&mk);
            None
        }
    }
}

/// Insert or refresh one object's cached metadata after `PUT` / `HEAD` / Multipart Complete.
pub(crate) fn put(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    meta: ObjectMeta,
    sidecar_mtime_ns: i128,
) {
    let map = cache();
    if map.len() >= MAX_CACHE_ENTRIES {
        if let Some(victim) = map.iter().next().map(|e| e.key().clone()) {
            map.remove(&victim);
        }
    }
    map.insert(
        MetaKey {
            root: store.root.clone(),
            bucket: bucket.to_string(),
            key: key.to_string(),
        },
        CachedMeta {
            meta,
            sidecar_mtime_ns,
        },
    );
}

/// Refresh cache directly from disk `dst` path (used after `object::commit`).
pub(crate) fn refresh_from_dst(store: &ObjectStore, bucket: &str, key: &str, dst: &Path) {
    let Ok(obj_md) = fs::symlink_metadata(dst) else {
        invalidate(store, bucket, key);
        return;
    };
    let sc = sidecar_path(dst);
    let Ok(sc_md) = fs::symlink_metadata(&sc) else {
        invalidate(store, bucket, key);
        return;
    };
    let Ok(raw) = fs::read(&sc) else {
        invalidate(store, bucket, key);
        return;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        invalidate(store, bucket, key);
        return;
    };
    let (Some(etag), Some(ct)) = (v["etag"].as_str(), v["content_type"].as_str()) else {
        invalidate(store, bucket, key);
        return;
    };
    let mtime_ms = obj_md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let meta = ObjectMeta {
        key: key.to_string(),
        size: obj_md.len(),
        etag: etag.to_string(),
        last_modified_ms: mtime_ms,
        content_type: ct.to_string(),
    };
    super::prefix_index::on_put(store, bucket, meta.clone());
    put(store, bucket, key, meta, mtime_ns(&sc_md));
}

/// Evict one object entry (called on `DELETE`).
pub(crate) fn invalidate(store: &ObjectStore, bucket: &str, key: &str) {
    cache().remove(&MetaKey {
        root: store.root.clone(),
        bucket: bucket.to_string(),
        key: key.to_string(),
    });
}

/// Evict all entries belonging to `(store, bucket)` (called on `delete_bucket`).
pub(crate) fn invalidate_bucket(store: &ObjectStore, bucket: &str) {
    let map = cache();
    let victims: Vec<MetaKey> = map
        .iter()
        .filter(|e| e.key().root == store.root && e.key().bucket == bucket)
        .map(|e| e.key().clone())
        .collect();
    for k in victims {
        map.remove(&k);
    }
    let bucket_dir = store.root.join(bucket);
    known_dirs().retain(|d| !d.starts_with(&bucket_dir));
}

fn known_dirs() -> &'static DashSet<PathBuf> {
    static DIRS: OnceLock<DashSet<PathBuf>> = OnceLock::new();
    DIRS.get_or_init(DashSet::new)
}

/// Fast cached `create_dir_all` avoiding redundant parent `stat` syscalls on
/// steady-state PUTs; cleared on `invalidate_bucket`.
pub fn ensure_dir_cached(dir: &Path) -> io::Result<()> {
    if known_dirs().contains(dir) {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    if known_dirs().len() < 4096 {
        known_dirs().insert(dir.to_path_buf());
    }
    Ok(())
}

struct DirSyncInner {
    queued_epoch: u64,
    synced_epoch: u64,
    syncing: bool,
    last_err: Option<String>,
}

struct DirSyncState {
    mu: Mutex<DirSyncInner>,
    cv: Condvar,
}

fn dir_sync_map() -> &'static DashMap<PathBuf, Arc<DirSyncState>> {
    static MAP: OnceLock<DashMap<PathBuf, Arc<DirSyncState>>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

/// Coalesced Leader-Follower directory `sync_all()` (`15-3`): guarantees every
/// caller returns strictly AFTER a `dir.sync_all()` that started strictly AFTER
/// the caller entered (preserving full crash durability), while collapsing
/// concurrent same-directory fsyncs into one ZIL/journal commit.
pub fn sync_dir_coalesced(dir: &Path) -> io::Result<()> {
    let state = {
        let map = dir_sync_map();
        if let Some(s) = map.get(dir) {
            Arc::clone(s.value())
        } else {
            if map.len() >= 1024 {
                map.clear();
            }
            let created = Arc::new(DirSyncState {
                mu: Mutex::new(DirSyncInner {
                    queued_epoch: 0,
                    synced_epoch: 0,
                    syncing: false,
                    last_err: None,
                }),
                cv: Condvar::new(),
            });
            Arc::clone(map.entry(dir.to_path_buf()).or_insert(created).value())
        }
    };

    let mut g = state.mu.lock().unwrap_or_else(|e| e.into_inner());
    g.queued_epoch += 1;
    let my_epoch = g.queued_epoch;
    loop {
        if g.synced_epoch >= my_epoch {
            return match &g.last_err {
                None => Ok(()),
                Some(msg) => Err(io::Error::other(msg.clone())),
            };
        }
        if !g.syncing {
            g.syncing = true;
            let flush_target = g.queued_epoch;
            drop(g);
            let res = File::open(dir).and_then(|f| f.sync_all());
            let err_msg = res.as_ref().err().map(|e| e.to_string());
            let mut g2 = state.mu.lock().unwrap_or_else(|e| e.into_inner());
            g2.synced_epoch = flush_target;
            g2.last_err = err_msg;
            g2.syncing = false;
            state.cv.notify_all();
            return res;
        }
        g = state.cv.wait(g).unwrap_or_else(|e| e.into_inner());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::s3::object;

    #[test]
    fn meta_cache_hits_and_detects_external_sidecar_removal() {
        let dir = tempfile::tempdir().unwrap();
        let store = object::open(dir.path()).unwrap();
        object::create_bucket(&store, "b1").unwrap();
        let meta = object::put_bytes_fast(&store, "b1", "k1", b"hello", "\"abc\"", "text/plain")
            .unwrap();
        assert_eq!(meta.etag, "\"abc\"");
        // Cache hit
        let hit = get(&store, "b1", "k1").expect("cache hit");
        assert_eq!(hit.etag, "\"abc\"");
        assert_eq!(hit.size, 5);
        // External removal of sidecar invalidates cache and degrades cleanly
        let p = object::object_path(&store, "b1", "k1").unwrap();
        fs::remove_file(sidecar_path(&p)).unwrap();
        assert!(get(&store, "b1", "k1").is_none());
        let degraded = object::head(&store, "b1", "k1").unwrap();
        assert_ne!(degraded.etag, "\"abc\"");
    }
}
