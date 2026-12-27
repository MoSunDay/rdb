//! S3 local object head, checked delete, directory pruning & listing (`32-3` split from `object.rs`).

use std::fs;
use std::io;
use std::path::Path;

use super::super::{blob_pack, meta_cache, prefix_index};
use super::*;

/// Stat an object + its sidecar. A missing sidecar degrades to a
/// `"<size>-<mtime_secs>"` etag and `application/octet-stream`.
pub fn head(store: &ObjectStore, bucket: &str, key: &str) -> Option<ObjectMeta> {
    if let Some(hit) = blob_pack::head(store, bucket, key) {
        return Some(hit);
    }
    if let Some(hit) = meta_cache::get(store, bucket, key) {
        return Some(hit);
    }
    let path = object_path(store, bucket, key)?;
    let md = fs::symlink_metadata(&path).ok()?;
    if !md.file_type().is_file() {
        return None;
    }
    let size = md.len();
    let mtime_ms = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)?;
    let fallback = || {
        (
            format!("\"{size}-{}\"", mtime_ms / 1000),
            "application/octet-stream".to_string(),
        )
    };
    let sc_path = sidecar_path(&path);
    let sc_mtime = fs::symlink_metadata(&sc_path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| meta_cache::mtime_ns(&m));
    let (etag, content_type, had_sidecar) = fs::read(&sc_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| {
            Some((
                v["etag"].as_str()?.to_string(),
                v["content_type"].as_str()?.to_string(),
                true,
            ))
        })
        .unwrap_or_else(|| {
            let (e, ct) = fallback();
            (e, ct, false)
        });
    let meta = ObjectMeta {
        key: key.to_string(),
        size,
        etag,
        last_modified_ms: mtime_ms,
        content_type,
    };
    if had_sidecar {
        if let Some(mt) = sc_mtime {
            meta_cache::put(store, bucket, key, meta.clone(), mt);
        }
    }
    Some(meta)
}

/// Store a small object directly into standalone `BlobPack` with `SyncMode::Full` `fdatasync`.
pub fn put_packed(
    store: &ObjectStore,
    bucket: &str,
    key: &str,
    data: &[u8],
    etag: &str,
    content_type: &str,
) -> io::Result<ObjectMeta> {
    blob_pack::put_sync(store, bucket, key, data, etag, content_type)
}

/// Delete an object and its sidecar; `true` when the object existed.
/// Directories left empty by the delete are pruned back to (but never
/// including) the bucket root, so an emptied bucket stays deletable.
pub fn delete_checked(store: &ObjectStore, bucket: &str, key: &str) -> io::Result<bool> {
    meta_cache::invalidate(store, bucket, key);
    prefix_index::on_delete(store, bucket, key);
    let packed = blob_pack::delete_sync(store, bucket, key);
    let Some(path) = object_path(store, bucket, key) else { return Ok(packed); };
    let existed = match fs::remove_file(&path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    let _ = fs::remove_file(sidecar_path(&path));
    if existed { prune_empty_dirs(&store.root.join(bucket), &path); }
    Ok(packed || existed)
}
/// Batch-delete valid keys in one `BlobPack` `fdatasync` wave, unlinking only legacy flat files (`33-3`).
pub fn delete_batch_checked(
    store: &ObjectStore,
    bucket: &str,
    keys: &[String],
) -> Vec<io::Result<bool>> {
    if keys.is_empty() {
        return Vec::new();
    }
    for key in keys {
        meta_cache::invalidate(store, bucket, key);
        prefix_index::on_delete(store, bucket, key);
    }
    let (packed_hits, clean_bucket) = match blob_pack::delete_batch_sync(store, bucket, keys) {
        Ok(res) => res,
        Err(e) => {
            let msg = e.to_string();
            let kind = e.kind();
            return keys
                .iter()
                .map(|_| Err(io::Error::new(kind, msg.clone())))
                .collect();
        }
    };
    let mut out = Vec::with_capacity(keys.len());
    let bucket_root = store.root.join(bucket);
    for (key, packed) in keys.iter().zip(packed_hits) {
        if clean_bucket {
            out.push(Ok(packed));
            continue;
        }
        let Some(path) = object_path(store, bucket, key) else {
            out.push(Ok(packed));
            continue;
        };
        let existed = match fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                out.push(Err(e));
                continue;
            }
        };
        let _ = fs::remove_file(sidecar_path(&path));
        if existed {
            prune_empty_dirs(&bucket_root, &path);
        }
        out.push(Ok(packed || existed));
    }
    out
}

pub fn delete(store: &ObjectStore, bucket: &str, key: &str) -> bool {
    delete_checked(store, bucket, key).unwrap_or(false)
}

/// Remove `file`'s now-empty ancestor directories up to `root`
/// (`remove_dir` only succeeds on an empty dir, so this can never
/// drop a directory that still holds an object).
fn prune_empty_dirs(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || fs::remove_dir(d).is_err() {
            return;
        }
        dir = d.parent();
    }
}

/// Recursively collect relative keys: skip `.`-prefixed entries and
/// `*.s3meta.json` sidecars, never follow symlinks, files only.
pub(crate) fn walk_disk_keys(dir: &Path, rel: &str, out: &mut Vec<String>) -> io::Result<()> {
    walk(dir, rel, out)
}

pub(super) fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.ends_with(".s3meta.json") {
            continue;
        }
        let rel_name = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let ft = entry.file_type()?;
        if ft.is_dir() {
            walk(&entry.path(), &rel_name, out)?;
        } else if ft.is_file() {
            out.push(rel_name);
        }
    }
    Ok(())
}

/// ListObjects core: byte-sorted keys, prefix filter, delimiter
/// folding into deduplicated common prefixes, at most `max_keys`
/// entries (objects + prefixes) per page; `max_keys == 0` -> empty,
/// non-truncated page (S3 semantics).
pub fn list(
    store: &ObjectStore,
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    max_keys: usize,
) -> io::Result<ListPage> {
    prefix_index::list_page_after(store, bucket, prefix, delimiter, "", max_keys)
}

/// Percent-encode one component set: keep [A-Za-z0-9.-_~/] (the S3
/// encoding-type=url safe set), `%XX` (uppercase hex) for the rest.
pub fn percent_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

