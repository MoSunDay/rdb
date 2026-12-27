//! Raft log store backed by ORkv (Stage 2 `06-1`, retiring legacy RocksDB).
//!
//! Layout under the data dir (`StorePath + "/" + Bind + "/raft"`):
//! ORkv column families `CF_MQ_META` (log entries keyed by big-endian u64 index)
//! and `CF_SYS` (vote, last-purged log id, committed log id, snapshot meta), plus
//! `snapshots/` holding at most one file, matching Go's `NewFileSnapshotStore(dir, 1)`.
#![allow(clippy::result_large_err)]

use std::fmt::Debug;
use std::fs;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use openraft::storage::{LogFlushed, LogState, RaftLogStorage};
use openraft::{
    AnyError, Entry, ErrorSubject, ErrorVerb, LogId, OptionalSend, RaftLogReader, SnapshotMeta,
    StorageError, StorageIOError, Vote,
};
use orkv::{
    default_orkv_config, open_orkv, orkv_config_with_sync, orkv_delete, orkv_delete_range,
    orkv_flush, orkv_get_vec, orkv_put, orkv_scan, orkv_write_batch, OrkvDb, SyncPolicy,
    CF_MQ_META, CF_SYS,
};
use orkv_lsm::{batch_delete_range, batch_put, new_write_batch};
use orkv_wal::wal_flush_buf;

use crate::rcache::{Node, NodeId, TypeConfig};

#[path = "store_snapshot.rs"]
mod store_snapshot;

pub use store_snapshot::StoredSnapshot;

type StorageResult<T> = Result<T, StorageError<NodeId>>;
type Meta = SnapshotMeta<NodeId, Node>;

const KEY_VOTE: &[u8] = b"vote";
const KEY_LAST_PURGED: &[u8] = b"last_purged_log_id";
const KEY_COMMITTED: &[u8] = b"committed_log_id";
const KEY_SNAPSHOT_META: &[u8] = b"snapshot_meta";

/// Raft log store. Cheap to clone: the ORkv handle is shared via `Arc`,
/// and a clone is what `RaftLogStorage::get_log_reader` hands out.
#[derive(Clone)]
pub struct LogStore {
    db: Arc<OrkvDb>,
    /// `<data_dir>/snapshots`; retention is 1, like the Go original.
    snapshot_dir: PathBuf,
    /// Serializes concurrent `save_snapshot` calls so `.tmp` staging and retention
    /// sweeps never race each other.
    pub(super) snap_mu: Arc<Mutex<()>>,
}

impl Debug for LogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogStore")
            .field("snapshot_dir", &self.snapshot_dir)
            .finish()
    }
}

/// Big-endian index encoding so key order matches log order.
fn id_to_bin(id: u64) -> [u8; 8] {
    id.to_be_bytes()
}

fn bin_to_id(buf: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[..8]);
    u64::from_be_bytes(b)
}

/// Wrap any error source into a storage IO error.
fn io_err(subject: ErrorSubject<NodeId>, verb: ErrorVerb, e: AnyError) -> StorageError<NodeId> {
    StorageError::IO {
        source: StorageIOError::new(subject, verb, e),
    }
}

/// Open (or create) the raft storage under `data_dir`.
pub fn open<P: AsRef<Path>>(data_dir: P) -> StorageResult<LogStore> {
    let data_dir = data_dir.as_ref();
    let cfg = orkv_config_with_sync(default_orkv_config(), SyncPolicy::NoSync);
    let db = open_orkv(data_dir, cfg)
        .map_err(|e| io_err(ErrorSubject::Store, ErrorVerb::Read, AnyError::new(&e)))?;

    let snapshot_dir = data_dir.join("snapshots");
    fs::create_dir_all(&snapshot_dir).map_err(|e| {
        io_err(
            ErrorSubject::Snapshot(None),
            ErrorVerb::Write,
            AnyError::new(&e),
        )
    })?;

    Ok(LogStore {
        db: Arc::new(db),
        snapshot_dir,
        snap_mu: Arc::new(Mutex::new(())),
    })
}

