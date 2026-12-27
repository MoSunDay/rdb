//! Cluster Kafka partition log backed by Multi-Node Extent Store + ORkv Meta Plane (`22-4`).
//!
//! - RecordBatch v2 payloads append directly to 3-replica Extent Store segments (`RPO=0`,
//!   zero KV write amplification, zero LSM compaction).
//! - Validates RecordBatch v2 magic & Castagnoli CRC32C, stamps canonical physical
//!   `baseOffset`, and enforces idempotent Producer `(producer_id, epoch, base_sequence)`
//!   in ORkv Meta Plane (`CF_SYS` `pe/`).
//! - `Fetch` reads raw `Bytes` RecordBatches directly from Extent replicas (zero decode).
//! - `DeleteRecords(21)` / retention expiry deletes sealed segment Meta in O(1) and
//!   triggers async replica `unlink`.

use std::sync::Arc;

use bytes::Bytes;
use dashmap::DashMap;

use crate::extent::gc::{drain_orphan_gc_queue, GcReclaimStats};
use crate::extent::log_bridge::{
    append_batch, ensure_tail_hydrated, fence_and_promote_leader, fetch_range, log_bounds_snapshot,
    open_segmented_log, truncate_before, ExtentSegmentedLog, TruncateReport, WaveAppendItem,
};
use crate::extent::write_coalesce::ExtentLogCoalescer;
use crate::extent::meta_plane::{
    delete_kafka_segment_and_enqueue_gc, get_consumer_offset, get_producer_part_state,
    list_kafka_segments, now_ms, put_consumer_offset, put_kafka_segment, put_producer_part_state,
    ExtentMetaPlane,
};
use crate::extent::meta_schema::{ConsumerGroupOffsetMeta, ProducerStateMeta};
use crate::extent::placement::PlacementRegistry;
use crate::extent::repl_client::ReplicatedExtentCluster;
use crate::extent::types::{ExtentError, ExtentResult};
use crate::kafka::errors;
use crate::kafka::record::crc32c;

const V2_MIN_BATCH_LEN: usize = 61;

/// Validated metadata extracted from a raw Kafka RecordBatch v2 wire buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordBatchV2Header {
    pub record_count: u32,
    pub first_ts: i64,
    pub max_ts: i64,
    pub producer_id: i64,
    pub producer_epoch: i16,
    pub base_sequence: i32,
}

/// Outcome of a clustered Kafka partition Produce operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KafkaExtentProduceResult {
    pub base_offset: i64,
    pub end_offset: i64,
    pub duplicate: bool,
    pub rolled_segment: bool,
}

/// Outcome of a clustered zero-decode Kafka partition Fetch operation.
#[derive(Debug, Clone)]
pub struct KafkaExtentFetchResult {
    pub error: i16,
    pub hwm: i64,
    pub log_start_offset: i64,
    pub record_bytes: usize,
    pub batches: Vec<Bytes>,
}

/// One clustered Kafka `(topic, partition)` backed by Extent Store + ORkv Meta Plane.
pub struct KafkaExtentPartition {
    pub topic: String,
    pub partition: u32,
    pub log: ExtentSegmentedLog,
    pub coalescer: Arc<ExtentLogCoalescer>,
}

/// Registry of active cluster-mode Kafka Extent partitions (optional hook for `elr_coalescer`/`fetch`).
#[derive(Default)]
pub struct KafkaExtentRegistry {
    partitions: DashMap<String, Vec<(u32, Arc<KafkaExtentPartition>)>>,
}

impl KafkaExtentRegistry {
    pub fn register(&self, part: Arc<KafkaExtentPartition>) {
        let mut entry = self.partitions.entry(part.topic.clone()).or_default();
        if let Some(slot) = entry.iter_mut().find(|(p, _)| *p == part.partition) {
            slot.1 = part;
        } else {
            entry.push((part.partition, part));
        }
    }
    #[inline]
    pub fn get(&self, topic: &str, partition: u32) -> Option<Arc<KafkaExtentPartition>> {
        self.partitions
            .get(topic)
            .and_then(|v| v.iter().find(|(p, _)| *p == partition).map(|(_, part)| Arc::clone(part)))
    }
    pub fn remove(&self, topic: &str, partition: u32) {
        let empty = if let Some(mut v) = self.partitions.get_mut(topic) {
            v.retain(|(p, _)| *p != partition);
            v.is_empty()
        } else {
            false
        };
        if empty {
            self.partitions.remove(topic);
        }
    }
}

