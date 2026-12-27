//! Ordered ORkv Meta Plane key schema & compact metadata records (`22-2`).
//!
//! All keys live exclusively in `storage_port::keyspace::CF_SYS` under the non-ASCII
//! prefix `\x00rdb_ext_meta/`, guaranteeing strict isolation from user Redis/KV (`CF_KV`)
//! and SQL (`CF_SQL_ROW` / `CF_SQL_IDX`) namespaces and `FLUSHDB`.

use serde::{Deserialize, Serialize};

use crate::storage_port::keyspace::{CfId, CF_SYS};

use super::types::{ExtentId, ExtentState, ReplicaTarget};

/// Dedicated Column Family for Extent Meta Plane (isolated from user KV/SQL).
pub const META_CF: CfId = CF_SYS;
/// Isolated internal key prefix (`0x00` lead byte < `'0'`).
pub const META_PREFIX: &[u8] = b"\x00rdb_ext_meta/";
/// Maximum S3 object size stored inline inside ORkv Meta Value (16 KiB, zero data-plane RTT).
pub const INLINE_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketMeta {
    pub name: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRef {
    pub extent_id: ExtentId,
    pub offset: u64,
    pub len: u32,
    pub crc32c: u32,
    pub replicas: Vec<ReplicaTarget>,
}

/// Optional Reed-Solomon EC stripe descriptor for cold sealed extents (`22-5` ready).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcStripeRef {
    pub data_shards: u8,
    pub parity_shards: u8,
    pub stripe_bytes: u32,
    pub shard_extents: Vec<(ExtentId, ReplicaTarget)>,
    #[serde(default)]
    pub orig_bytes: u64,
    #[serde(default)]
    pub stripe_orig_lens: Vec<u32>,
    #[serde(default)]
    pub shard_offsets: Vec<Vec<u64>>,
    #[serde(default)]
    pub shard_crcs: Vec<Vec<u32>>,
}

/// S3 Object Manifest stored in ORkv Meta Plane (`<= 16 KiB` inline OR Extent `chunks`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectManifest {
    pub key: String,
    pub size: u64,
    pub etag: String,
    pub content_type: String,
    pub version_id: u64,
    pub last_modified_ms: u64,
    pub inline_data: Option<Vec<u8>>,
    pub chunks: Vec<ChunkRef>,
}

