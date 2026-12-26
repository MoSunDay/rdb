//! Binary frame codec, in-memory segment index, and CRC32C crash-recovery replay
//! for S3 small-object Append-Only BlobPack WAL (`17-1`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;

use super::object::ObjectMeta;
use crate::kafka::record::crc32c;

pub(crate) const MAGIC: [u8; 4] = *b"S3BP";
pub(crate) const VERSION: u8 = 1;
pub(crate) const OP_PUT: u8 = 1;
pub(crate) const OP_DEL: u8 = 2;
pub(crate) const OP_DEL_BUCKET: u8 = 3;
pub(crate) const OP_NOP: u8 = 4;
pub(crate) const HEADER_LEN: usize = 32;

/// Located object inside a BlobPack segment file.
#[derive(Clone)]
pub(crate) struct PackEntry {
    pub(crate) seg_id: u64,
    pub(crate) data_off: u64,
    pub(crate) data_len: u32,
    pub(crate) frame_len: u64,
    pub(crate) meta: ObjectMeta,
}

/// Cached open read handle + accounting for one segment file.
pub(crate) struct SegmentHandle {
    pub(crate) file: Arc<File>,
    pub(crate) size: u64,
    pub(crate) dead_bytes: u64,
}

/// Lock-free read index across all active & sealed BlobPack segments.
#[derive(Default)]
pub(crate) struct BlobPackIndex {
    pub(crate) buckets: DashMap<String, DashMap<String, PackEntry>>,
    pub(crate) segments: DashMap<u64, SegmentHandle>,
}

impl BlobPackIndex {
    pub(crate) fn get(&self, bucket: &str, key: &str) -> Option<PackEntry> {
        let b = self.buckets.get(bucket)?;
        b.get(key).map(|e| e.value().clone())
    }

    pub(crate) fn insert_put(&self, bucket: &str, key: &str, entry: PackEntry) {
        let old = if let Some(b) = self.buckets.get(bucket) {
            b.insert(key.to_string(), entry)
        } else {
            let m = DashMap::new();
            m.insert(key.to_string(), entry);
            self.buckets.insert(bucket.to_string(), m);
            None
        };
        if let Some(prev) = old {
            self.mark_dead(prev.seg_id, prev.frame_len);
        }
    }

    pub(crate) fn remove_key(&self, bucket: &str, key: &str) -> bool {
        let Some(b) = self.buckets.get(bucket) else {
            return false;
        };
        if let Some((_, prev)) = b.remove(key) {
            self.mark_dead(prev.seg_id, prev.frame_len);
            true
        } else {
            false
        }
    }

    pub(crate) fn remove_bucket(&self, bucket: &str) {
        if let Some((_, b)) = self.buckets.remove(bucket) {
            for e in b.iter() {
                self.mark_dead(e.value().seg_id, e.value().frame_len);
            }
        }
    }

    pub(crate) fn mark_dead(&self, seg_id: u64, bytes: u64) {
        if let Some(mut s) = self.segments.get_mut(&seg_id) {
            s.dead_bytes = s.dead_bytes.saturating_add(bytes);
        }
    }

    pub(crate) fn register_segment(&self, seg_id: u64, file: Arc<File>, size: u64) {
        self.segments.insert(
            seg_id,
            SegmentHandle {
                file,
                size,
                dead_bytes: 0,
            },
        );
    }

    pub(crate) fn grow_segment(&self, seg_id: u64, new_size: u64) {
        if let Some(mut s) = self.segments.get_mut(&seg_id) {
            s.size = new_size;
        }
    }
}

