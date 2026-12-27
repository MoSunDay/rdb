//! Fetch (api 1) v0-v10: read RecordBatches back out of the mapped Lite
//! queue, with Kafka long-poll semantics.
//!
//! Version policy: v0-v10 advertised (v10 is the last classic-framing
//! version; v11 turns flexible). Request order follows the OFFICIAL
//! schema (max_bytes after min_bytes from v3, NOT the trailing position
//! a task sketch once suggested): replica_id, max_wait, min_bytes,
//! [v3+ max_bytes], [v4+ isolation_level], [v7+ session_id/epoch --
//! always 0/0, no incremental sessions], topics[topic, partitions[
//! partition, [v9+ current_leader_epoch], fetch_offset, [v5+
//! log_start_offset], partition_max_bytes]],
//! [v7+ forgotten_topics_data -- parsed and ignored], ([v11+ rack_id --
//! never reached]).
//!
//! Offsets are entry ORDINALS: `fetch_offset > len` answers
//! OFFSET_OUT_OF_RANGE, `== len` an empty record set (the EOF poll),
//! missing topic/partition UNKNOWN_TOPIC_OR_PARTITION (this front never
//! auto-creates). high_watermark/last_stable_offset = meta `len`,
//! log_start_offset = 0, aborted_transactions = null, preferred_read_
//! replica = -1 (a v11+ field, absent from classic v0-v10): a single
//! broker has no epochs/replicas/fencing.
//!
//! Long-poll: when max_wait > 0 AND no partition errored AND the scan
//! produced fewer record bytes than min_bytes (<=0 read as 1), the
//! handler parks on the DISTINCT child-stream meta keys (register ->
//! scan -> park-while-registered, the `lite::park_wait` lost-notify
//! pattern inlined -- that module is lite-internal) and re-scans on
//! every wake. DEVIATION (documented): min_bytes is only honored for
//! the all-empty case -- once ANY partition has records the response
//! returns immediately instead of accumulating across partitions.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::ds::wait;
use crate::kafka::batch_codec::ReplySeg;
use crate::kafka::errors;
use crate::kafka::fast_path;
use crate::kafka::frame::{
    put_array_len, put_i16, put_i32, put_i64, put_null_array_len, put_string, Reader,
};
use crate::kafka::log_adapter;
use crate::kafka::mapping;
use crate::lite::model;
use crate::state::{self, Shared};

/// One park slice cap (24h): renewable, mirrors `lite::park_wait`.
const MAX_SLICE_MS: u64 = 86_400_000;
const MAX_FETCH_WAIT_MS: i32 = 60_000;
const MAX_FETCH_BYTES: i64 = 16 * 1024 * 1024;
/// Default when the wire omits a budget (schema always sends one, but a
/// hostile 0 must not mean "unbounded").
const MIN_PARTITION_BUDGET: i32 = 1;

/// One requested partition.
struct PartReq {
    partition: i32,
    fetch_offset: i64,
    partition_max_bytes: i32,
}

/// One requested topic with its partitions.
struct TopicReq {
    name: String,
    parts: Vec<PartReq>,
}

struct FetchReq {
    max_wait_time: i32,
    min_bytes: i32,
    max_bytes: Option<i32>,
    topics: Vec<TopicReq>,
}

/// One resolved partition: the physical child stream backing it.
struct Target {
    partition: i32,
    fetch_offset: i64,
    budget: i32,
    /// `None` = errored (unknown topic/partition): no records, no park.
    stream: Option<(Vec<u8>, Vec<u8>)>, // (prefix, stream name)
}

struct TopicTargets {
    name: String,
    targets: Vec<Target>,
}

type ScanResult = (Vec<(String, Vec<PartOut>)>, usize, bool);

/// One response partition with zero-copy `Bytes` record batches (`17-3`).
struct PartOut {
    partition: i32,
    error: i16,
    hwm: i64,
    log_start_offset: i64,
    record_bytes: usize,
    records: Vec<Bytes>,
}

/// Handle Fetch v0-v10 into a flat `Vec<u8>` (unit-test compatibility wrapper).
pub async fn handle_fetch(
    body: &mut Reader<'_>,
    version: i16,
    shared: &Shared,
) -> Result<(Vec<u8>, u64), String> {
    let (segs, parked) = handle_fetch_vectored(body, version, shared).await?;
    let total: usize = segs.iter().map(ReplySeg::len).sum();
    let mut flat = Vec::with_capacity(total);
    for s in segs {
        flat.extend_from_slice(s.as_slice());
    }
    Ok((flat, parked))
}

