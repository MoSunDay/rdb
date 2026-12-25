//! Local-filesystem staging store for S3 Multipart Uploads (`13-4`).
//!
//! Layout: `<store.root>/.multipart/<bucket>/<upload_id>/{meta.json, part_00001.bin, part_00001.json}`.
//! Dot-prefixed `.multipart` is invisible to `ListBuckets` and `ListObjectsV2`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use super::http::BODY_TIMEOUT;
use super::multipart_xml::{PartInfo, UploadInfo};
use super::now_ms;
use super::object::{self, ObjectStore};

const ASSEMBLE_BUF_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UploadMeta {
    pub(crate) bucket: String,
    pub(crate) key: String,
    pub(crate) content_type: String,
    pub(crate) initiated_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PartSidecar {
    pub(crate) part_number: u32,
    pub(crate) etag: String,
    pub(crate) md5_hex: String,
    pub(crate) size: u64,
    pub(crate) last_modified_ms: i64,
}

/// Strict uploadId validator: 1..=128 ASCII `[A-Za-z0-9_-]`.
/// Rejects `.`, `/`, `\`, NUL and any path-traversal sequence.
pub(crate) fn valid_upload_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn new_upload_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut h = Md5::new();
    h.update(now_ms().to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(n.to_le_bytes());
    format!("mp-{}", hex::encode(h.finalize()))
}

pub(crate) fn bucket_staging_dir(store: &ObjectStore, bucket: &str) -> Option<PathBuf> {
    object::valid_bucket_name(bucket).then(|| store.root.join(".multipart").join(bucket))
}

pub(crate) fn upload_dir(store: &ObjectStore, bucket: &str, upload_id: &str) -> Option<PathBuf> {
    if !valid_upload_id(upload_id) {
        return None;
    }
    bucket_staging_dir(store, bucket).map(|d| d.join(upload_id))
}

pub(crate) fn part_bin_path(udir: &Path, part_num: u32) -> PathBuf {
    udir.join(format!("part_{part_num:05}.bin"))
}

pub(crate) fn part_meta_path(udir: &Path, part_num: u32) -> PathBuf {
    udir.join(format!("part_{part_num:05}.json"))
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)
}

pub(crate) fn load_upload_meta(udir: &Path, bucket: &str, key: &str) -> Option<UploadMeta> {
    let raw = fs::read(udir.join("meta.json")).ok()?;
    let meta: UploadMeta = serde_json::from_slice(&raw).ok()?;
    (meta.bucket == bucket && meta.key == key).then_some(meta)
}

pub(crate) fn scan_uploads(store: &ObjectStore, bucket: &str, prefix: &str) -> Vec<UploadInfo> {
    let mut uploads = Vec::new();
    if let Some(dir) = bucket_staging_dir(store, bucket) {
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let uid = ent.file_name().to_string_lossy().into_owned();
                if !valid_upload_id(&uid) {
                    continue;
                }
                let Ok(raw) = fs::read(ent.path().join("meta.json")) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_slice::<UploadMeta>(&raw) else {
                    continue;
                };
                if meta.bucket == bucket && meta.key.starts_with(prefix) {
                    uploads.push(UploadInfo {
                        key: meta.key,
                        upload_id: uid,
                        initiated_ms: meta.initiated_ms,
                    });
                }
            }
        }
    }
    uploads.sort_by(|a, b| a.key.cmp(&b.key).then(a.initiated_ms.cmp(&b.initiated_ms)));
    uploads
}

pub(crate) fn scan_parts(udir: &Path) -> Vec<PartInfo> {
    let mut parts = Vec::new();
    if let Ok(rd) = fs::read_dir(udir) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if !name.starts_with("part_") || !name.ends_with(".json") {
                continue;
            }
            if let Ok(raw) = fs::read(ent.path()) {
                if let Ok(sc) = serde_json::from_slice::<PartSidecar>(&raw) {
                    parts.push(PartInfo {
                        part_number: sc.part_number,
                        etag: sc.etag,
                        size: sc.size,
                        last_modified_ms: sc.last_modified_ms,
                    });
                }
            }
        }
    }
    parts.sort_by_key(|p| p.part_number);
    parts
}

pub(crate) fn assemble_parts(part_files: &[PathBuf], dst_tmp: &Path) -> io::Result<()> {
    let mut out = File::create(dst_tmp)?;
    let mut buf = vec![0u8; ASSEMBLE_BUF_BYTES];
    for p in part_files {
        let mut inp = File::open(p)?;
        loop {
            let n = inp.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
        }
    }
    out.sync_all()
}

pub(crate) async fn read_body_bytes(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    len: u64,
) -> io::Result<Vec<u8>> {
    let target = len as usize;
    let mut out = Vec::with_capacity(target);
    let take = leftover.len().min(target);
    if take > 0 {
        out.extend_from_slice(&leftover[..take]);
        leftover.drain(..take);
    }
    let mut buf = [0u8; 8192];
    while out.len() < target {
        let want = (target - out.len()).min(buf.len());
        let n = tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut buf[..want]))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "body timeout"))??;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client closed before body finished",
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}
