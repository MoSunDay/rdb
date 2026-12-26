//! Kafka KBLK single-write fast path, header JSON codec, and Produce wire codec (`18-4` split).

use super::*;

/// Contiguous `KBLK` fast-path Produce (`17-3`): writes ONLY 2 KV ops (`meta` + 1 sealed
/// `KBLK` block) inside the partition latch (~15us) and coalesces Stage-B `fdatasync` (`RPO=0`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn produce_one_kblk(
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
pub(super) fn idle_deadline(meta: &model::MetaPayload, now: u64) -> Option<u64> {
    if meta.idle_ms == 0 {
        return Some(0);
    }
    now.max(meta.last_ms).checked_add(meta.idle_ms)
}

/// RecordBatch parse failure -> Kafka error code (parse_batch checks in
/// spec order: magic, CRC, compression; message prefixes are stable and
/// unit-anchored).
pub(crate) fn classify_parse_err(e: String) -> i16 {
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
pub(crate) fn record_fields(rec: &Record) -> Vec<(Vec<u8>, Vec<u8>)> {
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

pub(super) fn parse_produce_req(body: &mut Reader<'_>, version: i16) -> Result<ProduceReq, String> {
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
pub(super) fn produce_body(version: i16, topics: Vec<(String, Vec<PartitionOut>)>) -> Vec<u8> {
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
