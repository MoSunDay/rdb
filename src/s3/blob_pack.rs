//! Append-Only BlobPack WAL + Cross-Connection Leader-Follower Group-Commit (`17-1`).
//!
//! Coalesces concurrent small-object S3 PUTs (`1 KiB ..= 256 KiB`) into ONE contiguous
//! sequential segment write + ONE `fdatasync` (`RPO=0`), eliminating per-object `open`,
//! `rename`, `.s3meta.json`, and directory fsync overhead while serving `GET` / `Range GET`
//! via lock-free `pread` on cached segment descriptors and `HEAD` in O(1) memory.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use dashmap::{DashMap, DashSet};
use tokio::sync::{oneshot, Notify};

use super::blob_pack_index::{
    encode_frame, replay_dir, BlobPackIndex, PackEntry, OP_DEL, OP_DEL_BUCKET,
    OP_PUT,
};
#[path = "blob_pack_io.rs"]
mod blob_pack_io;
use self::blob_pack_io::{flush_wave_sync, submit_item};
use super::object::{self, ObjectMeta, ObjectStore};

pub(crate) const MIN_PACK_BYTES: usize = 1024;
pub(crate) const MAX_PACK_BYTES: usize = 256 * 1024;
pub(super) const SEGMENT_MAX_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const ADAPTIVE_COALESCE_WINDOW: Duration = Duration::from_micros(200);
pub(super) const IDLE_DECAY_US: u64 = 20_000;
pub(super) const MAX_WAVE_ITEMS: usize = 128;
pub(super) const MAX_WAVE_BYTES: usize = 32 * 1024 * 1024;

#[inline]
pub(crate) fn is_pack_eligible(len: usize) -> bool {
    (MIN_PACK_BYTES..=MAX_PACK_BYTES).contains(&len)
}

#[inline]
pub(super) fn mono_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

pub(super) enum PendingOp {
    Put {
        bucket: String,
        key: String,
        meta: ObjectMeta,
        data_off_in_frame: u64,
        data_len: u32,
    },
    Del {
        bucket: String,
        key: String,
    },
    DelBucket {
        bucket: String,
    },
}

pub(super) struct PendingItem {
    pub(super) op: PendingOp,
    pub(super) frame: Vec<u8>,
    pub(super) tx: oneshot::Sender<io::Result<Option<ObjectMeta>>>,
}

#[derive(Default)]
pub(super) struct QueueState {
    pub(super) flushing: bool,
    pub(super) pending: Vec<PendingItem>,
    pub(super) pending_bytes: usize,
}

pub(super) struct WriterState {
    pub(super) seg_id: u64,
    pub(super) file: File,
    pub(super) offset: u64,
    pub(super) buf: Vec<u8>,
}

pub(crate) struct BlobPackStore {
    pub(super) pack_dir: PathBuf,
    pub(super) index: BlobPackIndex,
    pub(super) writer: Mutex<WriterState>,
    pub(super) queue: Mutex<QueueState>,
    pub(super) threshold_wake: Notify,
    pub(super) inflight: AtomicUsize,
    pub(super) last_wave_len: AtomicUsize,
    pub(super) last_wave_at_us: AtomicU64,
    pub(super) waves_total: AtomicU64,
    pub(super) items_total: AtomicU64,
    pub(super) clean_buckets: DashSet<String>,
    pub(super) gc_running: AtomicBool,
    pub(super) stream_coord: super::blob_pack_stream::StreamSyncCoord,
}

static PACK_REGISTRY: OnceLock<DashMap<PathBuf, Arc<BlobPackStore>>> = OnceLock::new();
static OPEN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn registry() -> &'static DashMap<PathBuf, Arc<BlobPackStore>> {
    PACK_REGISTRY.get_or_init(DashMap::new)
}

