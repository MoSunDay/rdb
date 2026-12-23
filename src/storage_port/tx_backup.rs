//! TxPort (Read-Your-Writes + Savepoints + DeleteRange) and BackupPort
//! (`create_checkpoint`), aligned with `orkv-tx` and `orkv::orkv_checkpoint`.

use std::collections::BTreeMap;
use std::path::Path;

use super::keyspace::CfId;
#[cfg(feature = "backend-rocksdb")]
use super::kv_write_batch;
#[cfg(feature = "backend-rocksdb")]
use super::types::{batch_delete, batch_delete_range, batch_put, new_batch};
use super::types::{BackupSummary, PortError, PortResult};
use super::{kv_get, StoragePort};

pub(crate) type TxOverlayMap = BTreeMap<(CfId, Vec<u8>), Option<Vec<u8>>>;
pub(crate) type TxRangeDels = Vec<(CfId, Vec<u8>, Vec<u8>)>;

/// Plain-data snapshot transaction buffer with Read-Your-Writes and savepoints.
#[derive(Debug, Clone)]
pub struct PortTxn {
    pub read_ts: u64,
    writes: TxOverlayMap,
    range_dels: TxRangeDels,
    savepoints: Vec<(String, TxOverlayMap, usize)>,
}

impl PortTxn {
    #[cfg(feature = "backend-orkv")]
    pub(crate) fn into_parts(self) -> (TxRangeDels, TxOverlayMap) {
        (self.range_dels, self.writes)
    }
}

pub fn tx_begin(read_ts: u64) -> PortTxn {
    PortTxn {
        read_ts,
        writes: BTreeMap::new(),
        range_dels: Vec::new(),
        savepoints: Vec::new(),
    }
}

pub fn tx_put(txn: &mut PortTxn, cf: CfId, key: Vec<u8>, val: Vec<u8>) {
    txn.writes.insert((cf, key), Some(val));
}

pub fn tx_delete(txn: &mut PortTxn, cf: CfId, key: Vec<u8>) {
    txn.writes.insert((cf, key), None);
}

pub fn tx_delete_range(txn: &mut PortTxn, cf: CfId, start: Vec<u8>, end: Vec<u8>) {
    txn.writes.retain(|(wcf, wk), _| {
        *wcf != cf || wk.as_slice() < start.as_slice() || wk.as_slice() >= end.as_slice()
    });
    txn.range_dels.push((cf, start, end));
}

pub fn tx_get(
    port: &StoragePort,
    txn: &PortTxn,
    cf: CfId,
    key: &[u8],
) -> PortResult<Option<Vec<u8>>> {
    if let Some(ov) = txn.writes.get(&(cf, key.to_vec())) {
        return Ok(ov.clone());
    }
    if txn
        .range_dels
        .iter()
        .any(|(rcf, lo, hi)| *rcf == cf && key >= lo.as_slice() && key < hi.as_slice())
    {
        return Ok(None);
    }
    kv_get(port, cf, key)
}

pub fn tx_savepoint(txn: &mut PortTxn, name: &str) {
    txn.savepoints
        .push((name.to_string(), txn.writes.clone(), txn.range_dels.len()));
}

pub fn tx_rollback_to(txn: &mut PortTxn, name: &str) -> PortResult<()> {
    let Some(pos) = txn.savepoints.iter().rposition(|(n, _, _)| n == name) else {
        return Err(PortError::InvalidArgument(format!(
            "unknown savepoint '{name}'"
        )));
    };
    let (_, writes, rd_len) = txn.savepoints[pos].clone();
    txn.writes = writes;
    txn.range_dels.truncate(rd_len);
    txn.savepoints.truncate(pos + 1);
    Ok(())
}

pub fn tx_commit(port: &StoragePort, txn: PortTxn) -> PortResult<()> {
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_adapter::commit_port_txn(h, txn),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(_) => {
            let mut b = new_batch();
            for (cf, start, end) in txn.range_dels {
                batch_delete_range(&mut b, cf, start, end);
            }
            for ((cf, key), val) in txn.writes {
                match val {
                    Some(v) => batch_put(&mut b, cf, key, v),
                    None => batch_delete(&mut b, cf, key),
                }
            }
            kv_write_batch(port, b)
        }
    }
}

