//! Produce (api 0) v0-v3: append Kafka RecordBatch v2 payloads onto the
//! mapped Lite queue.
//!
//! Version policy: v0-v2 advertised (v3 adds transactional_id; this
//! front does no transactions, so librdkafka/franz-go settle on v2).
//! Request bodies are identical across v0-v2; the v2 response adds
//! log_append_time (always -1: arrival ids carry no Kafka append time).
//!
//! Unknown topics: with `kafka_auto_create_topics` (default false) the
//! broker materializes the topic (one default partition, the
//! CreateTopics path in `topic_store`) and proceeds; with the default
//! the partition answers UNKNOWN_TOPIC_OR_PARTITION(3) byte-for-byte.
//!
//! Durability: acks 1/-1 both mean ONE synchronous batched fsync of the
//! whole request's records (meta + entries together) -- there is no ISR
//! (single node; documented divergence in features/kafka-front.md).
//! acks=0 writes through the detached batch path and sends NO response
//! bytes (the spec behavior: the broker does not answer acks=0), so the
//! connection keeps streaming requests.
//!
//! Field mapping (record -> Lite entry pairs; names are envelope
//! internals, see kafka-front.md):
//! - key non-null, no headers -> 2 pairs ("k", key) ("v", value)
//! - key null, no headers     -> 1 pair ("v", value)
//! - headers non-empty        -> + ("h", headers JSON); key pair omitted
//!   when the key is null
//! - a NULL key/value slot is written as the pair ("__null__", b"") so
//!   tombstones round-trip (an empty byte value stays ("v", b""))

use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::store::WriteBatch;

use bytes::Bytes;

use crate::ds::{expire, latch, wait};
use crate::kafka::batch_codec::{self, FastKblkBatch, HotBatch};
use crate::kafka::elr_coalescer;
use crate::kafka::errors;
use crate::kafka::fast_path;
use crate::kafka::frame::{put_array_len, put_i16, put_i32, put_i64, put_string, Reader};
use crate::kafka::idempotent;
use crate::kafka::log_adapter;
use crate::kafka::mapping;
use crate::kafka::record::{compression_of, parse_batch, RecordHeaders};
#[cfg(test)]
use crate::kafka::record::Record;
use crate::lite::{model, offset, stat_bump};
use crate::monitor;
use crate::state::{self, Shared};

/// One requested topic-partition with its raw RecordBatch bytes.
struct Target {
    partition: i32,
    records: Option<Vec<u8>>,
}

/// Decoded request: acks + topics in request order (the reply mirrors it).
struct ProduceReq {
    required_acks: i16,
    topics: Vec<(String, Vec<Target>)>,
}

/// One partition entry of the response.
struct PartitionOut {
    partition: i32,
    error: i16,
    base_offset: i64,
}

/// Handle Produce v0-v3 (unit-test wrapper taking `&Shared`).
pub async fn handle_produce(
    body: &mut Reader<'_>,
    version: i16,
    shared: &Shared,
) -> Result<Option<Vec<u8>>, String> {
    handle_produce_inner(body, version, shared, None).await
}

/// Handle Produce v0-v3 with `Arc<Shared>` enabling cross-connection merged KBLK ELR waves.
pub async fn handle_produce_arc(
    body: &mut Reader<'_>,
    version: i16,
    shared: &Arc<Shared>,
) -> Result<Option<Vec<u8>>, String> {
    handle_produce_inner(body, version, shared, Some(shared)).await
}

