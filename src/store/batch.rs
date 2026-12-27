//! Backend-agnostic atomic write batch (`10-3` T11: zero double-copy direct
//! `orkv_lsm::LsmWriteBatch` on default ORkv builds).

#[cfg(not(all(feature = "backend-orkv", not(feature = "backend-rocksdb"))))]
#[derive(Debug, Clone)]
pub(crate) enum BatchOp {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    DeleteRange(Vec<u8>, Vec<u8>),
}

/// Engine-agnostic atomic write batch (`put`/`delete`/`delete_range`).
#[cfg(all(feature = "backend-orkv", not(feature = "backend-rocksdb")))]
#[derive(Debug, Clone)]
pub struct WriteBatch {
    inner: orkv_lsm::LsmWriteBatch,
    bytes: usize,
}

#[cfg(all(feature = "backend-orkv", not(feature = "backend-rocksdb")))]
impl Default for WriteBatch {
    #[inline]
    fn default() -> Self {
        Self {
            inner: orkv_lsm::new_write_batch(),
            bytes: 0,
        }
    }
}

#[cfg(all(feature = "backend-orkv", not(feature = "backend-rocksdb")))]
impl WriteBatch {
    #[inline]
    pub fn with_capacity(op_cap: usize) -> Self {
        let mut inner = orkv_lsm::new_write_batch();
        inner.ops.reserve(op_cap);
        Self { inner, bytes: 0 }
    }

    #[inline]
    pub fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, key: K, value: V) {
        let (k, v) = (key.as_ref(), value.as_ref());
        self.bytes += k.len() + v.len() + 8;
        orkv_lsm::batch_put(
            &mut self.inner,
            orkv_core::CF_KV,
            k.to_vec(),
            bytes::Bytes::copy_from_slice(v),
        );
    }

    #[inline]
    pub fn put_bytes_owned(&mut self, key: Vec<u8>, value: bytes::Bytes) {
        self.bytes += key.len() + value.len() + 8;
        orkv_lsm::batch_put(&mut self.inner, orkv_core::CF_KV, key, value);
    }

    #[inline]
    pub fn put_empty_owned(&mut self, key: Vec<u8>) {
        self.bytes += key.len() + 8;
        orkv_lsm::batch_put(&mut self.inner, orkv_core::CF_KV, key, bytes::Bytes::new());
    }

    #[inline]
    pub fn delete<K: AsRef<[u8]>>(&mut self, key: K) {
        let k = key.as_ref();
        self.bytes += k.len() + 8;
        orkv_lsm::batch_delete(&mut self.inner, orkv_core::CF_KV, k.to_vec());
    }

    #[inline]
    pub fn delete_owned(&mut self, key: Vec<u8>) {
        self.bytes += key.len() + 8;
        orkv_lsm::batch_delete(&mut self.inner, orkv_core::CF_KV, key);
    }

    #[inline]
    pub fn delete_range<K1: AsRef<[u8]>, K2: AsRef<[u8]>>(&mut self, from: K1, to: K2) {
        let (lo, hi) = (from.as_ref(), to.as_ref());
        self.bytes += lo.len() + hi.len() + 8;
        orkv_lsm::batch_delete_range(
            &mut self.inner,
            orkv_core::CF_KV,
            lo.to_vec(),
            (!hi.is_empty()).then(|| hi.to_vec()),
        );
    }

    #[inline]
    pub fn extend_batch(&mut self, other: WriteBatch) {
        self.bytes += other.bytes;
        self.inner.ops.extend(other.inner.ops);
    }

    #[inline]
    pub(crate) fn first_routing_key(&self) -> Option<&[u8]> {
        self.inner.ops.first().map(|op| match op {
            orkv_lsm::WriteOp::Put { key, .. }
            | orkv_lsm::WriteOp::BlobRef { key, .. }
            | orkv_lsm::WriteOp::Delete { key, .. }
            | orkv_lsm::WriteOp::PreparedPut { key, .. }
            | orkv_lsm::WriteOp::PreparedDelete { key, .. } => key.as_slice(),
            orkv_lsm::WriteOp::DeleteRange { start, .. } => start.as_slice(),
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.inner.ops.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.ops.is_empty()
    }
    #[inline]
    pub fn clear(&mut self) {
        self.inner.ops.clear();
        self.bytes = 0;
    }
    #[inline]
    pub fn size_in_bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(feature = "full")]
    #[inline]
    pub(crate) fn for_each_put_key(&self, mut f: impl FnMut(&[u8])) {
        for op in &self.inner.ops {
            if let orkv_lsm::WriteOp::Put { key, .. }
            | orkv_lsm::WriteOp::BlobRef { key, .. }
            | orkv_lsm::WriteOp::PreparedPut { key, .. } = op
            {
                f(key.as_slice());
            }
        }
    }
}