pub(crate) fn get_or_open(store: &ObjectStore) -> io::Result<Arc<BlobPackStore>> {
    if let Some(bp) = store.pack.get() {
        return Ok(Arc::clone(bp));
    }
    let key = store.canonical.as_ref();
    if let Some(hit) = registry().get(key) {
        let bp = Arc::clone(hit.value());
        let _ = store.pack.set(Arc::clone(&bp));
        return Ok(bp);
    }
    // Serialize cold replay_dir so concurrent first-time PUTs never run overlapping
    // `replay_dir` + `set_len(0)` truncation against a live segment writer.
    let _open_guard = OPEN_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(hit) = registry().get(key) {
        let bp = Arc::clone(hit.value());
        let _ = store.pack.set(Arc::clone(&bp));
        return Ok(bp);
    }
    let pack_dir = key.join(".blobpack");
    let (index, seg_id, mut file, offset) = replay_dir(&pack_dir)?;
    file.seek(SeekFrom::Start(offset))?;
    let created = Arc::new(BlobPackStore {
        pack_dir,
        index,
        writer: Mutex::new(WriterState {
            seg_id,
            file,
            offset,
            buf: Vec::with_capacity(2 * 1024 * 1024),
        }),
        queue: Mutex::new(QueueState::default()),
        threshold_wake: Notify::new(),
        inflight: AtomicUsize::new(0),
        last_wave_len: AtomicUsize::new(1),
        last_wave_at_us: AtomicU64::new(0),
        waves_total: AtomicU64::new(0),
        items_total: AtomicU64::new(0),
        clean_buckets: DashSet::new(),
        gc_running: AtomicBool::new(false),
        stream_coord: super::blob_pack_stream::StreamSyncCoord::default(),
    });
    let entry = registry()
        .entry(key.clone())
        .or_insert_with(|| Arc::clone(&created));
    let bp = Arc::clone(entry.value());
    let _ = store.pack.set(Arc::clone(&bp));
    Ok(bp)
}

#[inline]
fn try_get_loaded(store: &ObjectStore) -> Option<Arc<BlobPackStore>> {
    if let Some(bp) = store.pack.get() {
        return Some(Arc::clone(bp));
    }
    if let Some(hit) = registry().get(store.canonical.as_ref()) {
        let bp = Arc::clone(hit.value());
        let _ = store.pack.set(Arc::clone(&bp));
        return Some(bp);
    }
    None
}

/// Mark a bucket as potentially containing legacy flat files so BlobPack PUTs clean them up.
pub(crate) fn mark_legacy_bucket(store: &ObjectStore, bucket: &str) {
    if let Some(bp) = try_get_loaded(store) {
        bp.clean_buckets.remove(bucket);
    }
}

pub(super) fn bucket_is_clean(store: &ObjectStore, bp: &BlobPackStore, bucket: &str) -> bool {
    if bp.clean_buckets.contains(bucket) {
        return true;
    }
    if let Some(bdir) = object::bucket_path(store, bucket) {
        if let Ok(mut rd) = fs::read_dir(&bdir) {
            if rd.next().is_none() {
                bp.clean_buckets.insert(bucket.to_string());
                return true;
            }
        }
    }
    false
}

/// Async group-committed durable PUT (`RPO=0`, single `fdatasync` per wave).
pub(crate) async fn put_async(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    data: &[u8],
    etag: &str,
    content_type: &str,
) -> io::Result<ObjectMeta> {
    let bp = get_or_open(store)?;
    if let Some(bdir) = object::bucket_path(store, bucket) {
        super::meta_cache::ensure_dir_cached(&bdir)?;
    }
    let clean = bucket_is_clean(store, &bp, bucket);
    let mtime_ms = super::now_ms();
    let (frame, data_off_in_frame) =
        encode_frame(OP_PUT, mtime_ms, bucket, key, etag, content_type, data)?;
    let meta = ObjectMeta {
        key: key.to_string(),
        size: data.len() as u64,
        etag: etag.to_string(),
        last_modified_ms: mtime_ms,
        content_type: content_type.to_string(),
    };
    let item_op = PendingOp::Put {
        bucket: bucket.to_string(),
        key: key.to_string(),
        meta,
        data_off_in_frame,
        data_len: data.len() as u32,
    };
    let had_packed = clean || bp.index.get(bucket, key).is_some();
    let out = submit_item(bp, item_op, frame).await?;
    if !had_packed {
        remove_legacy_file_if_any(store, bucket, key);
        super::meta_cache::invalidate(store, bucket, key);
    }
    let meta_out = out.ok_or_else(|| io::Error::other("missing blob_pack put meta"))?;
    super::prefix_index::on_put(store, bucket, meta_out.clone());
    Ok(meta_out)
}

