//! Backend-agnostic atomic write batch replacing direct `rocksdb::WriteBatch` coupling.

#[derive(Debug, Clone)]
pub(crate) enum BatchOp {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    DeleteRange(Vec<u8>, Vec<u8>),
}

/// Engine-agnostic atomic write batch with drop-in `put`/`delete`/`delete_range` API.
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    pub(crate) ops: Vec<BatchOp>,
}

impl WriteBatch {
    #[inline]
    pub fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, key: K, value: V) {
        self.ops
            .push(BatchOp::Put(key.as_ref().to_vec(), value.as_ref().to_vec()));
    }

    #[inline]
    pub fn delete<K: AsRef<[u8]>>(&mut self, key: K) {
        self.ops.push(BatchOp::Delete(key.as_ref().to_vec()));
    }

    #[inline]
    pub fn delete_range<K1: AsRef<[u8]>, K2: AsRef<[u8]>>(&mut self, from: K1, to: K2) {
        self.ops.push(BatchOp::DeleteRange(
            from.as_ref().to_vec(),
            to.as_ref().to_vec(),
        ));
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.ops.clear();
    }

    #[inline]
    pub fn size_in_bytes(&self) -> usize {
        self.ops
            .iter()
            .map(|op| match op {
                BatchOp::Put(k, v) => k.len() + v.len() + 8,
                BatchOp::Delete(k) => k.len() + 8,
                BatchOp::DeleteRange(lo, hi) => lo.len() + hi.len() + 8,
            })
            .sum()
    }
}

#[cfg(feature = "backend-orkv")]
pub(crate) fn into_orkv_batch(batch: WriteBatch) -> orkv_rdb_compat::WriteBatch {
    let mut wb = orkv_rdb_compat::wb_new();
    for op in batch.ops {
        match op {
            BatchOp::Put(k, v) => wb.put(k, v),
            BatchOp::Delete(k) => wb.delete(k),
            BatchOp::DeleteRange(lo, hi) => wb.delete_range(lo, hi),
        }
    }
    wb
}

#[cfg(feature = "backend-rocksdb")]
pub(crate) fn into_rocks_batch(batch: WriteBatch) -> rocksdb::WriteBatch {
    let mut wb = rocksdb::WriteBatch::default();
    for op in batch.ops {
        match op {
            BatchOp::Put(k, v) => wb.put(k, v),
            BatchOp::Delete(k) => wb.delete(k),
            BatchOp::DeleteRange(lo, hi) => wb.delete_range(lo, hi),
        }
    }
    wb
}

#[cfg(feature = "backend-orkv")]
pub(crate) fn into_lsm_batch(batch: WriteBatch) -> orkv_lsm::LsmWriteBatch {
    let mut wb = orkv_lsm::new_write_batch();
    for op in batch.ops {
        match op {
            BatchOp::Put(k, v) => {
                orkv_lsm::batch_put(&mut wb, orkv_core::CF_KV, k, bytes::Bytes::from(v));
            }
            BatchOp::Delete(k) => {
                orkv_lsm::batch_delete(&mut wb, orkv_core::CF_KV, k);
            }
            BatchOp::DeleteRange(lo, hi) => {
                orkv_lsm::batch_delete_range(
                    &mut wb,
                    orkv_core::CF_KV,
                    lo,
                    (!hi.is_empty()).then_some(hi),
                );
            }
        }
    }
    wb
}