#[cfg(all(feature = "backend-orkv", not(feature = "backend-rocksdb")))]
#[inline]
pub(crate) fn into_lsm_batch(batch: WriteBatch) -> orkv_lsm::LsmWriteBatch {
    batch.inner
}

#[cfg(not(all(feature = "backend-orkv", not(feature = "backend-rocksdb"))))]
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    pub(crate) ops: Vec<BatchOp>,
}

#[cfg(not(all(feature = "backend-orkv", not(feature = "backend-rocksdb"))))]
impl WriteBatch {
    #[inline]
    pub fn with_capacity(op_cap: usize) -> Self {
        Self {
            ops: Vec::with_capacity(op_cap),
        }
    }
    #[inline]
    pub fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, key: K, value: V) {
        self.ops
            .push(BatchOp::Put(key.as_ref().to_vec(), value.as_ref().to_vec()));
    }
    #[inline]
    pub fn put_bytes_owned(&mut self, key: Vec<u8>, value: bytes::Bytes) {
        self.ops.push(BatchOp::Put(key, value.to_vec()));
    }
    #[inline]
    pub fn put_empty_owned(&mut self, key: Vec<u8>) {
        self.ops.push(BatchOp::Put(key, Vec::new()));
    }
    #[inline]
    pub fn delete<K: AsRef<[u8]>>(&mut self, key: K) {
        self.ops.push(BatchOp::Delete(key.as_ref().to_vec()));
    }
    #[inline]
    pub fn delete_owned(&mut self, key: Vec<u8>) {
        self.ops.push(BatchOp::Delete(key));
    }
    #[inline]
    pub fn delete_range<K1: AsRef<[u8]>, K2: AsRef<[u8]>>(&mut self, from: K1, to: K2) {
        self.ops.push(BatchOp::DeleteRange(
            from.as_ref().to_vec(),
            to.as_ref().to_vec(),
        ));
    }
    #[inline]
    pub fn extend_batch(&mut self, other: WriteBatch) {
        self.ops.extend(other.ops);
    }
    #[cfg(feature = "backend-orkv")]
    #[inline]
    pub(crate) fn first_routing_key(&self) -> Option<&[u8]> {
        self.ops.first().map(|op| match op {
            BatchOp::Put(k, _) | BatchOp::Delete(k) | BatchOp::DeleteRange(k, _) => k.as_slice(),
        })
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

    #[cfg(feature = "full")]
    #[inline]
    pub(crate) fn for_each_put_key(&self, mut f: impl FnMut(&[u8])) {
        for op in &self.ops {
            if let BatchOp::Put(k, _) = op {
                f(k.as_slice());
            }
        }
    }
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

#[cfg(all(feature = "backend-orkv", feature = "backend-rocksdb"))]
pub(crate) fn into_lsm_batch(batch: WriteBatch) -> orkv_lsm::LsmWriteBatch {
    let mut wb = orkv_lsm::new_write_batch();
    for op in batch.ops {
        match op {
            BatchOp::Put(k, v) => {
                orkv_lsm::batch_put(&mut wb, orkv_core::CF_KV, k, bytes::Bytes::from(v))
            }
            BatchOp::Delete(k) => orkv_lsm::batch_delete(&mut wb, orkv_core::CF_KV, k),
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