/// Blocking PUT helper (for sync callers such as `CopyObject` and unit tests).
pub(crate) fn put_sync(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    data: &[u8],
    etag: &str,
    content_type: &str,
) -> io::Result<ObjectMeta> {
    let meta = self::blob_pack_io::put_sync_impl(store, bucket, key, data, etag, content_type)?;
    super::prefix_index::on_put(store, bucket, meta.clone());
    Ok(meta)
}

pub(super) fn remove_legacy_file_if_any(store: &ObjectStore, bucket: &str, key: &str) {
    if let Some(p) = object::object_path(store, bucket, key) {
        if p.exists() {
            let _ = fs::remove_file(&p);
            let _ = fs::remove_file(object::sidecar_path(&p));
        }
    }
}

/// O(1) in-memory HEAD lookup for packed small objects (zero syscalls).
#[inline]
pub(crate) fn head(store: &ObjectStore, bucket: &str, key: &str) -> Option<ObjectMeta> {
    let bp = try_get_loaded(store)?;
    bp.index.get(bucket, key).map(|e| e.meta)
}

/// Single-lookup entry fetch for `GET` / `Range GET` (zero redundant `DashMap` locks).
#[inline]
pub(crate) fn lookup_entry(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
) -> Option<(Arc<BlobPackStore>, PackEntry)> {
    let bp = try_get_loaded(store)?;
    let entry = bp.index.get(bucket, key)?;
    Some((bp, entry))
}

/// Lock-free `pread` of `[offset, offset + len)` from a resolved [`PackEntry`].
pub(crate) fn read_entry(
    bp: &BlobPackStore,
    entry: &PackEntry,
    offset: u64,
    len: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some(seg) = bp.index.segments.get(&entry.seg_id) else {
        return Ok(None);
    };
    let file = Arc::clone(&seg.file);
    drop(seg);
    let mut buf = vec![0u8; len as usize];
    file.read_exact_at(&mut buf, entry.data_off + offset)?;
    Ok(Some(buf))
}

/// Lock-free `pread` of the complete object body if packed.
pub(crate) fn read_all(store: &ObjectStore, bucket: &str, key: &str) -> io::Result<Option<Vec<u8>>> {
    let Some((bp, entry)) = lookup_entry(store, bucket, key) else {
        return Ok(None);
    };
    read_entry(&bp, &entry, 0, entry.data_len as u64)
}

/// Append durable `DEL` tombstones for a batch of packed keys in ONE `flush_wave_sync` (`1x fdatasync`, `RPO=0`).
/// Returns `(per_key_packed_hit, bucket_has_no_legacy_flat_files)`.
pub(crate) fn delete_batch_sync(
    store: &ObjectStore,
    bucket: &str,
    keys: &[String],
) -> io::Result<(Vec<bool>, bool)> {
    let mut hits = vec![false; keys.len()];
    let Some(bp) = try_get_loaded(store) else {
        return Ok((hits, false));
    };
    let clean = bucket_is_clean(store, &bp, bucket);
    let now = super::now_ms();
    let mut wave: Vec<PendingItem> = Vec::new();
    for (idx, key) in keys.iter().enumerate() {
        if bp.index.get(bucket, key).is_none() {
            continue;
        }
        let (frame, _) = encode_frame(OP_DEL, now, bucket, key, "", "", &[])?;
        let (tx, _rx) = oneshot::channel();
        wave.push(PendingItem {
            op: PendingOp::Del { bucket: bucket.to_string(), key: key.clone() },
            frame,
            tx,
        });
        hits[idx] = true;
    }
    if !wave.is_empty() {
        flush_wave_sync(&bp, wave)?;
    }
    Ok((hits, clean))
}