impl ObjectManifest {
    #[inline]
    pub fn is_inline(&self) -> bool {
        self.inline_data.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartSessionMeta {
    pub bucket: String,
    pub key: String,
    pub upload_id: String,
    pub content_type: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartPartMeta {
    pub part_number: u32,
    pub etag: String,
    pub size: u64,
    pub chunk: ChunkRef,
    #[serde(default)]
    pub extra_chunks: Vec<ChunkRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSegmentMeta {
    pub extent_id: ExtentId,
    pub replicas: Vec<ReplicaTarget>,
    pub base_offset: u64,
    pub end_offset: u64,
    pub min_ts: i64,
    pub max_ts: i64,
    pub sealed: bool,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerGroupOffsetMeta {
    pub offset: i64,
    pub metadata: String,
    pub commit_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerStateMeta {
    pub epoch: i16,
    pub last_seq: i32,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmqpQueueSegMeta {
    pub extent_id: ExtentId,
    pub replicas: Vec<ReplicaTarget>,
    pub first_delivery_id: u64,
    pub acked_up_to: u64,
    pub sealed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmqpQueueCursorMeta {
    pub head_offset: u64,
    #[serde(default)]
    pub acked_ranges: Vec<(u64, u64)>,
    pub updated_ms: u64,
}

/// Immutable large snapshot manifest stored in ORkv Meta Plane (`22-4`: HNSW / columnar).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub namespace: String,
    pub name: String,
    pub kind: String,
    pub version: u64,
    pub fingerprint: u64,
    pub total_bytes: u64,
    pub crc32c: u32,
    pub created_ms: u64,
    pub chunks: Vec<ChunkRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_chunk_lens: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtentMeta {
    pub extent_id: ExtentId,
    pub state: ExtentState,
    pub epoch: u64,
    pub size: u64,
    pub live_bytes: u64,
    pub dead_bytes: u64,
    pub refcount: u64,
    pub replicas: Vec<ReplicaTarget>,
    pub ec_stripe: Option<EcStripeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcQueueEntry {
    pub extent_id: ExtentId,
    pub epoch: u64,
    pub replicas: Vec<ReplicaTarget>,
    pub enqueued_ms: u64,
    pub reason: String,
}

/// One cluster-wide ordered `ListObjectsV2` page served straight from ORkv Meta Plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaListPage {
    pub objects: Vec<ObjectManifest>,
    pub common_prefixes: Vec<String>,
    pub truncated: bool,
    pub next_after: Option<String>,
}

pub fn bucket_prefix() -> Vec<u8> {
    [META_PREFIX, b"b/"].concat()
}

pub fn bucket_key(bucket: &str) -> Vec<u8> {
    [META_PREFIX, b"b/", bucket.as_bytes()].concat()
}

pub fn object_bucket_prefix(bucket: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 2 + bucket.len() + 1);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"o/");
    k.extend_from_slice(bucket.as_bytes());
    k.push(0);
    k
}

pub fn object_key(bucket: &str, key: &str) -> Vec<u8> {
    let mut k = object_bucket_prefix(bucket);
    k.extend_from_slice(key.as_bytes());
    k
}

pub fn mp_session_prefix(bucket: &str, upload_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 2 + bucket.len() + 1 + upload_id.len() + 1);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"m/");
    k.extend_from_slice(bucket.as_bytes());
    k.push(0);
    k.extend_from_slice(upload_id.as_bytes());
    k.push(0);
    k
}

pub fn mp_session_key(bucket: &str, upload_id: &str) -> Vec<u8> {
    let mut k = mp_session_prefix(bucket, upload_id);
    k.extend_from_slice(b"meta");
    k
}

pub fn mp_part_key(bucket: &str, upload_id: &str, part_no: u32) -> Vec<u8> {
    let mut k = mp_session_prefix(bucket, upload_id);
    k.extend_from_slice(format!("p{part_no:05}").as_bytes());
    k
}

pub fn kafka_part_prefix(topic: &str, part: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 2 + topic.len() + 5);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"k/");
    k.extend_from_slice(topic.as_bytes());
    k.push(0);
    k.extend_from_slice(&part.to_be_bytes());
    k
}

pub fn kafka_seg_key(topic: &str, part: u32, base_offset: u64) -> Vec<u8> {
    let mut k = kafka_part_prefix(topic, part);
    k.extend_from_slice(&base_offset.to_be_bytes());
    k
}

pub fn kafka_cg_key(group: &str, topic: &str, part: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 3 + group.len() + 1 + topic.len() + 5);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"cg/");
    k.extend_from_slice(group.as_bytes());
    k.push(0);
    k.extend_from_slice(topic.as_bytes());
    k.push(0);
    k.extend_from_slice(&part.to_be_bytes());
    k
}

pub fn kafka_pe_key(producer_id: i64) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 3 + 8);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"pe/");
    k.extend_from_slice(&producer_id.to_be_bytes());
    k
}

/// Partition-scoped idempotent Producer key (`23-3`): isolates sequences across partitions.
pub fn kafka_pe_part_key(topic: &str, part: u32, producer_id: i64) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 4 + topic.len() + 1 + 4 + 8);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"pep/");
    k.extend_from_slice(topic.as_bytes());
    k.push(0);
    k.extend_from_slice(&part.to_be_bytes());
    k.extend_from_slice(&producer_id.to_be_bytes());
    k
}

pub fn amqp_queue_prefix(vhost: &str, queue: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 2 + vhost.len() + 1 + queue.len() + 1);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"q/");
    k.extend_from_slice(vhost.as_bytes());
    k.push(0);
    k.extend_from_slice(queue.as_bytes());
    k.push(0);
    k
}

pub fn amqp_qseg_key(vhost: &str, queue: &str, seg_id: u64) -> Vec<u8> {
    let mut k = amqp_queue_prefix(vhost, queue);
    k.extend_from_slice(&seg_id.to_be_bytes());
    k
}

pub fn amqp_cursor_key(vhost: &str, queue: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 3 + vhost.len() + 1 + queue.len());
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"qc/");
    k.extend_from_slice(vhost.as_bytes());
    k.push(0);
    k.extend_from_slice(queue.as_bytes());
    k
}

