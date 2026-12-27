//! Atomic single-`fdatasync` wave execution for RocksMQ `/produce_batch`
//! (`30-2`, strict `SyncMode::Full` `RPO=0`).
//!
//! Preserves 100% byte-identical per-item HTTP status, body text, ascending
//! Stream ID ordering, delayed-row staging, error isolation, and waiter
//! wakeups vs sequential `api::produce` in ONE ORkv `WriteBatch` + `1x fdatasync`.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::{json, Value as J};

use crate::ds::{expire, latch, wait};
use crate::lite::{
    self, delay,
    model::{self, MetaPayload, MetaRead},
    offset,
};
use crate::monitor;
use crate::resp::write_group_commit::commit_resp_batch_elr;
use crate::state::{Mode, Shared};
use crate::store::WriteBatch;

use super::api::{self, bad_request, server_error, HttpReply};
use super::batch::{item_json, produce_batch_serial, produce_item};

pub(crate) struct StreamMetaKey {
    pub(crate) stream: Vec<u8>,
    pub(crate) parent: Vec<u8>,
    pub(crate) prefix: Vec<u8>,
    pub(crate) mkey: Vec<u8>,
}

struct ProduceItemPlan {
    idx: usize,
    mkey: Vec<u8>,
    delay_ms: u64,
    payload: Vec<u8>,
}

struct StreamBatchState {
    key: StreamMetaKey,
    meta: MetaPayload,
    was_fresh: bool,
    has_prev: bool,
    old_expire: u64,
    new_expire: u64,
    added: u64,
    any_non_delayed: bool,
    load_err: Option<String>,
}

pub(crate) fn stream_key_of(shared: &Shared, stream_str: &str) -> Option<StreamMetaKey> {
    let stream = stream_str.as_bytes().to_vec();
    let slash = stream.iter().position(|&b| b == b'/')?;
    let parent = stream[..slash].to_vec();
    let prefix = model::parent_prefix_for(shared.conf.keyspace_layout, &parent);
    let mkey = model::meta_key(&prefix, &stream);
    Some(StreamMetaKey { stream, parent, prefix, mkey })
}

pub(crate) fn encode_replies(replies: Vec<Option<HttpReply>>) -> HttpReply {
    let out: Vec<J> = replies
        .into_iter()
        .map(|r| item_json(r.unwrap_or_else(|| server_error("missing batch reply"))))
        .collect();
    HttpReply::json(200, json!(out).to_string().as_bytes())
}

fn count_reap_shared(shared: &Shared) {
    let stats = &shared.lite.stats;
    let mut cur = stats.streams_live.load(Ordering::Relaxed);
    while cur > 0 {
        match stats.streams_live.compare_exchange_weak(
            cur,
            cur - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(v) => cur = v,
        }
    }
    stats.streams_reaped.fetch_add(1, Ordering::Relaxed);
}

fn load_stream_state(shared: &Shared, key: StreamMetaKey, now: u64) -> StreamBatchState {
    match model::read_meta_published(&shared.store, &key.prefix, &key.stream, Some(shared.lite.as_ref())) {
        Err(e) => StreamBatchState {
            key, meta: MetaPayload::default(), was_fresh: false, has_prev: false,
            old_expire: 0, new_expire: 0, added: 0, any_non_delayed: false,
            load_err: Some(format!("ERR: xadd failed: {e}")),
        },
        Ok(MetaRead::Purged) => {
            count_reap_shared(shared);
            StreamBatchState {
                key, meta: MetaPayload { created_ms: now, ..Default::default() },
                was_fresh: true, has_prev: false, old_expire: 0, new_expire: 0,
                added: 0, any_non_delayed: false, load_err: None,
            }
        }
        Ok(MetaRead::Missing) => StreamBatchState {
            key, meta: MetaPayload { created_ms: now, ..Default::default() },
            was_fresh: true, has_prev: false, old_expire: 0, new_expire: 0,
            added: 0, any_non_delayed: false, load_err: None,
        },
        Ok(MetaRead::Live(meta)) => {
            let old_expire = model::current_expire(&shared.store, &key.prefix, &key.stream);
            StreamBatchState {
                key, meta, was_fresh: false, has_prev: true, old_expire,
                new_expire: old_expire, added: 0, any_non_delayed: false, load_err: None,
            }
        }
    }
}

