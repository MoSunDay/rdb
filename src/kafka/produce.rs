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

/// Contiguous `KBLK` fast-path Produce (`17-3`): writes ONLY 2 KV ops (`meta` + 1 sealed
/// `KBLK` block) inside the partition latch (~15us) and coalesces Stage-B `fdatasync` (`RPO=0`).
#[allow(clippy::too_many_arguments)]
async fn produce_one_kblk(
    shared: &Shared,
    topic: &str,
    partition: i32,
    prefix: &[u8],
    parent: &[u8],
    child: &[u8],
    fire_and_forget: bool,
    pre_now: u64,
    fast: FastKblkBatch,
) -> Result<i64, i16> {
    let mut stream = parent.to_vec();
    stream.push(b'/');
    stream.extend_from_slice(child);
    let mkey = model::meta_key(prefix, &stream);
    let _guard = latch::lock(&shared.latch, &mkey).await;
    let now = expire::now_ms().max(pre_now);
    let read = model::read_meta_published(&shared.store, prefix, &stream, Some(shared.lite.as_ref()))
        .map_err(|_| errors::UNKNOWN_SERVER_ERROR)?;
    let (meta, fresh) = match read {
        model::MetaRead::Live(m) => (m, false),
        _ => (model::MetaPayload { created_ms: now, ..Default::default() }, true),
    };
    let port = state::storage_port(shared);
    if let Some(dup_base) = idempotent::check_idempotent_batch(
        &port,
        topic,
        partition,
        fast.producer_id,
        fast.producer_epoch,
        fast.base_sequence,
        fast.count,
    )? {
        return Ok(dup_base);
    }
    let (_, cur_high) =
        log_adapter::effective_bounds_cached(&shared.store, &port, topic, partition, meta.len);
    let base = cur_high as i64;
    let first_id = model::auto_id((!fresh).then_some(meta.last_id()), now)
        .ok_or(errors::UNKNOWN_SERVER_ERROR)?;
    let n_chunks = batch_codec::inline_chunk_count(fast.wire_buf.len()) as u64;
    let seq_span = ((fast.count - 1) as u64).max(n_chunks - 1);
    let last_id = model::EntryId {
        ms: first_id.ms,
        seq: first_id
            .seq
            .checked_add(seq_span)
            .ok_or(errors::UNKNOWN_SERVER_ERROR)?,
    };
    let mut next = meta.clone();
    next.last_ms = last_id.ms;
    next.last_seq = last_id.seq;
    next.len += fast.count as u64;
    let old_expire = if fresh || meta.idle_ms == 0 {
        0
    } else {
        model::current_expire(&shared.store, prefix, &stream)
    };
    let new_expire = idle_deadline(&next, now).ok_or(errors::UNKNOWN_SERVER_ERROR)?;
    let batch_bytes = batch_codec::seal_hot_batch_template(
        fast.wire_buf,
        base,
        pre_now as i64,
        first_id.ms as i64,
        last_id.ms as i64,
    );
    let mut wb = WriteBatch::default();
    wb.put(&mkey, model::encode_meta_at(&next, new_expire));
    let written_chunks = batch_codec::put_kblk_inline(
        &mut wb,
        prefix,
        &stream,
        first_id,
        fast.count as u32,
        &batch_bytes,
    );
    let last_chunk_id = model::EntryId {
        ms: first_id.ms,
        seq: first_id.seq + written_chunks - 1,
    };
    if old_expire != new_expire {
        expire::set_ttl_entries(&mut wb, prefix, mkey.clone(), old_expire, new_expire);
    }
    let new_high = (base as u64).saturating_add(fast.count as u64);

    #[cfg(feature = "backend-orkv")]
    let staged_elr = {
        #[allow(irrefutable_let_patterns)]
        if let crate::store::Store::Orkv(orkv) = &*shared.store {
            if crate::store::orkv_store::supports_elr(orkv) {
                match crate::store::orkv_store::stage_batch_elr(orkv, wb) {
                    Ok(Some(st)) => Some(st),
                    _ => {
                        return if fire_and_forget { Ok(base) } else { Err(errors::UNKNOWN_SERVER_ERROR) };
                    }
                }
            } else if crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), wb)
                .await
                .is_err()
            {
                return if fire_and_forget { Ok(base) } else { Err(errors::UNKNOWN_SERVER_ERROR) };
            } else {
                None
            }
        } else if crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), wb)
            .await
            .is_err()
        {
            return if fire_and_forget { Ok(base) } else { Err(errors::UNKNOWN_SERVER_ERROR) };
        } else {
            None
        }
    };
    #[cfg(not(feature = "backend-orkv"))]
    let staged_elr: Option<()> = {
        if crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), wb)
            .await
            .is_err()
        {
            return if fire_and_forget { Ok(base) } else { Err(errors::UNKNOWN_SERVER_ERROR) };
        }
        None
    };

    let _ = log_adapter::record_produce_meta_fast(&shared.store, &port, topic, partition, new_high, 0);
    let hot_batch = HotBatch {
        base_ord: meta.len,
        count: fast.count as u64,
        codec_id: 0,
        encoded: batch_bytes,
    };
    fast_path::on_produce_kblk(
        &shared.store,
        topic,
        partition,
        meta.len,
        meta.last_id(),
        next.len,
        new_high,
        last_chunk_id,
        last_id,
        hot_batch,
    );
    let _ = idempotent::record_idempotent_batch(
        &port,
        topic,
        partition,
        fast.producer_id,
        fast.producer_epoch,
        fast.base_sequence,
        fast.count,
        base,
    );
    drop(_guard);

    #[cfg(feature = "backend-orkv")]
    if let Some(staged) = staged_elr {
        if !elr_coalescer::await_kafka_elr(Arc::clone(&shared.store), staged, fire_and_forget).await
            && !fire_and_forget
        {
            return Err(errors::UNKNOWN_SERVER_ERROR);
        }
    }
    if fresh {
        shared.lite.stats.streams_live.fetch_add(1, Ordering::Relaxed);
        offset::remove_stream(&shared.lite.offsets, &stream);
    }
    stat_bump(&shared.lite.stats.messages, fast.count as u64);
    monitor::observe_lite_message(&shared.monitor, "add", fast.count as u64);
    wait::notify(&shared.wait_hub, &mkey);
    wait::notify(&shared.wait_hub, &model::meta_key(prefix, parent));
    Ok(base)
}

