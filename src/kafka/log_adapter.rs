//! LogPort-backed monotonic physical offset adapter, `DeleteRecords(21)`,
//! topic compression config, and `ClusterRuntimePort` broker/acks alignment (04-3).

use std::sync::Arc;

use crate::store::WriteBatch;
use serde::{Deserialize, Serialize};

use crate::cluster_port::{self, ClusterMode, WriteFenceResult};
use crate::ds::latch;
use crate::kafka::errors;
use crate::kafka::frame::{put_array_len, put_i16, put_i32, put_i64, put_string, Reader};
use crate::kafka::mapping;
use crate::lite::entries::scan_entries;
use crate::lite::{model, offset};
use crate::state::{self, Shared};
use crate::storage_port::keyspace::log_partition_prefix;
use crate::kafka::fast_path;
use crate::storage_port::multimodel::{
    log_truncate_before, mq_meta_delete, mq_meta_get, mq_meta_put, mq_meta_scan,
};
use crate::storage_port::StoragePort;
use crate::store::ops;

const WM_NS: &str = "kafka_log_wm";
const CFG_NS: &str = "kafka_topic_cfg";

/// Persisted monotonic offset watermark + last produced codec for one partition.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartitionLogMeta {
    pub low_watermark: u64,
    pub next_offset: u64,
    pub last_codec: u8,
}

/// Per-topic Fetch compression policy (`compression.type`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TopicCompression {
    #[default]
    None,
    Gzip,
    Snappy,
    Lz4,
    Producer,
}

/// Produce durability tier mapped from Kafka `acks` + `ClusterMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurabilityPolicy {
    AsyncFireAndForget,
    LeaderLocalSync,
    SemiSyncQuorumMem,
    SyncQuorumDisk,
}

/// Slot-free (`kv/` in `OrderedNative`) or legacy slotted prefix for `parent`.
pub fn parent_prefix(shared: &Shared, parent: &[u8]) -> Vec<u8> {
    model::parent_prefix_for(shared.conf.keyspace_layout, parent)
}

fn wm_key(topic: &str, partition: i32) -> Vec<u8> {
    format!("{topic}\0{partition}").into_bytes()
}

pub fn parse_compression_name(raw: &str) -> Option<TopicCompression> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "uncompressed" => Some(TopicCompression::None),
        "gzip" => Some(TopicCompression::Gzip),
        "snappy" => Some(TopicCompression::Snappy),
        "lz4" => Some(TopicCompression::Lz4),
        "producer" => Some(TopicCompression::Producer),
        _ => None,
    }
}

pub fn compression_label(mode: TopicCompression) -> &'static str {
    match mode {
        TopicCompression::None => "uncompressed",
        TopicCompression::Gzip => "gzip",
        TopicCompression::Snappy => "snappy",
        TopicCompression::Lz4 => "lz4",
        TopicCompression::Producer => "producer",
    }
}

pub fn load_topic_compression(port: &StoragePort, topic: &str) -> TopicCompression {
    mq_meta_get(port, CFG_NS, topic.as_bytes())
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or(TopicCompression::None)
}

pub fn set_topic_compression(port: &StoragePort, topic: &str, mode: TopicCompression) {
    if let Ok(raw) = serde_json::to_vec(&mode) {
        let _ = mq_meta_put(port, CFG_NS, topic.as_bytes(), &raw);
    }
    fast_path::invalidate_topic(topic);
}