/// Atomic single-`fdatasync` `/produce_batch` preserving exact `api::produce` parity.
pub(crate) async fn produce_batch_fast(shared: &Shared, items: &[J]) -> HttpReply {
    if shared.mode == Mode::Backup {
        return produce_batch_serial(shared, items).await;
    }
    if items.is_empty() {
        return HttpReply::json(200, b"[]");
    }

    let mut replies: Vec<Option<HttpReply>> = (0..items.len()).map(|_| None).collect();
    let mut plans: Vec<ProduceItemPlan> = Vec::with_capacity(items.len());
    let mut streams: BTreeMap<Vec<u8>, StreamMetaKey> = BTreeMap::new();

    for (idx, item) in items.iter().enumerate() {
        let (query, payload) = match produce_item(item) {
            Ok(v) => v,
            Err(e) => { replies[idx] = Some(bad_request(&e)); continue; }
        };
        let Some(channel) = query.get("channel") else {
            replies[idx] = Some(bad_request("missing 'channel' query parameter"));
            continue;
        };
        if channel.is_empty() {
            replies[idx] = Some(bad_request("empty 'channel' query parameter"));
            continue;
        }
        if payload.is_empty() {
            replies[idx] = Some(bad_request("empty body: nothing to produce"));
            continue;
        }
        let delay_ms = match api::delay_ms(query.get("delay_ms")) {
            Ok(ms) => ms,
            Err(e) => { replies[idx] = Some(bad_request(&e)); continue; }
        };
        let Ok(stream_str) = api::channel_stream(channel) else {
            replies[idx] = Some(bad_request("invalid channel name"));
            continue;
        };
        let Some(sk) = stream_key_of(shared, &stream_str) else {
            replies[idx] = Some(bad_request("invalid channel name"));
            continue;
        };
        let mkey = sk.mkey.clone();
        streams.entry(mkey.clone()).or_insert(sk);
        plans.push(ProduceItemPlan { idx, mkey, delay_ms, payload });
    }
    if plans.is_empty() {
        return encode_replies(replies);
    }

    // Acquire per-stream latches in sorted mkey order (deadlock-free).
    let mut guards = Vec::with_capacity(streams.len());
    for mkey in streams.keys() {
        guards.push(latch::lock(&shared.latch, mkey).await);
    }

    let now = expire::now_ms();
    let mut states: HashMap<Vec<u8>, StreamBatchState> = HashMap::with_capacity(streams.len());
    for (mkey, key) in streams {
        states.insert(mkey, load_stream_state(shared, key, now));
    }

    let mut batch = WriteBatch::default();
    let mut pending_ok: Vec<(usize, String)> = Vec::with_capacity(plans.len());
    for plan in &plans {
        let Some(st) = states.get_mut(&plan.mkey) else {
            replies[plan.idx] = Some(server_error("missing stream state"));
            continue;
        };
        if let Some(err) = &st.load_err {
            replies[plan.idx] = Some(server_error(err));
            continue;
        }
        let Some(id) = model::auto_id(st.has_prev.then_some(st.meta.last_id()), now) else {
            replies[plan.idx] = Some(server_error(
                "ERR The stream has exhausted the last possible ID, unable to add more items",
            ));
            continue;
        };
        let new_expire = if st.meta.idle_ms == 0 {
            0
        } else {
            match now.max(id.ms).checked_add(st.meta.idle_ms) {
                Some(deadline) => deadline,
                None => {
                    replies[plan.idx] = Some(server_error("ERR ID or idle deadline overflow"));
                    continue;
                }
            }
        };
        let fpairs: [(&[u8], &[u8]); 1] = [(b"v", plan.payload.as_slice())];
        if plan.delay_ms == 0 {
            batch.put(
                model::entry_key(&st.key.prefix, &st.key.stream, id),
                model::encode_entry(&fpairs),
            );
            st.meta.len += 1;
            st.any_non_delayed = true;
        } else {
            let Some(due) = now.checked_add(plan.delay_ms) else {
                replies[plan.idx] = Some(server_error("ERR delay deadline overflow"));
                continue;
            };
            delay::stage_row(&mut batch, &st.key.prefix, &st.key.stream, id, due, &fpairs);
        }
        st.meta.last_ms = id.ms;
        st.meta.last_seq = id.seq;
        st.has_prev = true;
        st.new_expire = new_expire;
        st.added += 1;
        pending_ok.push((plan.idx, model::format_id(id)));
    }

    for st in states.values() {
        if st.added > 0 {
            batch.put(&st.key.mkey, model::encode_meta_at(&st.meta, st.new_expire));
            expire::set_ttl_entries(
                &mut batch, &st.key.prefix, st.key.mkey.clone(), st.old_expire, st.new_expire,
            );
        }
    }

    if !pending_ok.is_empty() {
        match commit_resp_batch_elr(Arc::clone(&shared.store), batch, guards).await {
            Ok(()) => {
                let total = pending_ok.len() as u64;
                for (idx, id_str) in pending_ok {
                    replies[idx] = Some(HttpReply::text(200, &id_str));
                }
                for st in states.values() {
                    if st.added == 0 { continue; }
                    if st.was_fresh {
                        shared.lite.stats.streams_live.fetch_add(1, Ordering::Relaxed);
                        offset::remove_stream(&shared.lite.offsets, &st.key.stream);
                    }
                    if st.any_non_delayed {
                        wait::notify(&shared.wait_hub, &st.key.mkey);
                        wait::notify(&shared.wait_hub, &model::meta_key(&st.key.prefix, &st.key.parent));
                    }
                }
                lite::stat_bump(&shared.lite.stats.messages, total);
                monitor::observe_lite_message(&shared.monitor, "add", total);
            }
            Err(e) => {
                let msg = format!("ERR: xadd failed: {e}");
                for (idx, _) in pending_ok {
                    replies[idx] = Some(server_error(&msg));
                }
            }
        }
    }
    encode_replies(replies)
}
