//! Local-filesystem object store: buckets are directories under the
//! root, object keys are slash-separated relative paths. Every object
//! gets a `<obj>.s3meta.json` sidecar holding its etag and content
//! type (no extra index needed). Free functions + data carriers.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

use md5::{Digest, Md5};

#[path = "object_ops.rs"]
mod object_ops;
pub use self::object_ops::*;

/// Root handle: store root path + cached canonical path & BlobPack handle.
#[derive(Clone)]
pub struct ObjectStore {
    pub(crate) root: PathBuf,
    pub(crate) canonical: Arc<PathBuf>,
    pub(crate) pack: Arc<OnceLock<Arc<super::blob_pack::BlobPackStore>>>,
    pub(crate) prefix_idx: Arc<OnceLock<Arc<super::prefix_index::StorePrefixIndex>>>,
}

/// Object metadata as served by `head`/`list`.
#[derive(Clone)]
pub struct ObjectMeta {
    pub key: String,
    pub size: u64,
    pub etag: String, // md5 hex, S3-quoted: `"<hex>"`
    pub last_modified_ms: i64,
    pub content_type: String,
}

/// Result of a successful `put_file`.
pub struct PutResult {
    pub etag: String,
    pub size: u64,
}

/// One ListObjects page: `next_after` is the LAST entry of the page
/// (object key or common prefix) -- the value the caller echoes back
/// as a continuation token / marker.
pub struct ListPage {
    pub objects: Vec<ObjectMeta>,
    pub common_prefixes: Vec<String>,
    pub truncated: bool,
    pub next_after: Option<String>,
}

/// Unique-number source for staging file names.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Open (or create) the store rooted at `root`.
pub fn open(root: &Path) -> io::Result<ObjectStore> {
    fs::create_dir_all(root)?;
    let canonical = Arc::new(fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    let store = ObjectStore {
        root: root.to_path_buf(),
        canonical,
        pack: Arc::new(OnceLock::new()),
        prefix_idx: Arc::new(OnceLock::new()),
    };
    if store.canonical.join(".blobpack").is_dir() {
        let _ = super::blob_pack::get_or_open(&store);
    }
    Ok(store)
}

/// S3 bucket name rules: 1..=63 chars from [a-z0-9.-], not starting
/// or ending with `-` or `.`.
pub fn valid_bucket_name(bucket: &str) -> bool {
    let byte_ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-';
    (1..=63).contains(&bucket.len())
        && bucket.bytes().all(byte_ok)
        && !bucket.starts_with(['-', '.'])
        && !bucket.ends_with(['-', '.'])
}

/// Key rules: non-empty, <= 1024 bytes, no NUL, no empty/`.`/`..`
/// path components, no trailing `/`.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 1024
        && !key.contains('\0')
        && !key.contains('\\')
        && !key.ends_with('/')
        && !key.split('/').any(|c| {
            c.is_empty() || c.starts_with('.') || c.ends_with(".s3meta.json") || c.ends_with(".tmp")
        })
}

/// Validated bucket directory, or `None` on an illegal name.
pub fn bucket_path(store: &ObjectStore, bucket: &str) -> Option<PathBuf> {
    valid_bucket_name(bucket).then(|| store.root.join(bucket))
}