pub fn load_partition_meta(port: &StoragePort, topic: &str, partition: i32) -> PartitionLogMeta {
    mq_meta_get(port, WM_NS, &wm_key(topic, partition))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

pub fn save_partition_meta(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    meta: PartitionLogMeta,
) -> Result<(), String> {
    let raw = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
    mq_meta_put(port, WM_NS, &wm_key(topic, partition), &raw).map_err(|e| e.to_string())
}

/// Monotonic physical `[low_watermark, high_watermark)` bounds for a partition.
pub fn effective_bounds(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    lite_len: u64,
) -> (u64, u64) {
    let low = load_partition_meta(port, topic, partition).low_watermark;
    (low, low.saturating_add(lite_len))
}

/// Zero-clone partition watermark/codec update (`17-3`): Lite LSM is the
/// authoritative RPO=0 log (zero Kafka callers read `orkv-log`), so we skip
/// cloning all records into `Vec<LogAppendInput>` and only persist `wm` on codec change.
pub fn record_produce_meta_fast(
    store: &crate::store::Store,
    port: &StoragePort,
    topic: &str,
    partition: i32,
    new_high: u64,
    codec: u8,
) -> Result<(), String> {
    let mut wm = fast_path::get_or_load_part_meta(store, topic, partition, || {
        load_partition_meta(port, topic, partition)
    });
    let codec_changed = wm.last_codec != codec;
    wm.next_offset = wm.next_offset.max(new_high);
    wm.last_codec = codec;
    if codec_changed {
        save_partition_meta(port, topic, partition, wm)?;
    }
    Ok(())
}

/// Cached `effective_bounds` using `fast_path` watermark cache (`15-4`).
pub fn effective_bounds_cached(
    store: &crate::store::Store,
    port: &StoragePort,
    topic: &str,
    partition: i32,
    lite_len: u64,
) -> (u64, u64) {
    let low = fast_path::get_or_load_part_meta(store, topic, partition, || {
        load_partition_meta(port, topic, partition)
    })
    .low_watermark;
    (low, low.saturating_add(lite_len))
}

/// Cached `effective_fetch_codec` using `fast_path` topic compression cache (`15-4`).
pub fn effective_fetch_codec_cached(
    store: &crate::store::Store,
    port: &StoragePort,
    topic: &str,
    partition: i32,
) -> u8 {
    match fast_path::get_or_load_compression(store, topic, || load_topic_compression(port, topic)) {
        TopicCompression::None => 0,
        TopicCompression::Gzip => 1,
        TopicCompression::Snappy => 2,
        TopicCompression::Lz4 => 3,
        TopicCompression::Producer => fast_path::get_or_load_part_meta(store, topic, partition, || {
            load_partition_meta(port, topic, partition)
        })
        .last_codec,
    }
}

/// Codec id (`0=none, 1=gzip, 2=snappy, 3=lz4`) for Fetch response encoding.
pub fn effective_fetch_codec(port: &StoragePort, topic: &str, partition: i32) -> u8 {
    match load_topic_compression(port, topic) {
        TopicCompression::None => 0,
        TopicCompression::Gzip => 1,
        TopicCompression::Snappy => 2,
        TopicCompression::Lz4 => 3,
        TopicCompression::Producer => load_partition_meta(port, topic, partition).last_codec,
    }
}

/// Remove persisted watermark & topic config rows when a topic is deleted.
pub fn cleanup_topic(port: &StoragePort, topic: &str, partitions: &[i32]) {
    fast_path::invalidate_topic(topic);
    let _ = mq_meta_delete(port, CFG_NS, topic.as_bytes());
    let ktopic = crate::kafka::elr_coalescer::kblk_log_topic(topic);
    for &p in partitions {
        let _ = mq_meta_delete(port, WM_NS, &wm_key(topic, p));
        if p >= 0 {
            if let Ok(b) = crate::storage_port::multimodel::log_bounds(port, &ktopic, p as u32) {
                let _ = log_truncate_before(port, &ktopic, p as u32, b.next_offset);
            }
        }
    }
}

/// Clear all Kafka log-watermark and topic-config metadata (`FLUSHDB`).
pub fn clear_all(port: &StoragePort) {
    fast_path::clear_all();
    for ns in [WM_NS, CFG_NS] {
        if let Ok(rows) = mq_meta_scan(port, ns) {
            for (k, _) in rows {
                let _ = mq_meta_delete(port, ns, &k);
            }
        }
    }
}

/// Handle `DeleteRecords(21)` v0-v1 (classic framing).
pub async fn handle_delete_records(
    body: &mut Reader<'_>,
    _version: i16,
    shared: &Shared,
) -> Result<Vec<u8>, String> {
    let bad = || "malformed deleterecords request".to_string();
    let n_topics = body.array_len().ok_or_else(bad)?.unwrap_or(0);
    let mut reqs = Vec::with_capacity(n_topics.min(256));
    for _ in 0..n_topics {
        let name = body.string().ok_or_else(bad)?;
        let n_parts = body.array_len().ok_or_else(bad)?.unwrap_or(0);
        let mut parts = Vec::with_capacity(n_parts.min(256));
        for _ in 0..n_parts {
            parts.push((body.i32().ok_or_else(bad)?, body.i64().ok_or_else(bad)?));
        }
        reqs.push((name, parts));
    }
    body.i32().ok_or_else(bad)?; // timeout_ms
    let mut out = Vec::new();
    put_i32(&mut out, 0); // throttle_time_ms (v0+)
    put_array_len(&mut out, reqs.len());
    for (topic, parts) in &reqs {
        put_string(&mut out, topic);
        put_array_len(&mut out, parts.len());
        for &(partition, req_offset) in parts {
            let (lwm, code) = delete_records_one(shared, topic, partition, req_offset).await;
            put_i32(&mut out, partition);
            put_i64(&mut out, lwm);
            put_i16(&mut out, code);
        }
    }
    Ok(out)
}

async fn delete_records_one(
    shared: &Shared,
    topic: &str,
    partition: i32,
    req_offset: i64,
) -> (i64, i16) {
    if let Err(code) = mapping::validate_topic(topic.as_bytes()) {
        return (-1, code);
    }
    let parent = topic.as_bytes();
    let prefix = parent_prefix(shared, parent);
    let child = match mapping::partition_queue(&shared.store, &prefix, parent, partition) {
        Ok(Some(c)) => c,
        Ok(None) => return (-1, errors::UNKNOWN_TOPIC_OR_PARTITION),
        Err(_) => return (-1, errors::UNKNOWN_SERVER_ERROR),
    };
    if partition >= 0 {
        if let Some(ert) = crate::state::extent_runtime(shared) {
            let Ok(part) = crate::extent::runtime::get_or_open_kafka_partition(&ert, topic, partition as u32) else {
                return (-1, errors::UNKNOWN_SERVER_ERROR);
            };
            let (lwm, hwm, _, _) = crate::extent::log_bridge::log_bounds_snapshot(&part.log);
            let target = if req_offset == -1 { hwm } else if req_offset < 0 || (req_offset as u64) > hwm {
                return (-1, errors::OFFSET_OUT_OF_RANGE);
            } else {
                (req_offset as u64).max(lwm)
            };
            return match super::extent_log::kafka_extent_delete_records_before(&part, target).await {
                Ok(_) => {
                    let (new_lwm, _, _, _) = crate::extent::log_bridge::log_bounds_snapshot(&part.log);
                    (new_lwm.max(target) as i64, errors::NONE)
                }
                Err(_) => (-1, errors::UNKNOWN_SERVER_ERROR),
            };
        }
    }
    let mut stream = parent.to_vec();
    stream.push(b'/');
    stream.extend_from_slice(&child);
    let mkey = model::meta_key(&prefix, &stream);
    let _guard = latch::lock(&shared.latch, &mkey).await;
    // Read published_seq meta so concurrent Aether ELR producers are visible (`16-2`).
    let Ok(read) =
        model::read_meta_published(&shared.store, &prefix, &stream, Some(shared.lite.as_ref()))
    else {
        return (-1, errors::UNKNOWN_SERVER_ERROR);
    };
    let Some(mut meta) = read.live() else {
        return (-1, errors::UNKNOWN_TOPIC_OR_PARTITION);
    };
    let port = state::storage_port(shared);
    let mut wm = load_partition_meta(&port, topic, partition);
    let eff_len = fast_path::ensure_kblk_state(&shared.store, &port, topic, partition, || meta.len)
        .unwrap_or(meta.len)
        .max(meta.len);
    let has_kblk = eff_len > meta.len;
    let hwm = wm.low_watermark.saturating_add(eff_len);
    let target = if req_offset == -1 {
        hwm
    } else if req_offset < -1 || (req_offset as u64) > hwm {
        return (-1, errors::OFFSET_OUT_OF_RANGE);
    } else {
        req_offset as u64
    };
    if target <= wm.low_watermark {
        return (wm.low_watermark as i64, errors::NONE);
    }
    let to_drop_lite = ((target - wm.low_watermark) as usize).min(meta.len as usize);
    let (mut dropped, mut after, mut wb) = (0usize, model::MIN_ID, WriteBatch::default());
    while dropped < to_drop_lite {
        let Ok(chunk) = scan_entries(
            &shared.store,
            &prefix,
            &stream,
            after,
            (to_drop_lite - dropped).min(256),
        ) else {
            return (-1, errors::UNKNOWN_SERVER_ERROR);
        };
        if chunk.is_empty() {
            break;
        }
        for e in &chunk {
            wb.delete(model::entry_key(&prefix, &stream, e.id));
            after = e.id;
            dropped += 1;
        }
    }
    if dropped > 0 {
        meta.len = meta.len.saturating_sub(dropped as u64);
        let exp = model::current_expire(&shared.store, &prefix, &stream);
        wb.put(&mkey, model::encode_meta_at(&meta, exp));
        if ops::batch_write_async(Arc::clone(&shared.store), wb)
            .await
            .is_err()
        {
            return (-1, errors::UNKNOWN_SERVER_ERROR);
        }
        offset::remove_stream(&shared.lite.offsets, &stream);
    }
    let actual_lwm = if has_kblk {
        crate::kafka::kblk_log::truncate_kblk_before_offset(&port, topic, partition, target);
        target
    } else {
        wm.low_watermark.saturating_add(dropped as u64)
    };
    wm.low_watermark = actual_lwm;
    wm.next_offset = if has_kblk {
        hwm.max(actual_lwm)
    } else {
        actual_lwm.saturating_add(meta.len)
    };
    if save_partition_meta(&port, topic, partition, wm).is_err() {
        return (-1, errors::UNKNOWN_SERVER_ERROR);
    }
    fast_path::on_delete_records(&shared.store, topic, partition, wm);
    if partition >= 0 {
        let _ = log_truncate_before(&port, topic, partition as u32, actual_lwm);
    }
    (actual_lwm as i64, errors::NONE)
}

/// Map Kafka `required_acks` + `ClusterMode` to a concrete durability policy.
pub fn durability_for_acks(acks: i16, mode: ClusterMode) -> DurabilityPolicy {
    match (acks, mode) {
        (0, _) => DurabilityPolicy::AsyncFireAndForget,
        (-1, ClusterMode::NativeCluster) => DurabilityPolicy::SyncQuorumDisk,
        (-1, ClusterMode::Standalone) => DurabilityPolicy::SemiSyncQuorumMem,
        _ => DurabilityPolicy::LeaderLocalSync,
    }
}

/// Enforce `ClusterRuntimePort` write leadership fence for Produce (`acks=1/-1`).
pub fn enforce_produce_fence(
    shared: &Shared,
    topic: &str,
    partition: i32,
    acks: i16,
) -> Result<DurabilityPolicy, i16> {
    let cp = state::cluster_runtime(shared);
    let policy = durability_for_acks(acks, cluster_port::mode(&cp));
    if acks == 0 || cluster_port::is_standalone(&cp) {
        return Ok(policy);
    }
    let key = log_partition_prefix(topic, partition.max(0) as u32);
    match cluster_port::check_write_fence(&cp, &key, None) {
        WriteFenceResult::Allowed { .. } => Ok(policy),
        WriteFenceResult::NotLeader { .. } | WriteFenceResult::StaleEpoch { .. } => {
            Err(errors::NOT_LEADER_OR_FOLLOWER)
        }
    }
}