impl LogStore {
    /// Flush user-space WAL buffer to OS page cache (survives SIGKILL without
    /// blocking openraft heartbeats on per-entry fsync).
    fn flush_wal_os(&self, subject: ErrorSubject<NodeId>, verb: ErrorVerb) -> StorageResult<()> {
        wal_flush_buf(&self.db.lsm.wal).map_err(|e| io_err(subject, verb, AnyError::new(&e)))
    }

    /// Persist active MemTable/WAL durably for critical Raft state transitions
    /// (vote and snapshot meta).
    fn flush(&self, subject: ErrorSubject<NodeId>, verb: ErrorVerb) -> StorageResult<()> {
        orkv_flush(&self.db).map_err(|e| io_err(subject, verb, AnyError::new(&e)))?;
        Ok(())
    }

    /// Read a JSON value from the stable CF (`CF_SYS`).
    /// Corrupt JSON surfaces as `Err` (never silently downgraded to `Ok(None)`).
    fn get_cf_json<T: serde::de::DeserializeOwned>(
        &self,
        key: &[u8],
        err: impl FnOnce(AnyError) -> StorageError<NodeId>,
    ) -> StorageResult<Option<T>> {
        let val = match orkv_get_vec(&self.db, CF_SYS, key) {
            Err(e) => return Err(err(AnyError::new(&e))),
            Ok(None) => return Ok(None),
            Ok(Some(v)) => v,
        };
        serde_json::from_slice(&val)
            .map(Some)
            .map_err(|e| err(AnyError::new(&e)))
    }

    fn put_cf_json<T: serde::Serialize>(
        &self,
        key: &[u8],
        val: &T,
        err: impl FnOnce(&orkv::OrkvError) -> StorageIOError<NodeId>,
    ) -> StorageResult<()> {
        let bytes = serde_json::to_vec(val).map_err(|e| StorageIOError::write_state_machine(&e))?;
        orkv_put(&self.db, CF_SYS, key, &bytes).map_err(|e| err(&e))?;
        Ok(())
    }

    /// Write log entries atomically in a single ORkv `LsmWriteBatch`.
    fn append_(&self, entries: impl IntoIterator<Item = Entry<TypeConfig>>) -> StorageResult<()> {
        let mut batch = new_write_batch();
        let mut count = 0usize;
        for entry in entries {
            let bytes = serde_json::to_vec(&entry).map_err(|e| StorageIOError::write_logs(&e))?;
            batch_put(
                &mut batch,
                CF_MQ_META,
                id_to_bin(entry.log_id.index).to_vec(),
                Bytes::from(bytes),
            );
            count += 1;
        }
        if count == 0 {
            return Ok(());
        }
        orkv_write_batch(&self.db, batch, None).map_err(|e| StorageIOError::write_logs(&e))?;
        self.flush_wal_os(ErrorSubject::Logs, ErrorVerb::Write)
    }

    fn truncate_(&self, log_id: LogId<NodeId>) -> StorageResult<()> {
        orkv_delete_range(
            &self.db,
            CF_MQ_META,
            &id_to_bin(log_id.index),
            Some(&id_to_bin(u64::MAX)),
        )
        .map_err(|e| StorageIOError::write_logs(&e))?;
        self.flush_wal_os(ErrorSubject::Logs, ErrorVerb::Write)
    }

    fn purge_(&self, log_id: LogId<NodeId>) -> StorageResult<()> {
        let mut batch = new_write_batch();
        let purged_bytes = serde_json::to_vec(&log_id).map_err(|e| StorageIOError::write(&e))?;
        batch_put(
            &mut batch,
            CF_SYS,
            KEY_LAST_PURGED.to_vec(),
            Bytes::from(purged_bytes),
        );
        batch_delete_range(
            &mut batch,
            CF_MQ_META,
            id_to_bin(0).to_vec(),
            Some(id_to_bin(log_id.index.saturating_add(1)).to_vec()),
        );
        orkv_write_batch(&self.db, batch, None).map_err(|e| StorageIOError::write_logs(&e))?;
        self.flush_wal_os(ErrorSubject::Logs, ErrorVerb::Write)
    }
}

