//! Atomic single-`fdatasync` wave execution for RocksMQ `/ack_batch`
//! (`30-2`, strict `SyncMode::Full` `RPO=0`).
//!
//! Replaces up to 100 serial `XPENDING` full-PEL scans + 100 `XACK` WAL syncs
//! with O(1) `offset::load` group validation and ONE atomic ORkv `WriteBatch`
//! + `1x fdatasync`, preserving exact `api::ack` status/body/error precedence.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde_json::Value as J;

use crate::ds::{expire, latch, wait};
use crate::lite::{
    self, dlq,
    model::{self, EntryId},
    offset, pel,
};
use crate::monitor;
use crate::resp::write_group_commit::commit_resp_batch;
use crate::state::{Mode, Shared};
use crate::store::WriteBatch;

use super::api::{self, bad_request, server_error, HttpReply, MAX_GROUP_BYTES};
use super::batch::{ack_batch_serial, query_of};
use super::batch_fast::{encode_replies, stream_key_of, StreamMetaKey};

struct AckCandidate {
    idx: usize,
    mkey: Vec<u8>,
    group: Vec<u8>,
    raw_id: Vec<u8>,
}

struct AckGroupCommit {
    mkey: Vec<u8>,
    stream: Vec<u8>,
    group: Vec<u8>,
    mark: Option<offset::RollbackMark>,
    pend_hits: usize,
    acked_count: usize,
    should_notify: bool,
    item_indices: Vec<usize>,
}