/// Idle deadline of the post-append meta (0 = none); `None` = overflow
/// (reject instead of arming a wrapped, instantly-past deadline).
fn idle_deadline(meta: &model::MetaPayload, now: u64) -> Option<u64> {
    if meta.idle_ms == 0 {
        return Some(0);
    }
    now.max(meta.last_ms).checked_add(meta.idle_ms)
}

/// RecordBatch parse failure -> Kafka error code (parse_batch checks in
/// spec order: magic, CRC, compression; message prefixes are stable and
/// unit-anchored).
pub(super) fn classify_parse_err(e: String) -> i16 {
    if e.contains("magic") {
        errors::UNSUPPORTED_VERSION
    } else if e.contains("compressed") {
        errors::UNSUPPORTED_COMPRESSION_TYPE
    } else {
        errors::CORRUPT_MESSAGE
    }
}

/// Record -> Lite field pairs (see the module map).
#[cfg(test)]
pub(super) fn record_fields(rec: &Record) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(3);
    if let Some(k) = &rec.key {
        out.push((b"k".to_vec(), k.clone()));
    }
    match &rec.value {
        Some(v) => out.push((b"v".to_vec(), v.clone())),
        None => out.push((b"__null__".to_vec(), Vec::new())),
    }
    if !rec.headers.is_empty() {
        out.push((b"h".to_vec(), headers_json(&rec.headers).into_bytes()));
    }
    out
}