pub fn snapshot_prefix(namespace: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(META_PREFIX.len() + 3 + namespace.len() + 1);
    k.extend_from_slice(META_PREFIX);
    k.extend_from_slice(b"sn/");
    k.extend_from_slice(namespace.as_bytes());
    k.push(0);
    k
}

pub fn snapshot_key(namespace: &str, name: &str) -> Vec<u8> {
    let mut k = snapshot_prefix(namespace);
    k.extend_from_slice(name.as_bytes());
    k
}

pub fn extent_ledger_prefix() -> Vec<u8> {
    [META_PREFIX, b"e/"].concat()
}

pub fn extent_ledger_key(extent_id: ExtentId) -> Vec<u8> {
    let mut k = extent_ledger_prefix();
    k.extend_from_slice(&extent_id.to_be_bytes());
    k
}

pub fn gc_queue_prefix() -> Vec<u8> {
    [META_PREFIX, b"gc/"].concat()
}

pub fn gc_queue_key(extent_id: ExtentId) -> Vec<u8> {
    let mut k = gc_queue_prefix();
    k.extend_from_slice(&extent_id.to_be_bytes());
    k
}

/// Compute exclusive upper bound for a byte prefix (`None` if all `0xFF`).
pub fn meta_prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.last_mut() {
        if *last < 0xFF {
            *last += 1;
            return Some(out);
        }
        out.pop();
    }
    None
}

const OMN1_MAGIC: [u8; 4] = *b"OMN1";

#[derive(Serialize)]
struct ObjectManifestHeader<'a> {
    key: &'a str,
    size: u64,
    etag: &'a str,
    content_type: &'a str,
    version_id: u64,
    last_modified_ms: u64,
    inline_data: Option<&'a [u8]>,
    chunks: &'a [ChunkRef],
}

const OMN2_MAGIC: [u8; 4] = *b"OMN2";

#[derive(Serialize, Deserialize)]
struct Omn2Header {
    key: String,
    size: u64,
    etag: String,
    content_type: String,
    version_id: u64,
    last_modified_ms: u64,
    rep_sets: Vec<Vec<ReplicaTarget>>,
}

/// Compact binary framing: `OMN1` for Inline (`<= 16 KiB`) and `OMN2` for multi-chunk objects
/// (deduplicates `replicas` table + packs each `ChunkRef` into 26 B, 7.5x smaller & fits inline ORkv WAL, `27-3`).
pub(crate) fn encode_object_manifest(m: &ObjectManifest) -> super::types::ExtentResult<Vec<u8>> {
    if let Some(ref inline) = m.inline_data {
        let hdr = ObjectManifestHeader {
            key: &m.key, size: m.size, etag: &m.etag, content_type: &m.content_type,
            version_id: m.version_id, last_modified_ms: m.last_modified_ms,
            inline_data: None, chunks: &m.chunks,
        };
        let hb = serde_json::to_vec(&hdr)
            .map_err(|e| super::types::ExtentError::Protocol(format!("meta encode: {e}")))?;
        let mut out = Vec::with_capacity(8 + hb.len() + inline.len());
        out.extend_from_slice(&OMN1_MAGIC);
        out.extend_from_slice(&(hb.len() as u32).to_le_bytes());
        out.extend_from_slice(&hb);
        out.extend_from_slice(inline);
        Ok(out)
    } else if m.chunks.len() >= 4 {
        let mut rep_sets: Vec<Vec<ReplicaTarget>> = Vec::with_capacity(2);
        let mut r_idxs: Vec<u16> = Vec::with_capacity(m.chunks.len());
        for c in &m.chunks {
            let pos = rep_sets.iter().position(|r| r == &c.replicas).unwrap_or_else(|| {
                rep_sets.push(c.replicas.clone());
                rep_sets.len() - 1
            });
            if pos > usize::from(u16::MAX) {
                return serde_json::to_vec(m).map_err(|e| super::types::ExtentError::Protocol(format!("meta encode: {e}")));
            }
            r_idxs.push(pos as u16);
        }
        let hdr = Omn2Header {
            key: m.key.clone(), size: m.size, etag: m.etag.clone(), content_type: m.content_type.clone(),
            version_id: m.version_id, last_modified_ms: m.last_modified_ms, rep_sets,
        };
        let hb = serde_json::to_vec(&hdr)
            .map_err(|e| super::types::ExtentError::Protocol(format!("meta encode: {e}")))?;
        let mut out = Vec::with_capacity(12 + hb.len() + m.chunks.len() * 26);
        out.extend_from_slice(&OMN2_MAGIC);
        out.extend_from_slice(&(hb.len() as u32).to_le_bytes());
        out.extend_from_slice(&hb);
        out.extend_from_slice(&(m.chunks.len() as u32).to_le_bytes());
        for (c, ridx) in m.chunks.iter().zip(r_idxs) {
            out.extend_from_slice(&c.extent_id.to_le_bytes());
            out.extend_from_slice(&c.offset.to_le_bytes());
            out.extend_from_slice(&c.len.to_le_bytes());
            out.extend_from_slice(&c.crc32c.to_le_bytes());
            out.extend_from_slice(&ridx.to_le_bytes());
        }
        Ok(out)
    } else {
        serde_json::to_vec(m)
            .map_err(|e| super::types::ExtentError::Protocol(format!("meta encode: {e}")))
    }
}