/// Atomic single-`fdatasync` `/ack_batch` preserving exact `api::ack` parity.
pub(crate) async fn ack_batch_fast(shared: &Shared, items: &[J]) -> HttpReply {
    if shared.mode == Mode::Backup {
        return ack_batch_serial(shared, items).await;
    }
    if items.is_empty() {
        return HttpReply::json(200, b"[]");
    }

    let mut replies: Vec<Option<HttpReply>> = (0..items.len()).map(|_| None).collect();
    let mut cands: Vec<AckCandidate> = Vec::with_capacity(items.len());
    let mut streams: BTreeMap<Vec<u8>, StreamMetaKey> = BTreeMap::new();

    for (idx, item) in items.iter().enumerate() {
        let query = match query_of(item, &["channel", "group", "id"]) {
            Ok(q) => q,
            Err(e) => { replies[idx] = Some(bad_request(&e)); continue; }
        };
        let (Some(channel), Some(group), Some(id)) =
            (query.get("channel"), query.get("group"), query.get("id"))
        else {
            replies[idx] = Some(bad_request("missing 'channel', 'group' or 'id' query parameter"));
            continue;
        };
        if channel.is_empty() || group.is_empty() || id.is_empty() {
            replies[idx] = Some(bad_request("empty 'channel', 'group' or 'id' query parameter"));
            continue;
        }
        if group.len() > MAX_GROUP_BYTES {
            replies[idx] = Some(bad_request("group name too long"));
            continue;
        }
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
        cands.push(AckCandidate {
            idx, mkey, group: group.as_bytes().to_vec(), raw_id: id.as_bytes().to_vec(),
        });
    }
    if cands.is_empty() {
        return encode_replies(replies);
    }

    // Hold per-stream latches in sorted mkey order across the single atomic commit.
    let mut _guards = Vec::with_capacity(streams.len());
    for mkey in streams.keys() {
        _guards.push(latch::lock(&shared.latch, mkey).await);
    }

    type AckGroupMap = BTreeMap<(Vec<u8>, Vec<u8>), Vec<(usize, Vec<u8>)>>;
    let mut grouped: AckGroupMap = BTreeMap::new();
    for c in cands {
        grouped.entry((c.mkey, c.group)).or_default().push((c.idx, c.raw_id));
    }

    let now = expire::now_ms();
    let mut batch = WriteBatch::default();
    let mut any_write = false;
    let mut commits: Vec<AckGroupCommit> = Vec::with_capacity(grouped.len());

    for ((mkey, group), rows) in grouped {
        let Some(sk) = streams.get(&mkey) else {
            for (idx, _) in rows { replies[idx] = Some(server_error("missing stream state")); }
            continue;
        };
        // Exact `api::ack` precedence: missing consumer group -> 404 BEFORE invalid id -> 400.
        let Some(st0) = offset::load(
            &shared.lite.offsets, &shared.store, &sk.prefix, &sk.stream, &group,
        ).ok().flatten() else {
            for (idx, _) in rows {
                replies[idx] = Some(HttpReply::text(404, "no such consumer group"));
            }
            continue;
        };

        let mut item_indices = Vec::with_capacity(rows.len());
        let mut unique_ids: Vec<EntryId> = Vec::with_capacity(rows.len());
        let mut seen_ids: HashSet<EntryId> = HashSet::with_capacity(rows.len());
        for (idx, raw_id) in rows {
            match model::parse_id(&raw_id) {
                Some(id) => {
                    item_indices.push(idx);
                    if seen_ids.insert(id) { unique_ids.push(id); }
                }
                None => replies[idx] = Some(bad_request("invalid message id")),
            }
        }
        if unique_ids.is_empty() { continue; }

        let mark = offset::mark(&shared.lite.offsets, &sk.stream, &group);
        let old_committed = st0.committed;
        let pend_hits: Vec<(EntryId, Vec<u8>)> = unique_ids
            .iter()
            .filter_map(|id| {
                pel::get_pend(&shared.store, &sk.prefix, &sk.stream, &group, *id)
                    .ok().flatten().map(|st| (*id, st.consumer))
            })
            .collect();
        let max_acked = unique_ids.iter().max().copied().unwrap_or(old_committed);
        let head_after = if max_acked > old_committed {
            pel::head_after_ack(
                &shared.store, &sk.prefix, &sk.stream, &group, old_committed, &seen_ids, max_acked,
            ).ok().flatten()
        } else {
            None
        };
        let n = offset::ack(&shared.lite.offsets, &sk.stream, &group, &unique_ids, head_after)
            .unwrap_or(0);
        let post_st = offset::load(
            &shared.lite.offsets, &shared.store, &sk.prefix, &sk.stream, &group,
        ).ok().flatten();
        let advanced = post_st.as_ref().is_some_and(|st| st.committed > old_committed);
        if advanced || !pend_hits.is_empty() {
            if let Some(st) = post_st {
                if advanced {
                    batch.put(
                        model::group_key(&sk.prefix, &sk.stream, &group),
                        model::encode_group(&dlq::payload_of(&st)),
                    );
                }
                let mut owners: Vec<&Vec<u8>> = Vec::new();
                for (id, owner) in &pend_hits {
                    batch.delete(pel::pend_key(&sk.prefix, &sk.stream, &group, *id));
                    if !owners.contains(&owner) { owners.push(owner); }
                }
                for owner in owners {
                    pel::touch_seen(shared, &mut batch, &sk.prefix, &sk.stream, &group, owner, now);
                }
                any_write = true;
            }
        }
        commits.push(AckGroupCommit {
            mkey, stream: sk.stream.clone(), group, mark,
            pend_hits: pend_hits.len(), acked_count: n,
            should_notify: advanced || !pend_hits.is_empty(), item_indices,
        });
    }

    if any_write {
        if let Err(e) = commit_resp_batch(Arc::clone(&shared.store), batch).await {
            let msg = format!("ERR: xack failed: {e}");
            for c in commits {
                offset::restore(&shared.lite.offsets, &c.stream, &c.group, c.mark);
                for idx in c.item_indices { replies[idx] = Some(server_error(&msg)); }
            }
            return encode_replies(replies);
        }
    }

    let mut total_acked = 0u64;
    for c in commits {
        if c.pend_hits > 0 {
            offset::bump_pending(&shared.lite.offsets, &c.stream, &c.group, -(c.pend_hits as i64));
        }
        if c.should_notify {
            wait::notify(&shared.wait_hub, &c.mkey);
        }
        total_acked = total_acked.saturating_add(c.acked_count as u64);
        for idx in c.item_indices { replies[idx] = Some(HttpReply::text(200, "ok")); }
    }
    if total_acked > 0 {
        lite::stat_bump(&shared.lite.stats.acks, total_acked);
        monitor::observe_lite_message(&shared.monitor, "ack", total_acked);
    }
    encode_replies(replies)
}