/// Handle Fetch v0-v10 returning scatter-gather `ReplySeg`s for `write_vectored` (`17-3`).
pub async fn handle_fetch_vectored(
    body: &mut Reader<'_>,
    version: i16,
    shared: &Shared,
) -> Result<(Vec<ReplySeg>, u64), String> {
    let req = parse_fetch(body, version)?;
    let mut global_left: Option<i64> = Some(
        req.max_bytes
            .map(|m| (m.max(0) as i64).min(MAX_FETCH_BYTES))
            .unwrap_or(MAX_FETCH_BYTES),
    );
    let topics = resolve_targets(shared, &req, &mut global_left);
    let min = req.min_bytes.max(1) as usize;
    let deadline = if req.max_wait_time > 0 {
        Instant::now().checked_add(Duration::from_millis(
            req.max_wait_time.min(MAX_FETCH_WAIT_MS) as u64,
        ))
    } else {
        None
    };
    // Distinct park keys: child-stream meta keys of the live targets.
    let mut keys: Vec<Vec<u8>> = topics
        .iter()
        .flat_map(|t| t.targets.iter().filter_map(|g| g.stream.as_ref()))
        .map(|(prefix, stream)| model::meta_key(prefix, stream))
        .collect();
    keys.sort();
    keys.dedup();

    let ert = crate::state::extent_runtime(shared);
    let scan_once = || async {
        let mut parts: Vec<(String, Vec<PartOut>)> = Vec::with_capacity(topics.len());
        let mut total = 0usize;
        let mut live = false;
        for t in &topics {
            let mut outs = Vec::with_capacity(t.targets.len());
            for g in &t.targets {
                let out = match &g.stream {
                    None => PartOut {
                        partition: g.partition,
                        error: errors::UNKNOWN_TOPIC_OR_PARTITION,
                        hwm: -1,
                        log_start_offset: -1,
                        record_bytes: 0,
                        records: Vec::new(),
                    },
                    Some((prefix, stream)) => {
                        live = true;
                        if let Some(rt) = ert.as_ref().filter(|_| g.partition >= 0) {
                            match crate::extent::runtime::get_or_open_kafka_partition(rt, &t.name, g.partition as u32) {
                                Ok(part) => {
                                    let fr = super::extent_log::kafka_extent_fetch(&part, g.fetch_offset, g.budget.max(0) as usize).await;
                                    PartOut {
                                        partition: g.partition,
                                        error: fr.error,
                                        hwm: fr.hwm,
                                        log_start_offset: fr.log_start_offset,
                                        record_bytes: fr.record_bytes,
                                        records: fr.batches,
                                    }
                                }
                                Err(_) => PartOut {
                                    partition: g.partition,
                                    error: errors::UNKNOWN_SERVER_ERROR,
                                    hwm: -1,
                                    log_start_offset: -1,
                                    record_bytes: 0,
                                    records: Vec::new(),
                                },
                            }
                        } else {
                            read_partition(
                                shared,
                                &t.name,
                                prefix,
                                stream,
                                g.partition,
                                g.fetch_offset,
                                g.budget,
                            )?
                        }
                    }
                };
                total += out.record_bytes;
                outs.push(out);
            }
            parts.push((t.name.clone(), outs));
        }
        Ok::<ScanResult, String>((parts, total, live))
    };

    // Fast path (`21-5`): scan once BEFORE touching wait_hub so hot non-empty fetches
    // skip Arc<Waiter> + DashMap register/unregister completely.
    let (first_parts, first_total, first_live) = scan_once().await?;
    if first_total >= min
        || deadline.is_none_or(|d| Instant::now() >= d)
        || keys.is_empty()
        || !first_live
    {
        return Ok((fetch_body_vectored(version, &first_parts), 0));
    }

    let mut parked_ms: u64 = 0;
    loop {
        // Double-checked park: register BEFORE re-scanning (closes the lost-notify race).
        let waiter = Arc::new(wait::new_waiter());
        for k in &keys {
            wait::register_shared(&shared.wait_hub, k, &waiter);
        }
        let (parts, total, live) = scan_once().await?;
        let spent = deadline.is_none_or(|d| Instant::now() >= d);
        if total >= min || spent || keys.is_empty() || !live {
            for k in &keys {
                wait::unregister(&shared.wait_hub, k, &waiter);
            }
            return Ok((fetch_body_vectored(version, &parts), parked_ms));
        }
        // Renewable slice: at most MAX_SLICE and never past the deadline.
        let now = Instant::now();
        let slice = deadline
            .map(|d| (d - now).min(Duration::from_millis(MAX_SLICE_MS)))
            .unwrap_or(Duration::from_millis(MAX_SLICE_MS));
        let _unreg =
            wait::UnregisterGuard::new(&shared.wait_hub, keys.clone(), Arc::clone(&waiter));
        let parked = Instant::now();
        let _ = wait::wait_async(&waiter, slice).await;
        parked_ms += parked.elapsed().as_millis() as u64;
        drop(_unreg);
    }
}