/// Decode [`ObjectManifest`] supporting `OMN1`, `OMN2`, and legacy raw JSON.
pub(crate) fn decode_object_manifest(raw: &[u8]) -> super::types::ExtentResult<ObjectManifest> {
    if raw.len() >= 8 && raw[0..4] == OMN1_MAGIC {
        let hlen = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
        if 8 + hlen > raw.len() {
            return Err(super::types::ExtentError::Protocol("truncated OMN1 manifest".into()));
        }
        let mut m: ObjectManifest = serde_json::from_slice(&raw[8..8 + hlen])
            .map_err(|e| super::types::ExtentError::Protocol(format!("meta decode: {e}")))?;
        m.inline_data = Some(raw[8 + hlen..].to_vec());
        Ok(m)
    } else if raw.len() >= 12 && raw[0..4] == OMN2_MAGIC {
        let hlen = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
        if 12 + hlen > raw.len() {
            return Err(super::types::ExtentError::Protocol("truncated OMN2 manifest".into()));
        }
        let hdr: Omn2Header = serde_json::from_slice(&raw[8..8 + hlen])
            .map_err(|e| super::types::ExtentError::Protocol(format!("meta decode: {e}")))?;
        let pos0 = 8 + hlen;
        let cnt = u32::from_le_bytes([raw[pos0], raw[pos0 + 1], raw[pos0 + 2], raw[pos0 + 3]]) as usize;
        let body = &raw[pos0 + 4..];
        if body.len() != cnt * 26 {
            return Err(super::types::ExtentError::Protocol("truncated OMN2 chunk table".into()));
        }
        let mut chunks = Vec::with_capacity(cnt);
        for rec in body.as_chunks::<26>().0 {
            let extent_id = u64::from_le_bytes([rec[0], rec[1], rec[2], rec[3], rec[4], rec[5], rec[6], rec[7]]);
            let offset = u64::from_le_bytes([rec[8], rec[9], rec[10], rec[11], rec[12], rec[13], rec[14], rec[15]]);
            let len = u32::from_le_bytes([rec[16], rec[17], rec[18], rec[19]]);
            let crc32c = u32::from_le_bytes([rec[20], rec[21], rec[22], rec[23]]);
            let ridx = u16::from_le_bytes([rec[24], rec[25]]) as usize;
            let replicas = hdr.rep_sets.get(ridx).cloned()
                .ok_or_else(|| super::types::ExtentError::Protocol("invalid OMN2 replica set index".into()))?;
            chunks.push(ChunkRef { extent_id, offset, len, crc32c, replicas });
        }
        Ok(ObjectManifest {
            key: hdr.key, size: hdr.size, etag: hdr.etag, content_type: hdr.content_type,
            version_id: hdr.version_id, last_modified_ms: hdr.last_modified_ms, inline_data: None, chunks,
        })
    } else {
        serde_json::from_slice(raw)
            .map_err(|e| super::types::ExtentError::Protocol(format!("meta decode: {e}")))
    }
}
