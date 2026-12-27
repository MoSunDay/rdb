//! Persistent background directory-fsync coalescer for `LocalExtentStore` (`27-1`).
//!
//! Overlaps `fsync(dir_fd)` for newly created `.ext` directory entries concurrently with
//! `fdatasync(file_fd)` so ZFS ZIL / ext4 journal coalesce both into ONE synchronous commit
//! while strictly preserving full POSIX `RPO=0` durability before returning `Ok`.

use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use super::types::{ExtentError, ExtentResult};

struct DirSyncState {
    requested_gen: u64,
    completed_gen: u64,
    last_err: Option<String>,
    stop: bool,
}

struct DirSyncInner {
    mu: Mutex<DirSyncState>,
    cv: Condvar,
}

/// Persistent per-store directory `fsync` worker with clean shutdown on `Drop`.
pub(crate) struct DirSyncer {
    inner: Arc<DirSyncInner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for DirSyncer {
    fn drop(&mut self) {
        {
            let mut st = self.inner.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stop = true;
            self.inner.cv.notify_all();
        }
        if let Some(h) = self.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            let _ = h.join();
        }
    }
}

/// Open a cached directory fd and spawn one lightweight coalescing `fsync(dir)` worker.
pub(crate) fn open_dir_syncer(root: &Path) -> ExtentResult<Arc<DirSyncer>> {
    let dir_file = File::open(root).map_err(|e| ExtentError::Io(e.to_string()))?;
    let inner = Arc::new(DirSyncInner {
        mu: Mutex::new(DirSyncState {
            requested_gen: 0,
            completed_gen: 0,
            last_err: None,
            stop: false,
        }),
        cv: Condvar::new(),
    });
    let worker_inner = Arc::clone(&inner);
    let handle = thread::Builder::new()
        .name("rdb-ext-dirsync".into())
        .spawn(move || {
            loop {
                let target = {
                    let mut st = worker_inner.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    while !st.stop && st.completed_gen >= st.requested_gen {
                        st = worker_inner.cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    if st.stop {
                        return;
                    }
                    st.requested_gen
                };
                let res = dir_file.sync_all();
                let mut st = worker_inner.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                st.last_err = res.err().map(|e| e.to_string());
                st.completed_gen = target;
                worker_inner.cv.notify_all();
            }
        })
        .map_err(|e| ExtentError::Io(e.to_string()))?;
    Ok(Arc::new(DirSyncer { inner, worker: Mutex::new(Some(handle)) }))
}

/// Request a directory `fsync` covering all `O_CREAT`/`unlink` operations completed so far.
pub(crate) fn trigger_dir_sync(syncer: &DirSyncer) -> u64 {
    let mut st = syncer.inner.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    st.requested_gen = st.requested_gen.saturating_add(1);
    let gen = st.requested_gen;
    syncer.inner.cv.notify_one();
    gen
}

/// Block until the directory `fsync` for `gen` has completed durably.
pub(crate) fn wait_dir_sync(syncer: &DirSyncer, gen: u64) -> ExtentResult<()> {
    let mut st = syncer.inner.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while st.completed_gen < gen && !st.stop {
        st = syncer.inner.cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    match &st.last_err {
        Some(e) => Err(ExtentError::Io(e.clone())),
        None => Ok(()),
    }
}