/// Parse a Fetch request (classic framing, v0-v10).
fn parse_fetch(body: &mut Reader<'_>, version: i16) -> Result<FetchReq, String> {
    let bad = || "malformed fetch request".to_string();
    let _replica_id = body.i32().ok_or_else(bad)?;
    let max_wait_time = body.i32().ok_or_else(bad)?;
    let min_bytes = body.i32().ok_or_else(bad)?;
    let max_bytes = (version >= 3)
        .then(|| body.i32().ok_or_else(bad))
        .transpose()?;
    if version >= 4 {
        let _isolation_level = body.i8().ok_or_else(bad)?;
    }
    if version >= 7 {
        let _session_id = body.i32().ok_or_else(bad)?;
        let _session_epoch = body.i32().ok_or_else(bad)?;
    }
    let n_topics = body.array_len().ok_or_else(bad)?.unwrap_or(0);
    if n_topics > 4096 {
        return Err(bad());
    }
    let mut topics = Vec::with_capacity(n_topics.min(1024));
    for _ in 0..n_topics {
        let name = body.string().ok_or_else(bad)?;
        let n_parts = body.array_len().ok_or_else(bad)?.unwrap_or(0);
        if n_parts > 4096 {
            return Err(bad());
        }
        let mut parts = Vec::with_capacity(n_parts.min(1024));
        for _ in 0..n_parts {
            let partition = body.i32().ok_or_else(bad)?;
            if version >= 9 {
                let _current_leader_epoch = body.i32().ok_or_else(bad)?;
            }
            let fetch_offset = body.i64().ok_or_else(bad)?;
            if version >= 5 {
                let _log_start_offset = body.i64().ok_or_else(bad)?;
            }
            let partition_max_bytes = body.i32().ok_or_else(bad)?;
            parts.push(PartReq {
                partition,
                fetch_offset,
                partition_max_bytes,
            });
        }
        topics.push(TopicReq { name, parts });
    }
    if version >= 7 {
        // forgotten_topics_data: parsed (shape-validated) and ignored --
        // there are no incremental fetch sessions to forget from.
        let n = body.array_len().ok_or_else(bad)?.unwrap_or(0);
        if n > 4096 {
            return Err(bad());
        }
        for _ in 0..n {
            let _topic = body.string().ok_or_else(bad)?;
            let n_parts = body.array_len().ok_or_else(bad)?.unwrap_or(0);
            if n_parts > 4096 {
                return Err(bad());
            }
            for _ in 0..n_parts {
                let _partition = body.i32().ok_or_else(bad)?;
            }
        }
    }
    Ok(FetchReq {
        max_wait_time,
        min_bytes,
        max_bytes,
        topics,
    })
}

/// Resolve every requested partition to its child stream (or an error
/// target). `global_left` is the v3+ request-wide records budget every
/// partition draws from.
fn resolve_targets(
    shared: &Shared,
    req: &FetchReq,
    global_left: &mut Option<i64>,
) -> Vec<TopicTargets> {
    req.topics
        .iter()
        .map(|t| {
            let targets = t
                .parts
                .iter()
                .map(|p| {
                    let stream = resolve_stream(shared, &t.name, p.partition);
                    let budget = match (stream.is_some(), global_left.as_mut()) {
                        (true, Some(left)) => {
                            let take = (*left).min(p.partition_max_bytes.max(0) as i64);
                            *left = (*left - take).max(0);
                            take.max(MIN_PARTITION_BUDGET as i64) as i32
                        }
                        (true, None) => p.partition_max_bytes.max(MIN_PARTITION_BUDGET),
                        (false, _) => 0,
                    };
                    Target {
                        partition: p.partition,
                        fetch_offset: p.fetch_offset,
                        budget,
                        stream,
                    }
                })
                .collect();
            TopicTargets {
                name: t.name.clone(),
                targets,
            }
        })
        .collect()
}

/// `(prefix, stream)` of a known topic-partition; `None` = unknown.
fn resolve_stream(shared: &Shared, topic: &str, partition: i32) -> Option<(Vec<u8>, Vec<u8>)> {
    mapping::validate_topic(topic.as_bytes()).ok()?;
    let parent = topic.as_bytes().to_vec();
    let prefix = log_adapter::parent_prefix(shared, &parent);
    let live = shared.lite.stats.streams_live.load(std::sync::atomic::Ordering::Relaxed);
    let child = fast_path::resolve_child_cached(&shared.store, topic, partition, live, || {
        mapping::partition_queue(&shared.store, &prefix, &parent, partition).map_err(|_| errors::UNKNOWN_SERVER_ERROR)
    }).ok()??;
    let mut stream = parent;
    stream.push(b'/');
    stream.extend_from_slice(&child);
    Some((prefix, stream))
}

