//! Transparent 3-replica / cold EC read router (`23-1`).
//!
//! Ensures S3, Kafka, AMQP, HNSW/Columnar snapshots, and online GC seamlessly read
//! any Extent whether it is still hot 3-replica or has been cold-tiered to `RS(4,2)`/`RS(6,3)`,
//! including concurrent tiering race fallback (retry via Meta Plane on `NotFound`) and
//! per-chunk CRC32C validation.

use super::log_codec::stat_extent_any_replica;
use super::meta_plane::{get_extent_meta, ExtentMetaPlane};
use super::repl_client::{replicated_read_range, ReplicatedExtentCluster};
use super::tiering::ec_read_range;
use super::types::{extent_crc32c, ExtentError, ExtentId, ExtentResult, ReplicaTarget};

fn verify_optional_crc(
    extent_id: ExtentId,
    offset: u64,
    data: &[u8],
    expected_crc: Option<u32>,
) -> ExtentResult<()> {
    if let Some(want) = expected_crc {
        let actual = extent_crc32c(data);
        if actual != want {
            return Err(ExtentError::ChecksumMismatch {
                extent_id,
                offset,
                expected: want,
                actual,
            });
        }
    }
    Ok(())
}

/// Transparently read `[offset..offset+len)` from either an EC-tiered extent or its 3-replica set.
///
/// Race-safe: if a concurrent background `tier_cold_sealed_extents` unlinks the old 3 replicas
/// right before a 3-replica read fires, a `NotFound` error automatically re-queries ORkv Meta
/// Plane once and serves the slice from `ec_read_range`.
pub async fn smart_read_range(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    extent_id: ExtentId,
    offset: u64,
    len: usize,
    expected_crc: Option<u32>,
    replicas: &[ReplicaTarget],
) -> ExtentResult<Vec<u8>> {
    if let Some(em) = get_extent_meta(meta, extent_id)? {
        if em.ec_stripe.is_some() {
            let data = ec_read_range(cluster, &em, offset, len).await?;
            verify_optional_crc(extent_id, offset, &data, expected_crc)?;
            return Ok(data);
        }
    }
    match replicated_read_range(cluster, extent_id, offset, len, expected_crc, replicas).await {
        Ok(data) => Ok(data),
        Err(ExtentError::NotFound(_)) => {
            if let Some(em) = get_extent_meta(meta, extent_id)? {
                if em.ec_stripe.is_some() {
                    let data = ec_read_range(cluster, &em, offset, len).await?;
                    verify_optional_crc(extent_id, offset, &data, expected_crc)?;
                    return Ok(data);
                }
            }
            Err(ExtentError::NotFound(extent_id))
        }
        Err(e) => Err(e),
    }
}

/// Stream `[offset..offset+total_len)` in `cfg.stream_chunk_bytes` (`256 KiB`) slices,
/// transparently handling both 3-replica and cold EC-tiered extents (`<= 256 KiB` buffer).
pub async fn smart_read_stream<F>(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    extent_id: ExtentId,
    offset: u64,
    total_len: u64,
    replicas: &[ReplicaTarget],
    mut on_chunk: F,
) -> ExtentResult<u64>
where
    F: FnMut(&[u8]) -> ExtentResult<()>,
{
    let step = cluster.cfg.stream_chunk_bytes.max(4096) as u64;
    let mut pos = 0u64;
    while pos < total_len {
        let take = (total_len - pos).min(step) as usize;
        let chunk =
            smart_read_range(cluster, meta, extent_id, offset + pos, take, None, replicas).await?;
        on_chunk(&chunk)?;
        pos += chunk.len() as u64;
    }
    Ok(pos)
}

/// Return exact physical `.ext` byte length whether the extent is 3-replica or EC-tiered.
pub async fn smart_extent_len(
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    extent_id: ExtentId,
    replicas: &[ReplicaTarget],
) -> ExtentResult<u64> {
    if let Some(em) = get_extent_meta(meta, extent_id)? {
        if let Some(ref ec) = em.ec_stripe {
            return Ok(ec.orig_bytes);
        }
    }
    match stat_extent_any_replica(cluster, extent_id, replicas).await {
        Ok(st) => Ok(st.len),
        Err(ExtentError::NotFound(_)) => {
            if let Some(em) = get_extent_meta(meta, extent_id)? {
                if let Some(ref ec) = em.ec_stripe {
                    return Ok(ec.orig_bytes);
                }
            }
            Err(ExtentError::NotFound(extent_id))
        }
        Err(e) => Err(e),
    }
}