/// Online hot-backup checkpoint (O(1) hard-link `orkv_checkpoint` by default).
pub fn create_checkpoint(port: &StoragePort, dest_dir: &Path) -> PortResult<BackupSummary> {
    if dest_dir.exists() {
        return Err(PortError::InvalidArgument(format!(
            "checkpoint destination already exists: {}",
            dest_dir.display()
        )));
    }
    match port {
        #[cfg(feature = "backend-orkv")]
        StoragePort::Orkv(h) => super::orkv_adapter::create_checkpoint(h, dest_dir),
        #[cfg(feature = "backend-rocksdb")]
        StoragePort::LegacyRocks(store) => {
            let crate::store::Store::LegacyRocks(rs) = store.as_ref() else {
                return Err(PortError::InvalidArgument(
                    "expected LegacyRocks store".into(),
                ));
            };
            let cp = rocksdb::checkpoint::Checkpoint::new(&rs.db)
                .map_err(|e| PortError::Io(e.to_string()))?;
            cp.create_checkpoint(dest_dir)
                .map_err(|e| PortError::Io(e.to_string()))?;
            let last_seq = rs.db.latest_sequence_number();
            let mut file_count = 0usize;
            let mut total_bytes = 0u64;
            for entry in std::fs::read_dir(dest_dir).map_err(|e| PortError::Io(e.to_string()))? {
                let entry = entry.map_err(|e| PortError::Io(e.to_string()))?;
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        file_count += 1;
                        total_bytes += meta.len();
                    }
                }
            }
            Ok(BackupSummary {
                dest_dir: dest_dir.display().to_string(),
                last_seq,
                file_count,
                total_bytes,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::storage_port::keyspace::CF_KV;
    use crate::storage_port::{
        from_store, kv_mget, kv_put, sql_put_row_version, sql_scan_table_versions,
    };

    fn test_port() -> (tempfile::TempDir, StoragePort) {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = crate::store::open(dir.path().join("db").to_str().unwrap()).expect("open");
        (dir, from_store(Arc::new(st)))
    }

    #[test]
    fn kv_ordered_sql_txn_and_checkpoint_roundtrip() {
        let (dir, port) = test_port();
        kv_put(&port, CF_KV, b"a", b"1").unwrap();
        kv_put(&port, CF_KV, b"b", b"2").unwrap();
        assert_eq!(
            kv_mget(&port, CF_KV, &[b"a", b"missing", b"b"]).unwrap(),
            vec![Some(b"1".to_vec()), None, Some(b"2".to_vec())]
        );

        sql_put_row_version(&port, 42, b"pk1", 5, b"v5").unwrap();
        sql_put_row_version(&port, 42, b"pk1", 9, b"v9").unwrap();
        sql_put_row_version(&port, 42, b"pk2", 7, b"v7").unwrap();
        let rows = sql_scan_table_versions(&port, 42, 8).unwrap();
        assert_eq!(
            rows,
            vec![
                (b"pk1".to_vec(), 5, b"v5".to_vec()),
                (b"pk2".to_vec(), 7, b"v7".to_vec())
            ]
        );

        let mut txn = tx_begin(10);
        tx_put(&mut txn, CF_KV, b"k1".to_vec(), b"v1".to_vec());
        tx_savepoint(&mut txn, "sp1");
        tx_delete_range(&mut txn, CF_KV, b"a".to_vec(), b"z".to_vec());
        assert_eq!(tx_get(&port, &txn, CF_KV, b"a").unwrap(), None);
        tx_rollback_to(&mut txn, "sp1").unwrap();
        assert_eq!(
            tx_get(&port, &txn, CF_KV, b"k1").unwrap(),
            Some(b"v1".to_vec())
        );
        tx_commit(&port, txn).unwrap();
        assert_eq!(kv_get(&port, CF_KV, b"k1").unwrap(), Some(b"v1".to_vec()));

        let ckpt = dir.path().join("snap");
        let summary = create_checkpoint(&port, &ckpt).unwrap();
        assert!(summary.file_count >= 1);
        let reopened = from_store(Arc::new(
            crate::store::open(ckpt.to_str().unwrap()).unwrap(),
        ));
        assert_eq!(
            kv_get(&reopened, CF_KV, b"k1").unwrap(),
            Some(b"v1".to_vec())
        );
    }
}