/// Encode one self-describing, CRC32C-protected BlobPack record frame.
/// Returns `(frame_bytes, data_offset_within_frame)`.
pub(crate) fn encode_frame(
    op: u8,
    mtime_ms: i64,
    bucket: &str,
    key: &str,
    etag: &str,
    content_type: &str,
    data: &[u8],
) -> io::Result<(Vec<u8>, u64)> {
    let b = bucket.as_bytes();
    let k = key.as_bytes();
    let e = etag.as_bytes();
    let c = content_type.as_bytes();
    if b.len() > u16::MAX as usize
        || k.len() > u16::MAX as usize
        || e.len() > u16::MAX as usize
        || c.len() > u16::MAX as usize
        || data.len() > u32::MAX as usize
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "blob_pack frame field exceeds header bounds",
        ));
    }
    let meta_len = b.len() + k.len() + e.len() + c.len();
    let data_off = (HEADER_LEN + meta_len) as u64;
    let total = HEADER_LEN + meta_len + data.len();
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&MAGIC);
    buf.push(VERSION);
    buf.push(op);
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // crc32c placeholder [8..12]
    buf.extend_from_slice(&mtime_ms.to_le_bytes());
    buf.extend_from_slice(&(b.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(k.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(e.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(c.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(b);
    buf.extend_from_slice(k);
    buf.extend_from_slice(e);
    buf.extend_from_slice(c);
    buf.extend_from_slice(data);
    let sum = crc32c(&buf[12..]);
    buf[8..12].copy_from_slice(&sum.to_le_bytes());
    Ok((buf, data_off))
}

pub(crate) fn segment_path(pack_dir: &Path, seg_id: u64) -> PathBuf {
    pack_dir.join(format!("seg_{seg_id:06}.pack"))
}

fn parse_seg_id(name: &str) -> Option<u64> {
    let mid = name.strip_prefix("seg_")?.strip_suffix(".pack")?;
    mid.parse::<u64>().ok()
}

/// Replay all `.blobpack/seg_*.pack` segments in ascending order, verifying
/// CRC32C on every frame and cleanly truncating any torn crash tail (`RPO=0`).
pub(crate) fn replay_dir(pack_dir: &Path) -> io::Result<(BlobPackIndex, u64, File, u64)> {
    fs::create_dir_all(pack_dir)?;
    let mut seg_ids: Vec<u64> = Vec::new();
    for entry in fs::read_dir(pack_dir)? {
        let entry = entry?;
        if let Some(id) = parse_seg_id(&entry.file_name().to_string_lossy()) {
            seg_ids.push(id);
        }
    }
    seg_ids.sort_unstable();

    let index = BlobPackIndex::default();
    let mut last_seg_id = 1u64;
    let mut last_valid_len = 0u64;

    for &seg_id in &seg_ids {
        let path = segment_path(pack_dir, seg_id);
        let valid_len = replay_one_segment(&path, seg_id, &index)?;
        let rd = File::open(&path)?;
        index.register_segment(seg_id, Arc::new(rd), valid_len);
        last_seg_id = seg_id;
        last_valid_len = valid_len;
    }

    let active_id = if seg_ids.is_empty() { 1 } else { last_seg_id };
    let active_path = segment_path(pack_dir, active_id);
    let mut writer = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&active_path)?;
    let actual_len = if seg_ids.is_empty() { 0 } else { last_valid_len };
    writer.set_len(actual_len)?;
    writer.seek(SeekFrom::Start(actual_len))?;
    if seg_ids.is_empty() {
        let rd = File::open(&active_path)?;
        index.register_segment(active_id, Arc::new(rd), 0);
        if let Ok(d) = File::open(pack_dir) {
            let _ = d.sync_all();
        }
    }
    Ok((index, active_id, writer, actual_len))
}

fn replay_one_segment(path: &Path, seg_id: u64, index: &BlobPackIndex) -> io::Result<u64> {
    let mut f = OpenOptions::new().read(true).write(true).open(path)?;
    let file_len = f.metadata()?.len();
    let mut off = 0u64;
    let mut hdr = [0u8; HEADER_LEN];
    let mut payload = Vec::new();

    while off + HEADER_LEN as u64 <= file_len {
        f.seek(SeekFrom::Start(off))?;
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        if hdr[0..4] != MAGIC || hdr[4] != VERSION {
            break;
        }
        let op = hdr[5];
        let flags = u16::from_le_bytes([hdr[6], hdr[7]]);
        let want_crc = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        let mtime_ms = i64::from_le_bytes([
            hdr[12], hdr[13], hdr[14], hdr[15], hdr[16], hdr[17], hdr[18], hdr[19],
        ]);
        let b_len = u16::from_le_bytes([hdr[20], hdr[21]]) as usize;
        let k_len = u16::from_le_bytes([hdr[22], hdr[23]]) as usize;
        let e_len = u16::from_le_bytes([hdr[24], hdr[25]]) as usize;
        let c_len = u16::from_le_bytes([hdr[26], hdr[27]]) as usize;
        let d_len = u32::from_le_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]) as usize;
        let meta_len = b_len + k_len + e_len + c_len;
        let body_len = meta_len + d_len;
        let frame_len = (HEADER_LEN + body_len) as u64;
        if off + frame_len > file_len {
            break;
        }
        if op == OP_NOP {
            if crc32c(&hdr[12..32]) != want_crc {
                break;
            }
            index.mark_dead(seg_id, frame_len);
            off += frame_len;
            continue;
        }
        let check_len = if flags == 1 { meta_len } else { body_len };
        payload.resize(20 + check_len, 0);
        payload[..20].copy_from_slice(&hdr[12..32]);
        if f.read_exact(&mut payload[20..]).is_err() {
            break;
        }
        if crc32c(&payload) != want_crc {
            break;
        }
        let p = &payload[20..];
        let bucket = String::from_utf8_lossy(&p[..b_len]).into_owned();
        let key = String::from_utf8_lossy(&p[b_len..b_len + k_len]).into_owned();
        let etag = String::from_utf8_lossy(&p[b_len + k_len..b_len + k_len + e_len]).into_owned();
        let ct = String::from_utf8_lossy(
            &p[b_len + k_len + e_len..b_len + k_len + e_len + c_len],
        )
        .into_owned();
        let data_off = off + (HEADER_LEN + b_len + k_len + e_len + c_len) as u64;
        match op {
            OP_PUT => {
                let meta = ObjectMeta {
                    key: key.clone(),
                    size: d_len as u64,
                    etag,
                    last_modified_ms: mtime_ms,
                    content_type: ct,
                };
                index.insert_put(
                    &bucket,
                    &key,
                    PackEntry {
                        seg_id,
                        data_off,
                        data_len: d_len as u32,
                        frame_len,
                        meta,
                    },
                );
            }
            OP_DEL => {
                index.remove_key(&bucket, &key);
                index.mark_dead(seg_id, frame_len);
            }
            OP_DEL_BUCKET => {
                index.remove_bucket(&bucket);
                index.mark_dead(seg_id, frame_len);
            }
            _ => break,
        }
        off += frame_len;
    }

    if off < file_len {
        f.set_len(off)?;
        f.sync_data()?;
    }
    Ok(off)
}