/// Append a durable `DEL` tombstone if `(bucket, key)` is packed; returns true if existed.
pub(crate) fn delete_sync(store: &ObjectStore, bucket: &str, key: &str) -> bool {
    let Some(bp) = try_get_loaded(store) else {
        return false;
    };
    if bp.index.get(bucket, key).is_none() {
        return false;
    }
    let Ok((frame, _)) = encode_frame(OP_DEL, super::now_ms(), bucket, key, "", "", &[]) else {
        return false;
    };
    let (tx, _rx) = oneshot::channel();
    let _ = flush_wave_sync(
        &bp,
        vec![PendingItem {
            op: PendingOp::Del {
                bucket: bucket.to_string(),
                key: key.to_string(),
            },
            frame,
            tx,
        }],
    );
    true
}

/// Remove a packed entry when overwritten by a flat-file / Multipart object.
pub(crate) fn delete_if_present(store: &ObjectStore, bucket: &str, key: &str) {
    mark_legacy_bucket(store, bucket);
    let _ = delete_sync(store, bucket, key);
}

/// Append a durable `DEL_BUCKET` marker when deleting a bucket.
pub(crate) fn delete_bucket_sync(store: &ObjectStore, bucket: &str) {
    let Some(bp) = try_get_loaded(store) else {
        return;
    };
    bp.clean_buckets.remove(bucket);
    if bp.index.buckets.get(bucket).is_none() {
        return;
    }
    if let Ok((frame, _)) = encode_frame(OP_DEL_BUCKET, super::now_ms(), bucket, "", "", "", &[]) {
        let (tx, _rx) = oneshot::channel();
        let _ = flush_wave_sync(
            &bp,
            vec![PendingItem {
                op: PendingOp::DelBucket {
                    bucket: bucket.to_string(),
                },
                frame,
                tx,
            }],
        );
    }
}

pub(crate) fn bucket_is_empty(store: &ObjectStore, bucket: &str) -> bool {
    let Some(bp) = try_get_loaded(store) else {
        return true;
    };
    bp.index
        .buckets
        .get(bucket)
        .is_none_or(|b| b.is_empty())
}

pub(crate) fn extend_bucket_metas(
    store: &ObjectStore,
    bucket: &str,
    out: &mut std::collections::BTreeMap<String, ObjectMeta>,
) {
    let Some(bp) = try_get_loaded(store) else {
        return;
    };
    if let Some(b) = bp.index.buckets.get(bucket) {
        for e in b.iter() {
            out.insert(e.key().clone(), e.value().meta.clone());
        }
    };
}

#[allow(dead_code)]
pub(crate) fn extend_bucket_keys(store: &ObjectStore, bucket: &str, out: &mut Vec<String>) {
    let Some(bp) = try_get_loaded(store) else {
        return;
    };
    if let Some(b) = bp.index.buckets.get(bucket) {
        for e in b.iter() {
            out.push(e.key().clone());
        }
    };
}

#[cfg(test)]
pub(crate) fn evict_registry_for_test(store: &ObjectStore) {
    registry().remove(store.canonical.as_ref());
}

#[cfg(test)]
pub(crate) fn stats_for_test(store: &ObjectStore) -> (u64, u64) {
    let Some(bp) = try_get_loaded(store) else {
        return (0, 0);
    };
    (
        bp.waves_total.load(std::sync::atomic::Ordering::Relaxed),
        bp.items_total.load(std::sync::atomic::Ordering::Relaxed),
    )
}

#[cfg(test)]
pub(crate) fn read_range(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    offset: u64,
    len: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some((bp, entry)) = lookup_entry(store, bucket, key) else {
        return Ok(None);
    };
    read_entry(&bp, &entry, offset, len)
}

/// Trigger an online BlobPack GC compaction pass with default thresholds (`>= 4 MiB`, `>= 50%` dead).
#[allow(dead_code)]
pub(crate) fn compact_now(store: &ObjectStore) -> io::Result<super::blob_pack_gc::GcStats> {
    let bp = get_or_open(store)?;
    super::blob_pack_gc::compact_with_thresholds(
        &bp,
        super::blob_pack_gc::DEFAULT_GC_MIN_SEG_BYTES,
        super::blob_pack_gc::DEFAULT_GC_DEAD_PCT,
        true,
    )
}

pub(crate) fn segment_file_path(bp: &BlobPackStore, seg_id: u64) -> PathBuf {
    super::blob_pack_index::segment_path(&bp.pack_dir, seg_id)
}