/// Headers as `[{"x":hex(name),"v":null},{"x":hex(name),"v":"<hex>"}]`
/// -- BOTH the name and the value hex-encoded: a Kafka header name is
/// raw wire bytes the protocol never validates as UTF-8, so it is
/// stored byte-exact (a lossy name transcoding would be irreversible
/// and could collapse distinct names onto one string). The name rides
/// under a distinct `"x"` key so legacy entries (`"n"` holding the
/// raw string) stay unambiguously readable -- an `"n"` string is
/// never reinterpreted as hex.
/// Inverse: [`parse_headers_json`].
pub(crate) fn headers_json(headers: &[(Vec<u8>, Option<Vec<u8>>)]) -> String {
    let mut out = String::from("[");
    for (i, (name, val)) in headers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let name = hex::encode(name);
        match val {
            None => out.push_str(&format!("{{\"x\":\"{name}\",\"v\":null}}")),
            Some(v) => out.push_str(&format!(
                "{{\"x\":\"{name}\",\"v\":\"{}\"}}",
                hex::encode(v)
            )),
        }
    }
    out.push(']');
    out
}

/// Inverse of [`headers_json`]: the stored `"h"` pair bytes back to
/// record headers. Per item BOTH forms decode (each must carry `"v"`):
/// - current `{"x":"<hex>","v":null|"hex"}` (byte-exact names);
/// - legacy `{"n":"<utf8>","v":null|"hex"}` (entries written before
///   name fidelity; the stored name was a UTF-8 string already, so
///   reading it back as bytes loses nothing).
///
/// Anything malformed or shape-mismatched -- not JSON, not an array,
/// items without exactly two recognized keys, a bad hex name/value --
/// yields None; the caller (fetch replay) then keeps the generic
/// envelope fallback. An empty array is Some(vec![]) -- whether that
/// differs from "no h pair at all" is the caller's call.
/// Storage format itself is forward-compatible (legacy data stays
/// readable; the writer only emits the `"x"` form).
pub(crate) fn parse_headers_json(bytes: &[u8]) -> Option<RecordHeaders> {
    let items = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .as_array()?
        .clone();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        if obj.len() != 2 || !obj.contains_key("v") {
            return None;
        }
        let name = match (obj.get("x"), obj.get("n")) {
            (Some(serde_json::Value::String(h)), None) => hex::decode(h).ok()?,
            (None, Some(serde_json::Value::String(s))) => s.clone().into_bytes(),
            _ => return None,
        };
        let val = match obj.get("v")? {
            serde_json::Value::Null => None,
            serde_json::Value::String(h) => Some(hex::decode(h).ok()?),
            _ => return None,
        };
        out.push((name, val));
    }
    Some(out)
}

fn parse_produce_req(body: &mut Reader<'_>, version: i16) -> Result<ProduceReq, String> {
    if version >= 3 {
        // transactional_id (v3+): this front is not transactional, the
        // id is parsed and ignored.
        body.nullable_string().ok_or("malformed produce request")?;
    }
    let required_acks = body.i16().ok_or("malformed produce request")?;
    let _timeout_ms = body.i32().ok_or("malformed produce request")?;
    let n_topics = body
        .array_len()
        .ok_or("malformed produce request")?
        .unwrap_or(0);
    let mut topics = Vec::with_capacity(n_topics.min(1024));
    for _ in 0..n_topics {
        let name = body.string().ok_or("malformed produce topic")?;
        let n_parts = body
            .array_len()
            .ok_or("malformed produce request")?
            .unwrap_or(0);
        let mut targets = Vec::with_capacity(n_parts.min(1024));
        for _ in 0..n_parts {
            let partition = body.i32().ok_or("malformed produce partition")?;
            let records = body
                .bytes()
                .ok_or("malformed produce records")?
                .map(|b| b.to_vec());
            targets.push(Target { partition, records });
        }
        topics.push((name, targets));
    }
    Ok(ProduceReq {
        required_acks,
        topics,
    })
}

/// Response body v0-v2: responses[topic[partition,error,base_offset
/// (,log_append_time on v2)]].
fn produce_body(version: i16, topics: Vec<(String, Vec<PartitionOut>)>) -> Vec<u8> {
    let mut out = Vec::new();
    put_array_len(&mut out, topics.len());
    for (name, parts) in topics {
        put_string(&mut out, &name);
        put_array_len(&mut out, parts.len());
        for p in parts {
            put_i32(&mut out, p.partition);
            put_i16(&mut out, p.error);
            put_i64(&mut out, p.base_offset);
            if version >= 2 {
                put_i64(&mut out, -1); // log_append_time
            }
        }
    }
    if version >= 1 {
        put_i32(&mut out, 0); // throttle_time_ms trails the responses array
    }
    out
}