async fn handle_produce_inner(
    body: &mut Reader<'_>,
    version: i16,
    shared: &Shared,
    shared_arc: Option<&Arc<Shared>>,
) -> Result<Option<Vec<u8>>, String> {
    let req = parse_produce_req(body, version)?;
    let valid_acks = matches!(req.required_acks, -1..=1);
    let mut topics_out = Vec::with_capacity(req.topics.len());
    for (name, targets) in &req.topics {
        let mut parts = Vec::with_capacity(targets.len());
        for t in targets {
            let out = if !valid_acks {
                // Kafka: any acks other than 0/1/-1 fails every partition.
                PartitionOut {
                    partition: t.partition,
                    error: errors::INVALID_REQUIRED_ACKS,
                    base_offset: -1,
                }
            } else {
                match produce_one(shared, shared_arc, name, t, req.required_acks).await {
                    Ok(base) => PartitionOut {
                        partition: t.partition,
                        error: errors::NONE,
                        base_offset: base,
                    },
                    Err(code) => PartitionOut {
                        partition: t.partition,
                        error: code,
                        base_offset: -1,
                    },
                }
            };
            parts.push(out);
        }
        topics_out.push((name.clone(), parts));
    }
    if req.required_acks == 0 {
        return Ok(None);
    }
    Ok(Some(produce_body(version, topics_out)))
}