impl RaftLogReader<TypeConfig> for LogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> StorageResult<Vec<Entry<TypeConfig>>> {
        let start = match range.start_bound() {
            Bound::Included(x) => id_to_bin(*x),
            Bound::Excluded(x) => id_to_bin(x.saturating_add(1)),
            Bound::Unbounded => id_to_bin(0),
        };
        let end = match range.end_bound() {
            Bound::Included(x) => x.checked_add(1).map(id_to_bin),
            Bound::Excluded(x) => Some(id_to_bin(*x)),
            Bound::Unbounded => None,
        };
        let rows = orkv_scan(
            &self.db,
            CF_MQ_META,
            Some(&start),
            end.as_ref().map(|b| b.as_slice()),
            None,
            false,
            0,
        )
        .map_err(|e| StorageIOError::read_logs(&e))?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, val) in rows {
            if id.len() != 8 {
                continue;
            }
            let idx = bin_to_id(&id);
            if !range.contains(&idx) {
                break;
            }
            let entry: Entry<TypeConfig> =
                serde_json::from_slice(&val).map_err(|e| StorageIOError::read_logs(&e))?;
            out.push(entry);
        }
        Ok(out)
    }
}

impl RaftLogStorage<TypeConfig> for LogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> StorageResult<LogState<TypeConfig>> {
        let rows = orkv_scan(&self.db, CF_MQ_META, None, None, None, true, 1)
            .map_err(|e| StorageIOError::read_logs(&e))?;
        let last = match rows.into_iter().next() {
            Some((_, val)) => {
                let entry: Entry<TypeConfig> =
                    serde_json::from_slice(&val).map_err(|e| StorageIOError::read_logs(&e))?;
                Some(entry.log_id)
            }
            None => None,
        };
        let last_purged = self.get_cf_json::<LogId<NodeId>>(KEY_LAST_PURGED, |e| {
            io_err(ErrorSubject::Logs, ErrorVerb::Read, e)
        })?;
        let last_log_id = last.or(last_purged);
        Ok(LogState {
            last_purged_log_id: last_purged,
            last_log_id,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote<NodeId>) -> StorageResult<()> {
        let store = self.clone();
        let vote = *vote;
        tokio::task::spawn_blocking(move || {
            store.put_cf_json(KEY_VOTE, &vote, |e| StorageIOError::write_vote(e))?;
            store.flush(ErrorSubject::Vote, ErrorVerb::Write)
        })
        .await
        .map_err(|e| io_err(ErrorSubject::Vote, ErrorVerb::Write, AnyError::new(&e)))?
    }

    async fn read_vote(&mut self) -> StorageResult<Option<Vote<NodeId>>> {
        self.get_cf_json(KEY_VOTE, |e| io_err(ErrorSubject::Vote, ErrorVerb::Read, e))
    }

    async fn save_committed(&mut self, committed: Option<LogId<NodeId>>) -> StorageResult<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            match committed {
                Some(id) => store.put_cf_json(KEY_COMMITTED, &id, |e| StorageIOError::write(e))?,
                None => {
                    let _ = orkv_delete(&store.db, CF_SYS, KEY_COMMITTED)
                        .map_err(|e| StorageIOError::write(&e))?;
                }
            }
            store.flush_wal_os(ErrorSubject::Store, ErrorVerb::Write)
        })
        .await
        .map_err(|e| io_err(ErrorSubject::Store, ErrorVerb::Write, AnyError::new(&e)))?
    }

    async fn read_committed(&mut self) -> StorageResult<Option<LogId<NodeId>>> {
        self.get_cf_json(KEY_COMMITTED, |e| {
            io_err(ErrorSubject::Store, ErrorVerb::Read, e)
        })
    }

    async fn append<I>(&mut self, entries: I, callback: LogFlushed<TypeConfig>) -> StorageResult<()>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let entries: Vec<Entry<TypeConfig>> = entries.into_iter().collect();
        let store = self.clone();
        let res = tokio::task::spawn_blocking(move || store.append_(entries))
            .await
            .map_err(|e| io_err(ErrorSubject::Logs, ErrorVerb::Write, AnyError::new(&e)))?;
        match res {
            Ok(()) => {
                callback.log_io_completed(Ok(()));
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    async fn truncate(&mut self, log_id: LogId<NodeId>) -> StorageResult<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.truncate_(log_id))
            .await
            .map_err(|e| io_err(ErrorSubject::Logs, ErrorVerb::Write, AnyError::new(&e)))?
    }

    async fn purge(&mut self, log_id: LogId<NodeId>) -> StorageResult<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.purge_(log_id))
            .await
            .map_err(|e| io_err(ErrorSubject::Logs, ErrorVerb::Write, AnyError::new(&e)))?
    }
}