/// Validate RecordBatch v2 magic, length, and Castagnoli CRC32C without decoding inner records.
pub fn validate_record_batch_v2(raw: &[u8]) -> Result<RecordBatchV2Header, i16> {
    if raw.len() < V2_MIN_BATCH_LEN {
        return Err(errors::CORRUPT_MESSAGE);
    }
    let batch_len = i32::from_be_bytes(raw[8..12].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    if batch_len < 49 || (12usize + batch_len as usize) != raw.len() {
        return Err(errors::CORRUPT_MESSAGE);
    }
    if raw[16] != 2 {
        return Err(errors::CORRUPT_MESSAGE);
    }
    let wire_crc = u32::from_be_bytes(raw[17..21].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    let actual_crc = crc32c(&raw[21..]);
    if wire_crc != actual_crc {
        return Err(errors::CORRUPT_MESSAGE);
    }
    let first_ts = i64::from_be_bytes(raw[27..35].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    let max_ts = i64::from_be_bytes(raw[35..43].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    let producer_id = i64::from_be_bytes(raw[43..51].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    let producer_epoch = i16::from_be_bytes(raw[51..53].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    let base_sequence = i32::from_be_bytes(raw[53..57].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    let records_cnt = i32::from_be_bytes(raw[57..61].try_into().map_err(|_| errors::CORRUPT_MESSAGE)?);
    if records_cnt <= 0 {
        return Err(errors::CORRUPT_MESSAGE);
    }
    Ok(RecordBatchV2Header {
        record_count: records_cnt as u32,
        first_ts,
        max_ts: max_ts.max(first_ts),
        producer_id,
        producer_epoch,
        base_sequence,
    })
}

/// Stamp canonical monotonic `baseOffset` & `partitionLeaderEpoch` into a RecordBatch v2 buffer.
/// Note: in Kafka v2, CRC32C covers bytes `21..` (`attributes` onwards), so stamping `0..16`
/// preserves the exact Castagnoli CRC32C without re-hashing the payload.
pub fn stamp_batch_v2_offsets_in_place(buf: &mut [u8], base_offset: i64, leader_epoch: i32) {
    if buf.len() >= V2_MIN_BATCH_LEN {
        buf[0..8].copy_from_slice(&base_offset.to_be_bytes());
        buf[12..16].copy_from_slice(&leader_epoch.to_be_bytes());
    }
}

pub fn stamp_batch_v2_offsets(raw: &[u8], base_offset: i64, leader_epoch: i32) -> Vec<u8> {
    let mut out = raw.to_vec();
    stamp_batch_v2_offsets_in_place(&mut out, base_offset, leader_epoch);
    out
}

/// Open a clustered Kafka partition backed by Extent Store + ORkv Meta Plane.
#[allow(clippy::too_many_arguments)]
pub fn open_kafka_extent_partition(
    topic: impl Into<String>,
    partition: u32,
    cluster: Arc<ReplicatedExtentCluster>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    replication_factor: usize,
    epoch: u64,
    segment_max_bytes: u64,
) -> ExtentResult<Arc<KafkaExtentPartition>> {
    let topic = topic.into();
    let segs = list_kafka_segments(&meta, &topic, partition)?;
    let log = open_segmented_log(
        format!("kafka:{topic}:{partition}"),
        cluster,
        meta,
        registry,
        replication_factor,
        epoch,
        segment_max_bytes,
        segs,
    );
    Ok(Arc::new(KafkaExtentPartition { topic, partition, log, coalescer: Arc::new(ExtentLogCoalescer::new()) }))
}

/// Produce one CRC-verified RecordBatch v2 to 3-replica Extent Store (`RPO=0`) with idempotent check.
pub async fn kafka_extent_produce(
    part: &KafkaExtentPartition,
    raw_batch: &[u8],
) -> Result<KafkaExtentProduceResult, (i16, String)> {
    let hdr = validate_record_batch_v2(raw_batch)
        .map_err(|code| (code, "invalid RecordBatch v2".to_string()))?;

    let _ = ensure_tail_hydrated(&part.log).await;
    let (_, cur_next, cur_epoch, _) = log_bounds_snapshot(&part.log);
    if hdr.producer_id >= 0 {
        let prev = get_producer_part_state(&part.log.meta, &part.topic, part.partition, hdr.producer_id)
            .map_err(|e| (errors::UNKNOWN_SERVER_ERROR, e.to_string()))?;
        if let Some(ps) = prev {
            if hdr.producer_epoch < ps.epoch {
                return Err((errors::INVALID_PRODUCER_EPOCH, "stale producer epoch".into()));
            }
            if hdr.producer_epoch == ps.epoch {
                let expected_seq = ps.last_seq.wrapping_add(1);
                if hdr.base_sequence <= ps.last_seq {
                    return Ok(KafkaExtentProduceResult {
                        base_offset: cur_next.saturating_sub(u64::from(hdr.record_count)) as i64,
                        end_offset: cur_next as i64,
                        duplicate: true,
                        rolled_segment: false,
                    });
                }
                if hdr.base_sequence != expected_seq {
                    return Err((
                        errors::OUT_OF_ORDER_SEQUENCE_NUMBER,
                        format!("expected seq {expected_seq}, got {}", hdr.base_sequence),
                    ));
                }
            }
        }
    }

    let stamped = stamp_batch_v2_offsets(raw_batch, cur_next as i64, cur_epoch as i32);
    let res = append_batch(
        &part.log,
        hdr.record_count,
        hdr.first_ts,
        hdr.max_ts,
        &stamped,
        |seg| put_kafka_segment(&part.log.meta, &part.topic, part.partition, seg),
    )
    .await
    .map_err(|e| {
        let code = match e {
            ExtentError::StaleEpoch { .. } => errors::NOT_LEADER_OR_FOLLOWER,
            _ => errors::UNKNOWN_SERVER_ERROR,
        };
        (code, e.to_string())
    })?;

    if hdr.producer_id >= 0 {
        let last_seq = hdr.base_sequence.wrapping_add(hdr.record_count as i32 - 1);
        put_producer_part_state(
            &part.log.meta,
            &part.topic,
            part.partition,
            hdr.producer_id,
            &ProducerStateMeta {
                epoch: hdr.producer_epoch,
                last_seq,
                updated_ms: now_ms(),
            },
        )
        .map_err(|e| (errors::UNKNOWN_SERVER_ERROR, e.to_string()))?;
    }

    Ok(KafkaExtentProduceResult {
        base_offset: res.base_offset as i64,
        end_offset: res.end_offset as i64,
        duplicate: false,
        rolled_segment: res.rolled_segment,
    })
}

/// Zero-decode streaming Fetch directly from Extent Store replicas (bypassing KV cache).
pub async fn kafka_extent_fetch(
    part: &KafkaExtentPartition,
    fetch_offset: i64,
    max_bytes: usize,
) -> KafkaExtentFetchResult {
    let (log_start, hwm, _, _) = log_bounds_snapshot(&part.log);
    if fetch_offset < 0 || (fetch_offset as u64) > hwm || (fetch_offset as u64) < log_start {
        return KafkaExtentFetchResult {
            error: errors::OFFSET_OUT_OF_RANGE,
            hwm: hwm as i64,
            log_start_offset: log_start as i64,
            record_bytes: 0,
            batches: Vec::new(),
        };
    }
    if (fetch_offset as u64) == hwm {
        return KafkaExtentFetchResult {
            error: errors::NONE,
            hwm: hwm as i64,
            log_start_offset: log_start as i64,
            record_bytes: 0,
            batches: Vec::new(),
        };
    }
    match fetch_range(&part.log, fetch_offset as u64, max_bytes).await {
        Ok(res) => {
            let mut record_bytes = 0usize;
            let mut batches = Vec::with_capacity(res.batches.len());
            for b in res.batches {
                record_bytes += b.payload.len();
                batches.push(b.payload);
            }
            KafkaExtentFetchResult {
                error: errors::NONE,
                hwm: res.hwm as i64,
                log_start_offset: res.log_start_offset as i64,
                record_bytes,
                batches,
            }
        }
        Err(_) => KafkaExtentFetchResult {
            error: errors::UNKNOWN_SERVER_ERROR,
            hwm: hwm as i64,
            log_start_offset: log_start as i64,
            record_bytes: 0,
            batches: Vec::new(),
        },
    }
}

/// O(1) `DeleteRecords(21)` / retention expiry: drops sealed segment Meta + unlinks replicas.
pub async fn kafka_extent_delete_records_before(
    part: &KafkaExtentPartition,
    offset: u64,
) -> ExtentResult<(TruncateReport, GcReclaimStats)> {
    let topic = part.topic.clone();
    let partition = part.partition;
    let meta_c = Arc::clone(&part.log.meta);
    let rep = truncate_before(&part.log, offset, move |seg| {
        delete_kafka_segment_and_enqueue_gc(&meta_c, &topic, partition, seg)
    })
    .await?;
    let gc = drain_orphan_gc_queue(&part.log.meta, &part.log.cluster).await?;
    Ok((rep, gc))
}

/// Leader failover takeover: fence stale leaders at `new_epoch` & hydrate authoritative segments.
pub async fn kafka_extent_takeover_leader(
    part: &KafkaExtentPartition,
    new_epoch: u64,
) -> ExtentResult<u64> {
    let segs = list_kafka_segments(&part.log.meta, &part.topic, part.partition)?;
    fence_and_promote_leader(&part.log, new_epoch, segs).await
}

pub fn kafka_extent_commit_group_offset(
    meta: &ExtentMetaPlane,
    group: &str,
    topic: &str,
    partition: u32,
    offset: i64,
    metadata: &str,
) -> ExtentResult<()> {
    put_consumer_offset(
        meta,
        group,
        topic,
        partition,
        &ConsumerGroupOffsetMeta {
            offset,
            metadata: metadata.to_string(),
            commit_ms: now_ms(),
        },
    )
}

pub fn kafka_extent_fetch_group_offset(
    meta: &ExtentMetaPlane,
    group: &str,
    topic: &str,
    partition: u32,
) -> ExtentResult<Option<ConsumerGroupOffsetMeta>> {
    get_consumer_offset(meta, group, topic, partition)
}

/// High-throughput wave-coalesced Produce (`24-1`, `30-2`, `RPO=0`): merges concurrent callers
/// into ONE parallel 3-replica `OP_APPEND_BATCH_AT` wave (`1x fdatasync`).
pub async fn kafka_extent_produce_coalesced(
    part: &KafkaExtentPartition,
    raw_batch: &[u8],
) -> Result<KafkaExtentProduceResult, (i16, String)> {
    let hdr = validate_record_batch_v2(raw_batch)
        .map_err(|code| (code, "invalid RecordBatch v2".to_string()))?;
    if hdr.producer_id >= 0 {
        return kafka_extent_produce(part, raw_batch).await;
    }
    produce_validated_coalesced(part, hdr, raw_batch.to_vec()).await
}

/// Zero-copy wave-coalesced Produce taking an owned RecordBatch v2 buffer (`30-2`, `RPO=0`).
pub async fn kafka_extent_produce_coalesced_owned(
    part: &KafkaExtentPartition,
    raw_batch: Vec<u8>,
) -> Result<KafkaExtentProduceResult, (i16, String)> {
    let hdr = validate_record_batch_v2(&raw_batch)
        .map_err(|code| (code, "invalid RecordBatch v2".to_string()))?;
    if hdr.producer_id >= 0 {
        return kafka_extent_produce(part, &raw_batch).await;
    }
    produce_validated_coalesced(part, hdr, raw_batch).await
}

async fn produce_validated_coalesced(
    part: &KafkaExtentPartition,
    hdr: RecordBatchV2Header,
    payload: Vec<u8>,
) -> Result<KafkaExtentProduceResult, (i16, String)> {
    let item = WaveAppendItem {
        record_count: hdr.record_count,
        ts_min: hdr.first_ts,
        ts_max: hdr.max_ts,
        payload,
    };
    let res = part
        .coalescer
        .submit(
            &part.log,
            item,
            |raw, off, ep| stamp_batch_v2_offsets_in_place(raw, off as i64, ep as i32),
            |seg| put_kafka_segment(&part.log.meta, &part.topic, part.partition, seg),
        )
        .await
        .map_err(|e| {
            let code = match e {
                ExtentError::StaleEpoch { .. } => errors::NOT_LEADER_OR_FOLLOWER,
                _ => errors::UNKNOWN_SERVER_ERROR,
            };
            (code, e.to_string())
        })?;
    Ok(KafkaExtentProduceResult {
        base_offset: res.base_offset as i64,
        end_offset: res.end_offset as i64,
        duplicate: false,
        rolled_segment: res.rolled_segment,
    })
}

/// Pipelined multi-batch Produce (`24-1`, `30-2`): commits a slice of validated RecordBatch v2
/// frames through `ExtentLogCoalescer` in ONE parallel 3-replica wave (`1x fdatasync`, `RPO=0`).
pub async fn kafka_extent_produce_batch(
    part: &KafkaExtentPartition,
    raw_batches: &[&[u8]],
) -> Result<Vec<KafkaExtentProduceResult>, (i16, String)> {
    let mut items = Vec::with_capacity(raw_batches.len());
    for raw in raw_batches {
        let hdr = validate_record_batch_v2(raw)
            .map_err(|code| (code, "invalid RecordBatch v2".to_string()))?;
        items.push(WaveAppendItem {
            record_count: hdr.record_count,
            ts_min: hdr.first_ts,
            ts_max: hdr.max_ts,
            payload: raw.to_vec(),
        });
    }
    let appended = part
        .coalescer
        .submit_batch(
            &part.log,
            items,
            |raw, off, ep| stamp_batch_v2_offsets_in_place(raw, off as i64, ep as i32),
            |seg| put_kafka_segment(&part.log.meta, &part.topic, part.partition, seg),
        )
        .await
        .map_err(|e| {
            let code = match e {
                ExtentError::StaleEpoch { .. } => errors::NOT_LEADER_OR_FOLLOWER,
                _ => errors::UNKNOWN_SERVER_ERROR,
            };
            (code, e.to_string())
        })?;
    Ok(appended
        .into_iter()
        .map(|r| KafkaExtentProduceResult {
            base_offset: r.base_offset as i64,
            end_offset: r.end_offset as i64,
            duplicate: false,
            rolled_segment: r.rolled_segment,
        })
        .collect())
}