/// Read one partition: the records batch + high watermark.
fn read_partition(
    shared: &Shared,
    topic: &str,
    prefix: &[u8],
    stream: &[u8],
    partition: i32,
    fetch_offset: i64,
    budget: i32,
) -> Result<PartOut, String> {
    let meta = match model::read_meta(&shared.store, prefix, stream, Some(shared.lite.as_ref()))? {
        model::MetaRead::Live(m) => m,
        _ => return Err("stream vanished".to_string()),
    };
    let port = state::storage_port(shared);
    let eff_len = fast_path::ensure_kblk_state(&shared.store, &port, topic, partition, || meta.len)?.max(meta.len);
    let (lwm, hwm) =
        log_adapter::effective_bounds_cached(&shared.store, &port, topic, partition, eff_len);
    if fetch_offset < lwm as i64 || fetch_offset > hwm as i64 {
        return Ok(PartOut {
            partition,
            error: errors::OFFSET_OUT_OF_RANGE,
            hwm: hwm as i64,
            log_start_offset: lwm as i64,
            record_bytes: 0,
            records: Vec::new(),
        });
    }
    let rel_ordinal = (fetch_offset as u64).saturating_sub(lwm);
    let codec = log_adapter::effective_fetch_codec_cached(&shared.store, &port, topic, partition);
    let records = fast_path::collect_records_vectored(
        &shared.store,
        &port,
        topic,
        partition,
        prefix,
        stream,
        eff_len,
        meta.last_id(),
        rel_ordinal,
        fetch_offset,
        codec,
        budget.max(MIN_PARTITION_BUDGET) as usize,
    )?;
    let record_bytes = records.iter().map(Bytes::len).sum();
    Ok(PartOut {
        partition,
        error: errors::NONE,
        hwm: hwm as i64,
        log_start_offset: lwm as i64,
        record_bytes,
        records,
    })
}

/// Response body v0-v10 as zero-copy scatter-gather segments (`17-3`).
fn fetch_body_vectored(version: i16, topics: &[(String, Vec<PartOut>)]) -> Vec<ReplySeg> {
    let mut segs = Vec::with_capacity(8);
    let mut hdr = Vec::with_capacity(128);
    if version >= 1 {
        put_i32(&mut hdr, 0); // throttle_time_ms
    }
    if version >= 7 {
        put_i16(&mut hdr, 0); // top-level error_code
        put_i32(&mut hdr, 0); // session_id (no incremental sessions)
    }
    put_array_len(&mut hdr, topics.len());
    for (name, parts) in topics {
        put_string(&mut hdr, name);
        put_array_len(&mut hdr, parts.len());
        for p in parts {
            put_i32(&mut hdr, p.partition);
            put_i16(&mut hdr, p.error);
            put_i64(&mut hdr, p.hwm);
            if version >= 4 {
                put_i64(&mut hdr, p.hwm); // last_stable_offset
            }
            if version >= 5 {
                put_i64(&mut hdr, p.log_start_offset);
            }
            if version >= 4 {
                put_null_array_len(&mut hdr); // aborted_transactions: null
            }
            if version >= 11 {
                put_i32(&mut hdr, -1); // preferred_read_replica
            }
            put_i32(&mut hdr, p.record_bytes as i32);
            if !p.records.is_empty() {
                segs.push(ReplySeg::Owned(std::mem::take(&mut hdr)));
                for chunk in &p.records {
                    segs.push(ReplySeg::Shared(chunk.clone()));
                }
            }
        }
    }
    if !hdr.is_empty() {
        segs.push(ReplySeg::Owned(hdr));
    }
    segs
}

/// Cluster-mode hook (`22-4`): serve zero-decode streaming Fetch directly from Extent Store
/// replicas when the partition is registered in `KafkaExtentRegistry`.
pub async fn try_fetch_extent_partition(
    registry: &crate::kafka::extent_log::KafkaExtentRegistry,
    topic: &str,
    partition: u32,
    fetch_offset: i64,
    max_bytes: usize,
) -> Option<crate::kafka::extent_log::KafkaExtentFetchResult> {
    let part = registry.get(topic, partition)?;
    Some(crate::kafka::extent_log::kafka_extent_fetch(&part, fetch_offset, max_bytes).await)
}