/// Validated object path, or `None` on an illegal name/key.
pub fn object_path(store: &ObjectStore, bucket: &str, key: &str) -> Option<PathBuf> {
    match (valid_bucket_name(bucket), valid_key(key)) {
        (true, true) => Some(store.root.join(bucket).join(key)),
        _ => None,
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// Create a bucket; `Ok(true)` when newly created, `Ok(false)` when
/// it already existed (idempotent, like S3 CreateBucket us-east-1).
pub fn create_bucket(store: &ObjectStore, bucket: &str) -> io::Result<bool> {
    let path = bucket_path(store, bucket).ok_or_else(|| invalid("invalid bucket name"))?;
    match fs::create_dir(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn bucket_exists(store: &ObjectStore, bucket: &str) -> bool {
    bucket_path(store, bucket).is_some_and(|p| p.is_dir())
}

/// Delete a bucket. Refuses with `InvalidInput` while any object
/// remains (the router 409s first; this is the second line of
/// defense), then sweeps the whole tree: leftover EMPTY directories
/// (nested-key deletes prune those, but a crash mid-PUT can leave
/// them), stray sidecars and staging files go with it -- an
/// object-free bucket is always deletable, never a 500 ENOTEMPTY.
pub fn delete_bucket(store: &ObjectStore, bucket: &str) -> io::Result<()> {
    super::meta_cache::invalidate_bucket(store, bucket);
    super::prefix_index::on_delete_bucket(store, bucket);
    let root = bucket_path(store, bucket).ok_or_else(|| invalid("invalid bucket name"))?;
    if !super::blob_pack::bucket_is_empty(store, bucket) {
        return Err(invalid("bucket not empty"));
    }
    let mut keys = Vec::new();
    walk(&root, "", &mut keys)?;
    if !keys.is_empty() {
        return Err(invalid("bucket not empty"));
    }
    super::blob_pack::delete_bucket_sync(store, bucket);
    fs::remove_dir_all(&root)?;
    let mp_dir = store.root.join(".multipart").join(bucket);
    if mp_dir.exists() {
        let _ = fs::remove_dir_all(&mp_dir);
    }
    Ok(())
}

/// All bucket names (first-level directories, `.`-prefixed skipped).
pub fn list_buckets(store: &ObjectStore) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(&store.root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// Staging pair for one upload: `(tmp, final)`, parents created. The
/// tmp name lives in the SAME directory (renames must not cross
/// filesystems) and carries a global counter (no collisions).
pub fn stage_paths(store: &ObjectStore, bucket: &str, key: &str) -> io::Result<(PathBuf, PathBuf)> {
    let final_path =
        object_path(store, bucket, key).ok_or_else(|| invalid("invalid bucket or key"))?;
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = final_path.file_name().unwrap_or_default().to_string_lossy();
    Ok((
        final_path.with_file_name(format!("{name}.{n}.tmp")),
        final_path,
    ))
}

/// Sidecar path for an object path: `<obj>.s3meta.json`.
pub(crate) fn sidecar_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}.s3meta.json"))
}

/// Publish a staged upload atomically: fsync the staged bytes (the
/// caller already wrote them), rename over the final path, fsync the
/// parent, and only THEN durably write the sidecar. The sidecar lands
/// after the object, so a reader that sees a sidecar never sees it
/// point at a missing file -- the crash-ordering argument of
/// `rcache/store_snapshot.rs::write_durably`, applied to (object
/// bytes, metadata) instead of (data file, meta record).
/// Publish staged upload atomically (`15-3`): `sync_data` on data + sidecar
/// BEFORE either rename, rename object BEFORE sidecar (preserving strict crash
/// ordering: sidecar never points at a missing object), then ONE directory
/// `sync_all` instead of 4 redundant fsyncs.
pub fn commit(dst: &Path, tmp: &Path, etag: &str, content_type: &str) -> io::Result<()> {
    File::open(tmp)?.sync_data()?;
    commit_synced(dst, tmp, etag, content_type)
}

/// Publish an already-`sync_data()`d staged file (`19-4` streaming PUT fast path).
pub fn commit_synced(dst: &Path, tmp: &Path, etag: &str, content_type: &str) -> io::Result<()> {
    let sc = sidecar_path(dst);
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let sc_name = sc.file_name().unwrap_or_default().to_string_lossy();
    let sc_tmp = sc.with_file_name(format!("{sc_name}.{n}.tmp"));
    let meta_bytes =
        serde_json::to_vec(&serde_json::json!({"etag": etag, "content_type": content_type}))
            .unwrap_or_default();
    {
        let mut f = File::create(&sc_tmp)?;
        f.write_all(&meta_bytes)?;
        f.sync_data()?;
    }
    fs::rename(tmp, dst)?;
    if let Err(e) = fs::rename(&sc_tmp, &sc) {
        let _ = fs::remove_file(&sc_tmp);
        return Err(e);
    }
    if let Some(dir) = dst.parent() {
        super::meta_cache::sync_dir_coalesced(dir)?;
    }
    Ok(())
}

/// Single-hop fast durable PUT for payloads `<= 256 KiB` (`15-3`): writes data and
/// sidecar tmp files, calls `sync_data()` on both before renaming data then sidecar
/// (strict crash ordering: sidecar never visible before data), coalesces parent
/// directory `sync_all()` across concurrent writers, and populates `meta_cache`.
pub fn put_bytes_fast(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    data: &[u8],
    etag: &str,
    content_type: &str,
) -> io::Result<ObjectMeta> {
    let dst = object_path(store, bucket, key).ok_or_else(|| invalid("invalid bucket or key"))?;
    if let Some(parent) = dst.parent() {
        super::meta_cache::ensure_dir_cached(parent)?;
    }
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dst.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dst.with_file_name(format!("{name}.{n}.tmp"));
    let sc = sidecar_path(&dst);
    let sc_name = sc.file_name().unwrap_or_default().to_string_lossy();
    let sc_tmp = sc.with_file_name(format!("{sc_name}.{n}.tmp"));
    let meta_bytes =
        serde_json::to_vec(&serde_json::json!({"etag": etag, "content_type": content_type}))
            .unwrap_or_default();
    let mut f = File::create(&tmp)?;
    f.write_all(data)?;
    let mut sf = File::create(&sc_tmp)?;
    sf.write_all(&meta_bytes)?;
    f.sync_data()?;
    sf.sync_data()?;
    drop(f);
    drop(sf);
    if let Err(e) = fs::rename(&tmp, &dst) {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_file(&sc_tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&sc_tmp, &sc) {
        let _ = fs::remove_file(&sc_tmp);
        return Err(e);
    }
    if let Some(dir) = dst.parent() {
        super::meta_cache::sync_dir_coalesced(dir)?;
    }
    let (sc_mtime_ns, mtime_ms) = match fs::symlink_metadata(&sc) {
        Ok(m) => {
            let ns = super::meta_cache::mtime_ns(&m);
            let ms = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or_else(super::now_ms);
            (ns, ms)
        }
        Err(_) => (0, super::now_ms()),
    };
    let meta = ObjectMeta {
        key: key.to_string(),
        size: data.len() as u64,
        etag: etag.to_string(),
        last_modified_ms: mtime_ms,
        content_type: content_type.to_string(),
    };
    super::blob_pack::mark_legacy_bucket(store, bucket);
    super::blob_pack::delete_if_present(store, bucket, key);
    super::meta_cache::put(store, bucket, key, meta.clone(), sc_mtime_ns);
    super::prefix_index::on_put(store, bucket, meta.clone());
    Ok(meta)
}

/// Copy `src` into `(bucket, key)` streaming through a 64 KiB buffer
/// with a running md5; the etag is the quoted md5 hex.
pub fn put_file(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    src: &Path,
    content_type: &str,
) -> io::Result<PutResult> {
    let mut reader = File::open(src)?;
    let (tmp, final_path) = stage_paths(store, bucket, key)?;
    let mut out = File::create(&tmp)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        size += n as u64;
    }
    out.sync_all()?;
    drop(out);
    let etag = format!("\"{}\"", hex::encode(hasher.finalize()));
    commit(&final_path, &tmp, &etag, content_type)?;
    super::meta_cache::refresh_from_dst(store, bucket, key, &final_path);
    Ok(PutResult { etag, size })
}


#[cfg(test)]
#[path = "object_tests.rs"]
mod tests;
