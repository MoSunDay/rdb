//! Binary `LOGE` envelope codec, remote replica stat, and sparse index hydration (`22-4`).

use std::sync::Arc;

use super::local_store::local_stat;
use super::meta_schema::LogSegmentMeta;
use super::meta_plane::ExtentMetaPlane;
use super::read_router::{smart_extent_len, smart_read_range};
use super::repl_client::{extent_rpc, ReplicatedExtentCluster};
use super::repl_proto::{response_err_to_extent_error, ExtentRequest, ExtentResponse};
use super::segment_codec::{CHUNK_HEADER_LEN, CHUNK_MAGIC, CHUNK_TRAILER_LEN, FILE_HEADER_LEN};
use super::types::{ExtentError, ExtentId, ExtentResult, ExtentStat, ReplicaTarget};

pub(crate) const LOGE_MAGIC: [u8; 4] = *b"LOGE";
pub(crate) const LOGE_HDR_LEN: usize = 36;

/// One sparse offset index entry pointing directly into a replicated Extent segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparseIndexEntry {
    pub base_offset: u64,
    pub end_offset: u64,
    pub data_offset: u64,
    pub frame_len: u32,
    pub crc32c: u32,
    pub ts_min: i64,
    pub ts_max: i64,
}

pub(crate) fn encode_loge_header(
    base_offset: u64,
    count: u32,
    ts_min: i64,
    ts_max: i64,
    payload_len: u32,
) -> [u8; LOGE_HDR_LEN] {
    let mut hdr = [0u8; LOGE_HDR_LEN];
    hdr[0..4].copy_from_slice(&LOGE_MAGIC);
    hdr[4..12].copy_from_slice(&base_offset.to_le_bytes());
    hdr[12..16].copy_from_slice(&count.to_le_bytes());
    hdr[16..24].copy_from_slice(&ts_min.to_le_bytes());
    hdr[24..32].copy_from_slice(&ts_max.to_le_bytes());
    hdr[32..36].copy_from_slice(&payload_len.to_le_bytes());
    hdr
}

pub(crate) fn encode_loge_frame(
    base_offset: u64,
    count: u32,
    ts_min: i64,
    ts_max: i64,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(LOGE_HDR_LEN + payload.len());
    out.extend_from_slice(&LOGE_MAGIC);
    out.extend_from_slice(&base_offset.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&ts_min.to_le_bytes());
    out.extend_from_slice(&ts_max.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub(crate) fn parse_loge_header(hdr: &[u8]) -> ExtentResult<(u64, u32, i64, i64, u32)> {
    if hdr.len() < LOGE_HDR_LEN || hdr[0..4] != LOGE_MAGIC {
        return Err(ExtentError::Protocol("invalid LOGE frame header".into()));
    }
    let u64_at = |o: usize| -> ExtentResult<u64> {
        hdr[o..o + 8]
            .try_into()
            .map(u64::from_le_bytes)
            .map_err(|_| ExtentError::Protocol("bad u64".into()))
    };
    let u32_at = |o: usize| -> ExtentResult<u32> {
        hdr[o..o + 4]
            .try_into()
            .map(u32::from_le_bytes)
            .map_err(|_| ExtentError::Protocol("bad u32".into()))
    };
    Ok((u64_at(4)?, u32_at(12)?, u64_at(16)? as i64, u64_at(24)? as i64, u32_at(32)?))
}

/// Stat an Extent segment from local store first, failing over to healthy remote replicas.
pub async fn stat_extent_any_replica(
    cluster: &ReplicatedExtentCluster,
    extent_id: ExtentId,
    replicas: &[ReplicaTarget],
) -> ExtentResult<ExtentStat> {
    if replicas.iter().any(|r| r.node_id == cluster.local_node_id) {
        let st_c = Arc::clone(&cluster.local_store);
        if let Ok(Ok(stat)) = tokio::task::spawn_blocking(move || local_stat(&st_c, extent_id)).await {
            return Ok(stat);
        }
    }
    let req = ExtentRequest::Stat { extent_id };
    let mut last_err = ExtentError::NotFound(extent_id);
    for r in replicas.iter().filter(|r| r.node_id != cluster.local_node_id) {
        match extent_rpc(&cluster.pool, &r.addr, &req).await {
            Ok(ExtentResponse::Stat(st)) => return Ok(st),
            Ok(ExtentResponse::Err { code, epoch_hint, msg }) => {
                last_err = response_err_to_extent_error(code, epoch_hint, msg, 0, extent_id);
            }
            Ok(_) => last_err = ExtentError::Protocol("unexpected stat response".into()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Cold-start / failover sparse index hydration directly from Extent replicas (zero KV payload read).
pub(crate) async fn hydrate_segment_index(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    seg: &LogSegmentMeta,
) -> ExtentResult<(u64, Vec<SparseIndexEntry>)> {
    let seg_len = smart_extent_len(cluster, meta, seg.extent_id, &seg.replicas).await?;
    let mut pos = FILE_HEADER_LEN;
    let mut entries = Vec::new();
    let probe_len = CHUNK_HEADER_LEN + LOGE_HDR_LEN;
    while pos + (probe_len as u64) <= seg_len {
        let hdr = smart_read_range(cluster, meta, seg.extent_id, pos, probe_len, None, &seg.replicas).await?;
        if hdr[0..4] != CHUNK_MAGIC {
            return Err(ExtentError::Protocol("corrupt XCHK frame in log extent".into()));
        }
        let frame_len = u32::from_le_bytes(
            hdr[16..20].try_into().map_err(|_| ExtentError::Protocol("bad frame_len".into()))?,
        );
        let frame_crc = u32::from_le_bytes(
            hdr[20..24].try_into().map_err(|_| ExtentError::Protocol("bad frame_crc".into()))?,
        );
        let (base_offset, count, ts_min, ts_max, _) = parse_loge_header(&hdr[CHUNK_HEADER_LEN..])?;
        entries.push(SparseIndexEntry {
            base_offset,
            end_offset: base_offset.saturating_add(u64::from(count)),
            data_offset: pos + CHUNK_HEADER_LEN as u64,
            frame_len,
            crc32c: frame_crc,
            ts_min,
            ts_max,
        });
        pos = pos
            .saturating_add(CHUNK_HEADER_LEN as u64)
            .saturating_add(u64::from(frame_len))
            .saturating_add(CHUNK_TRAILER_LEN as u64);
    }
    Ok((seg_len, entries))
}