#[cfg(test)]
mod tests {
    use openraft::Vote;

    use super::store_snapshot::snapshot_file_name;
    use super::*;
    use crate::rcache::fsm::tests::test_entry;

    fn open_tmp() -> (tempfile::TempDir, LogStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path()).unwrap();
        (dir, store)
    }

    async fn indexes(store: &mut LogStore) -> Vec<u64> {
        store
            .try_get_log_entries(..)
            .await
            .unwrap()
            .iter()
            .map(|e| e.log_id.index)
            .collect()
    }

    #[tokio::test]
    async fn stable_state_roundtrip() {
        let (_dir, mut store) = open_tmp();
        assert!(store.read_vote().await.unwrap().is_none());
        assert!(store.load_snapshot().unwrap().is_none());
        let vote = Vote::new_committed(3, 1);
        store.save_vote(&vote).await.unwrap();
        assert_eq!(store.read_vote().await.unwrap(), Some(vote));
    }

    #[tokio::test]
    async fn corrupted_vote_is_error_not_absent() {
        let (_dir, mut store) = open_tmp();
        orkv_put(&store.db, CF_SYS, KEY_VOTE, b"not-json").unwrap();
        assert!(store.read_vote().await.is_err());
    }

    #[tokio::test]
    async fn corrupted_snapshot_meta_is_error_not_absent() {
        let (_dir, store) = open_tmp();
        orkv_put(&store.db, CF_SYS, KEY_SNAPSHOT_META, b"not-json").unwrap();
        assert!(store.load_snapshot().is_err());
    }

    #[tokio::test]
    async fn committed_roundtrip() {
        let (_dir, mut store) = open_tmp();
        assert!(store.read_committed().await.unwrap().is_none());
        let committed = Some(test_entry(3, 2).log_id);
        store.save_committed(committed).await.unwrap();
        assert_eq!(store.read_committed().await.unwrap(), committed);
        store.save_committed(None).await.unwrap();
        assert!(store.read_committed().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn append_read_purge_truncate() {
        let (_dir, mut store) = open_tmp();
        store.append_((0..6).map(|i| test_entry(i, 1))).unwrap();
        assert_eq!(indexes(&mut store).await, vec![0, 1, 2, 3, 4, 5]);

        let got = store.try_get_log_entries(2..4).await.unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].log_id.index, 2);
        assert_eq!(got[1].log_id.index, 3);

        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_log_id.unwrap().index, 5);
        assert_eq!(state.last_purged_log_id, None);

        store.truncate(test_entry(4, 1).log_id).await.unwrap();
        assert_eq!(indexes(&mut store).await, vec![0, 1, 2, 3]);

        store.purge(test_entry(1, 1).log_id).await.unwrap();
        assert_eq!(indexes(&mut store).await, vec![2, 3]);
        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_purged_log_id.unwrap().index, 1);
        assert_eq!(state.last_log_id.unwrap().index, 3);
    }

    #[tokio::test]
    async fn snapshot_retention_and_roundtrip() {
        let (dir, store) = open_tmp();
        let meta = |idx: u64| Meta {
            last_log_id: Some(test_entry(idx, 1).log_id),
            last_membership: Default::default(),
            snapshot_id: format!("snap-{idx}"),
        };
        store.save_snapshot(&meta(1), br#"{"a":"1"}"#).unwrap();
        store.save_snapshot(&meta(2), br#"{"a":"2"}"#).unwrap();

        let files: Vec<_> = fs::read_dir(dir.path().join("snapshots"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(files, vec![snapshot_file_name(&meta(2))]);

        let loaded = store.load_snapshot().unwrap().unwrap();
        assert_eq!(loaded.meta.snapshot_id, "snap-2");
        assert_eq!(loaded.data, br#"{"a":"2"}"#);
    }
}