/// Append one target's records; `Ok(base_offset)` = the pre-append meta
/// len. All records of the batch land in ONE WriteBatch + one fsync
/// (acks 1/-1) or one detached write (acks 0).
async fn produce_one(
    shared: &Shared,
    shared_arc: Option<&Arc<Shared>>,
    topic: &str,
    target: &Target,
    required_acks: i16,
) -> Result<i64, i16> {
    let fire_and_forget = required_acks == 0;
    mapping::validate_topic(topic.as_bytes())?;
    let _policy =
        log_adapter::enforce_produce_fence(shared, topic, target.partition, required_acks)?;
    let parent = topic.as_bytes().to_vec();
    let prefix = log_adapter::parent_prefix(shared, &parent);
    let live = shared.lite.stats.streams_live.load(Ordering::Relaxed);
    let lookup = || {
        mapping::partition_queue(&shared.store, &prefix, &parent, target.partition)
            .map_err(|_| errors::UNKNOWN_SERVER_ERROR)
    };
    let child = match fast_path::resolve_child_cached(&shared.store, topic, target.partition, live, lookup)? {
        Some(child) => child,
        None => {
            // Unknown topic: with `kafka_auto_create_topics` the broker
            // materializes it (one default partition) and retries the
            // mapping; the default (false) keeps the historical
            // UNKNOWN_TOPIC_OR_PARTITION(3) byte-for-byte.
            if !shared.conf.kafka_auto_create_topics {
                return Err(errors::UNKNOWN_TOPIC_OR_PARTITION);
            }
            super::topic_store::ensure_topic(shared, &parent).await?;
            lookup()?.ok_or(errors::UNKNOWN_TOPIC_OR_PARTITION)?
        }
    };
    let raw = target.records.as_deref().ok_or(errors::CORRUPT_MESSAGE)?; // null records: nothing to append
    if target.partition >= 0 {
        if let Some(ert) = crate::state::extent_runtime(shared) {
            let part = crate::extent::runtime::get_or_open_kafka_partition(&ert, topic, target.partition as u32)
                .map_err(|_| errors::UNKNOWN_SERVER_ERROR)?;
            let res = super::extent_log::kafka_extent_produce_coalesced(&part, raw)
                .await
                .map_err(|(code, _)| code)?;
            let mut stream = parent.clone();
            stream.push(b'/');
            stream.extend_from_slice(&child);
            let mkey = model::meta_key(&prefix, &stream);
            crate::ds::wait::notify(&shared.wait_hub, &mkey);
            return Ok(res.base_offset);
        }
    }
    let pre_now = expire::now_ms();
    if let Some(fast) = batch_codec::try_prepare_fast_kblk(raw, pre_now as i64)
        .map_err(classify_parse_err)?
    {
        if let Some(sh_arc) = shared_arc.filter(|s| elr_coalescer::can_merge_kblk_wave(s)) {
            let mut stream = parent.clone();
            stream.push(b'/');
            stream.extend_from_slice(&child);
            let mkey = model::meta_key(&prefix, &stream);
            return elr_coalescer::commit_kblk_wave(
                sh_arc,
                elr_coalescer::KblkJob {
                    topic: topic.to_string(),
                    partition: target.partition,
                    prefix,
                    parent,
                    stream,
                    mkey,
                    fire_and_forget,
                    pre_now,
                    fast,
                    reply: None,
                },
            )
            .await;
        }
        return produce_one_kblk(
            shared,
            topic,
            target.partition,
            &prefix,
            &parent,
            &child,
            fire_and_forget,
            pre_now,
            fast,
        )
        .await;
    }
    let batch = parse_batch(raw).map_err(classify_parse_err)?;
    let codec = compression_of(batch.attributes);
    let rec_count = batch.records.len();

    // Pre-encode Lite entry values & pre-seal HotBatch template BEFORE acquiring the
    // partition latch so concurrent producers run CPU/CRC work in parallel (`17-3`).
    let encoded_entries: Vec<Bytes> = batch
        .records
        .iter()
        .map(|rec| Bytes::from(fast_path::encode_record_entry(rec)))
        .collect();
    let hot_tpl = if codec == 0
        && rec_count > 0
        && batch.records.iter().all(|r| r.timestamp_delta == 0)
    {
        batch_codec::prepare_hot_batch_template(raw, pre_now as i64)
    } else {
        None
    };

    let mut stream = parent.clone();
    stream.push(b'/');
    stream.extend_from_slice(&child);
    let mkey = model::meta_key(&prefix, &stream);
    let _guard = latch::lock(&shared.latch, &mkey).await;
    let now = expire::now_ms().max(pre_now);
    let read = model::read_meta_published(&shared.store, &prefix, &stream, Some(shared.lite.as_ref()))
        .map_err(|_| errors::UNKNOWN_SERVER_ERROR)?;
    let (meta, fresh) = match read {
        model::MetaRead::Live(m) => (m, false),
        _ => (
            model::MetaPayload {
                created_ms: now,
                ..Default::default()
            },
            true,
        ),
    };
    let port = state::storage_port(shared);
    if let Some(dup_base) = idempotent::check_idempotent_batch(
        &port,
        topic,
        target.partition,
        batch.producer_id,
        batch.producer_epoch,
        batch.base_sequence,
        rec_count,
    )? {
        return Ok(dup_base);
    }
    let (_, cur_high) = log_adapter::effective_bounds_cached(
        &shared.store,
        &port,
        topic,
        target.partition,
        meta.len,
    );
    let base = cur_high as i64;
    if rec_count == 0 {
        return Ok(base); // empty batch: a no-op probe, no meta touch
    }
    let mut ids = Vec::with_capacity(rec_count);
    let mut last = (!fresh).then_some(meta.last_id());
    for _ in 0..rec_count {
        let id = model::auto_id(last, now).ok_or(errors::UNKNOWN_SERVER_ERROR)?;
        ids.push(id);
        last = Some(id);
    }
    let mut next = meta.clone();
    next.last_ms = ids.last().map(|i| i.ms).unwrap_or(0);
    next.last_seq = ids.last().map(|i| i.seq).unwrap_or(0);
    next.len += ids.len() as u64;
    let old_expire = if fresh || meta.idle_ms == 0 {
        0
    } else {
        model::current_expire(&shared.store, &prefix, &stream)
    };
    let new_expire = match idle_deadline(&next, now) {
        Some(d) => d,
        None => return Err(errors::UNKNOWN_SERVER_ERROR),
    };

    let mut wb = WriteBatch::default();
    wb.put(&mkey, model::encode_meta_at(&next, new_expire));
    for (id, enc) in ids.iter().zip(encoded_entries) {
        wb.put_bytes_owned(model::entry_key(&prefix, &stream, *id), enc);
    }
    if old_expire != new_expire {
        expire::set_ttl_entries(&mut wb, &prefix, mkey.clone(), old_expire, new_expire);
    }
    let new_high = (base as u64).saturating_add(ids.len() as u64);

    // Aether 2-stage ELR commit (`17-3`): Stage A (~15us WAL+MemTable) runs inside the
    // partition latch, then we release the latch BEFORE Stage B single-Leader `fdatasync`.
    #[cfg(feature = "backend-orkv")]
    let staged_elr = {
        #[allow(irrefutable_let_patterns)]
        if let crate::store::Store::Orkv(orkv) = &*shared.store {
            if crate::store::orkv_store::supports_elr(orkv) {
                match crate::store::orkv_store::stage_batch_elr(orkv, wb) {
                    Ok(Some(st)) => Some(st),
                    _ => {
                        if !fire_and_forget {
                            return Err(errors::UNKNOWN_SERVER_ERROR);
                        }
                        return Ok(base);
                    }
                }
            } else {
                if crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), wb)
                    .await
                    .is_err()
                {
                    if !fire_and_forget {
                        return Err(errors::UNKNOWN_SERVER_ERROR);
                    }
                    return Ok(base);
                }
                None
            }
        } else {
            if crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), wb)
                .await
                .is_err()
            {
                if !fire_and_forget {
                    return Err(errors::UNKNOWN_SERVER_ERROR);
                }
                return Ok(base);
            }
            None
        }
    };
    #[cfg(not(feature = "backend-orkv"))]
    let staged_elr: Option<()> = {
        if crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), wb)
            .await
            .is_err()
        {
            if !fire_and_forget {
                return Err(errors::UNKNOWN_SERVER_ERROR);
            }
            return Ok(base);
        }
        None
    };

    let _ = log_adapter::record_produce_meta_fast(
        &shared.store,
        &port,
        topic,
        target.partition,
        new_high,
        codec,
    );
    let first_ms = ids[0].ms as i64;
    let last_ms = ids[ids.len() - 1].ms as i64;
    let hot_batch = hot_tpl.map(|tpl| HotBatch {
        base_ord: meta.len,
        count: ids.len() as u64,
        codec_id: codec,
        encoded: batch_codec::seal_hot_batch_template(tpl, base, pre_now as i64, first_ms, last_ms),
    });
    fast_path::on_produce_batch(
        &shared.store,
        topic,
        target.partition,
        meta.len,
        meta.last_id(),
        next.len,
        new_high,
        codec,
        &ids,
        hot_batch,
    );
    let _ = idempotent::record_idempotent_batch(
        &port,
        topic,
        target.partition,
        batch.producer_id,
        batch.producer_epoch,
        batch.base_sequence,
        rec_count,
        base,
    );
    drop(_guard);

    #[cfg(feature = "backend-orkv")]
    if let Some(staged) = staged_elr {
        // Single-Leader hrtimer Stage-B coalescer (`staged_waiters == 1`, strict `RPO=0`).
        if !elr_coalescer::await_kafka_elr(Arc::clone(&shared.store), staged, fire_and_forget).await
            && !fire_and_forget
        {
            return Err(errors::UNKNOWN_SERVER_ERROR);
        }
    }
    if fresh {
        shared
            .lite
            .stats
            .streams_live
            .fetch_add(1, Ordering::Relaxed);
        offset::remove_stream(&shared.lite.offsets, &stream);
    }
    stat_bump(&shared.lite.stats.messages, ids.len() as u64);
    monitor::observe_lite_message(&shared.monitor, "add", ids.len() as u64);
    // Wake blocked readers parked on this queue's meta AND the parent's
    // (same hub-key discipline as the XADD path).
    wait::notify(&shared.wait_hub, &mkey);
    wait::notify(&shared.wait_hub, &model::meta_key(&prefix, &parent));
    Ok(base)
}

#[path = "produce_batch.rs"]
mod produce_batch;
#[cfg(test)]
pub(super) use self::produce_batch::record_fields;
pub(crate) use self::produce_batch::{headers_json, parse_headers_json};
pub(super) use self::produce_batch::classify_parse_err;
use self::produce_batch::{idle_deadline, parse_produce_req, produce_body, produce_one_kblk};
