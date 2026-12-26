//! Coalesced RESP pipeline write runs for Streams (`XADD`) and HyperLogLog (`PFADD`) (`19-3`).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::command::{hash_cmd::WRONGTYPE, hll, keys_core};
use crate::ds::{expire, latch, wait};
use crate::lite::{self, model, offset, select, TopicName};
use crate::resp::codec::{append_array, append_bulk, append_error, append_int};
use crate::resp::typed_key_filter;
use crate::resp::write_group_commit::commit_resp_batch_elr;
use crate::state::{self, Shared};
use crate::store::WriteBatch;
use crate::tx::session::ConnState;

use super::super::MAX_WRITE_RUN;

fn is_plain_xadd(args: &[Vec<u8>]) -> bool {
    args.len() >= 5
        && args.len() % 2 == 1
        && args[0].eq_ignore_ascii_case(b"xadd")
        && args[2] == b"*"
}

pub(crate) fn eligible_xadd_run_len(shared: &Shared, cmds: &[Vec<Vec<u8>>]) -> usize {
    if !shared.conf.keyspace_layout.is_ordered_native() {
        return 0;
    }
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && is_plain_xadd(&cmds[n]) {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

pub(crate) async fn exec_xadd_run(
    shared: &Shared,
    run: &[Vec<Vec<u8>>],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    let start = std::time::Instant::now();
    let now = expire::now_ms();
    let layout = shared.conf.keyspace_layout;

    // Resolve each command's `(parent, stream, prefix, auto)` upfront.
    type XaddTarget = (Vec<u8>, Vec<u8>, Vec<u8>, bool);
    type XaddReply = (Vec<u8>, model::EntryId, bool);
    let mut targets: Vec<Result<XaddTarget, String>> = Vec::with_capacity(run.len());
    let mut lkeys: BTreeMap<Vec<u8>, (Vec<u8>, Vec<u8>)> = BTreeMap::new();
    for cmd in run {
        match lite::parse_topic_name(&cmd[1]) {
            Err(e) => targets.push(Err(e)),
            Ok(TopicName::Stream(p, c)) => {
                let prefix = model::parent_prefix_for(layout, &p);
                let mut stream = p.clone();
                stream.push(b'/');
                stream.extend_from_slice(&c);
                lkeys.entry(model::meta_key(&prefix, &stream)).or_insert((prefix.clone(), stream.clone()));
                targets.push(Ok((p, stream, prefix, false)));
            }
            Ok(TopicName::Parent(p)) => {
                let prefix = model::parent_prefix_for(layout, &p);
                let kids = match select::discover_children(&shared.store, &prefix, &p, 64) {
                    Ok(k) => k,
                    Err(e) => { targets.push(Err(format!("ERR: xadd failed: {e}"))); continue; }
                };
                let c = select::pick_round_robin(&shared.lite.picks, &p, &kids);
                let mut stream = p.clone();
                stream.push(b'/');
                stream.extend_from_slice(&c);
                lkeys.entry(model::meta_key(&prefix, &stream)).or_insert((prefix.clone(), stream.clone()));
                targets.push(Ok((p, stream, prefix, true)));
            }
        }
    }
    let mut guards = Vec::with_capacity(lkeys.len());
    for mk in lkeys.keys() {
        guards.push(latch::lock(&shared.latch, mk).await);
    }

    type XaddMetaSlot = Option<(model::MetaPayload, bool, u64, bool)>;
    let mut metas: HashMap<Vec<u8>, XaddMetaSlot> = HashMap::with_capacity(lkeys.len());
    let mut stale_cache_keys: Vec<(&[u8], &[u8])> = Vec::new();
    for (mk, (prefix, stream)) in &lkeys {
        // Cross-type guard (`20-1`): never write a Stream alongside a live String/Hash/List/ZSet/etc.
        let conflict = match keys_core::resolve_published(&shared.store, prefix, stream, now) {
            keys_core::KeyState::Missing => false,
            keys_core::KeyState::Enveloped { kind, .. } if kind == crate::ds::codec::KIND_STREAM_META => false,
            _ => true,
        };
        if conflict {
            metas.insert(mk.clone(), None);
            continue;
        }
        let old_exp = model::current_expire(&shared.store, prefix, stream);
        let (m, fresh) = match model::read_meta_published(&shared.store, prefix, stream, Some(shared.lite.as_ref())) {
            Ok(model::MetaRead::Live(m)) => (m, false),
            Ok(model::MetaRead::Missing) | Ok(model::MetaRead::Purged) => {
                if typed_key_filter::might_be_typed(&shared.store, prefix, stream) {
                    stale_cache_keys.push((prefix.as_slice(), stream.as_slice()));
                }
                (model::MetaPayload { created_ms: now, ..Default::default() }, true)
            }
            Err(_) => continue,
        };
        metas.insert(mk.clone(), Some((m, fresh, old_exp, false)));
    }

    let mut batch = WriteBatch::with_capacity(run.len() + lkeys.len() * 2);
    let mut replies: Vec<Result<XaddReply, String>> = Vec::with_capacity(run.len());
    let mut fresh_streams: Vec<Vec<u8>> = Vec::new();
    let mut wake_keys: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut added_total = 0u64;

    for (cmd, tgt) in run.iter().zip(targets) {
        let (parent, stream, prefix, auto) = match tgt {
            Ok(v) => v,
            Err(e) => { replies.push(Err(e)); continue; }
        };
        let mk = model::meta_key(&prefix, &stream);
        let Some(slot) = metas.get_mut(&mk) else {
            replies.push(Err("ERR: xadd failed".into()));
            continue;
        };
        let Some((meta, fresh, _, dirty)) = slot.as_mut() else {
            replies.push(Err(WRONGTYPE.into()));
            continue;
        };
        let Some(id) = model::auto_id((!*fresh).then_some(meta.last_id()), now) else {
            replies.push(Err("ERR The stream has exhausted the last possible ID, unable to add more items".into()));
            continue;
        };
        if *fresh {
            *fresh = false;
            fresh_streams.push(stream.clone());
        }
        meta.last_ms = id.ms;
        meta.last_seq = id.seq;
        meta.len = meta.len.saturating_add(1);
        *dirty = true;
        let fpairs: Vec<(&[u8], &[u8])> = cmd[3..].as_chunks::<2>().0.iter().map(|c| (c[0].as_slice(), c[1].as_slice())).collect();
        batch.put(model::entry_key(&prefix, &stream, id), model::encode_entry(&fpairs));
        wake_keys.push((mk, model::meta_key(&prefix, &parent)));
        added_total += 1;
        replies.push(Ok((stream, id, auto)));
    }
    for (mk, slot) in &metas {
        let Some((meta, _, old_exp, dirty)) = slot.as_ref() else { continue; };
        if !*dirty { continue; }
        let (prefix, _) = &lkeys[mk];
        let new_exp = if meta.idle_ms == 0 { 0 } else { now.max(meta.last_ms).saturating_add(meta.idle_ms) };
        batch.put(mk, model::encode_meta_at(meta, new_exp));
        expire::set_ttl_entries(&mut batch, prefix, mk.clone(), *old_exp, new_exp);
    }

    let wrote = !batch.is_empty();
    let res = if !wrote { drop(guards); Ok(()) } else { commit_resp_batch_elr(Arc::clone(&shared.store), batch, guards).await };
    if res.is_ok() {
        if wrote { conn.watches.clear(); }
        for (pfx, sk) in &stale_cache_keys {
            crate::search::hot_cache::invalidate(&shared.store, pfx, sk);
        }
        for s in &fresh_streams {
            shared.lite.stats.streams_live.fetch_add(1, Ordering::Relaxed);
            offset::remove_stream(&shared.lite.offsets, s);
        }
        if added_total > 0 {
            lite::stat_bump(&shared.lite.stats.messages, added_total);
            crate::monitor::observe_lite_message(&shared.monitor, "add", added_total);
        }
        for (mk, pk) in &wake_keys {
            wait::notify(&shared.wait_hub, mk);
            wait::notify(&shared.wait_hub, pk);
        }
        for r in replies {
            match r {
                Ok((stream, id, auto)) => {
                    let s = model::format_id(id);
                    if auto {
                        append_array(out, 2);
                        append_bulk(out, &stream);
                        append_bulk(out, s.as_bytes());
                    } else {
                        append_bulk(out, s.as_bytes());
                    }
                }
                Err(e) => append_error(out, &e),
            }
        }
    } else {
        for _ in run { append_error(out, "ERR: xadd failed"); }
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0 / run.len() as f64;
    crate::monitor::observe_latency_batch(&shared.monitor, state::mode_label(shared.mode), "xadd", false, ms, run.len());
}

pub(crate) fn eligible_pfadd_run_len(shared: &Shared, cmds: &[Vec<Vec<u8>>]) -> usize {
    if !shared.conf.keyspace_layout.is_ordered_native() {
        return 0;
    }
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && cmds[n].len() >= 2 && cmds[n][0].eq_ignore_ascii_case(b"pfadd") {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

pub(crate) async fn exec_pfadd_run(
    shared: &Shared,
    run: &[Vec<Vec<u8>>],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    let start = std::time::Instant::now();
    let now = expire::now_ms();
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;

    let mut lkeys: BTreeMap<Vec<u8>, &[u8]> = BTreeMap::new();
    for cmd in run {
        let k = cmd[1].as_slice();
        lkeys.entry(keys_core::latch_key(prefix, k)).or_insert(k);
    }
    let mut guards = Vec::with_capacity(lkeys.len());
    for lk in lkeys.keys() {
        guards.push(latch::lock(&shared.latch, lk).await);
    }

    enum HllSt { Live { buf: Vec<u8>, expire_ms: u64, created: bool, dirty: bool }, WrongType, Corrupt }
    let mut states: HashMap<&[u8], HllSt> = HashMap::with_capacity(lkeys.len());
    let mut stale_cache_keys: Vec<&[u8]> = Vec::new();
    for &k in lkeys.values() {
        match hll::read_hll_in(&shared.store, prefix, k, now) {
            hll::HllRead::Present { expire_ms, data } => {
                states.insert(k, HllSt::Live { buf: data, expire_ms, created: false, dirty: false });
            }
            hll::HllRead::Missing => {
                if typed_key_filter::might_be_typed(&shared.store, prefix, k) {
                    stale_cache_keys.push(k);
                }
                states.insert(k, HllSt::Live { buf: hll::new_hll_buf(), expire_ms: 0, created: true, dirty: false });
            }
            hll::HllRead::WrongType => { states.insert(k, HllSt::WrongType); }
            hll::HllRead::Corrupt => { states.insert(k, HllSt::Corrupt); }
        }
    }

    let mut replies: Vec<Result<i64, &'static str>> = Vec::with_capacity(run.len());
    for cmd in run {
        let k = cmd[1].as_slice();
        match states.get_mut(k) {
            Some(HllSt::WrongType) => replies.push(Err(WRONGTYPE)),
            Some(HllSt::Corrupt) | None => replies.push(Err("WRONGTYPE Key is not a valid HyperLogLog string value.")),
            Some(HllSt::Live { buf, created, dirty, .. }) => {
                let mut ch = *created;
                *created = false;
                for elem in &cmd[2..] {
                    if hll::add_elem(buf, elem) { ch = true; }
                }
                if ch { *dirty = true; }
                replies.push(Ok(i64::from(ch)));
            }
        }
    }
    let mut batch = WriteBatch::with_capacity(lkeys.len());
    for (k, st) in &states {
        if let HllSt::Live { buf, expire_ms, dirty: true, .. } = st {
            hll::stage_hll_batch(&mut batch, prefix, k, *expire_ms, buf);
        }
    }
    let wrote = !batch.is_empty();
    let res = if !wrote { drop(guards); Ok(()) } else { commit_resp_batch_elr(Arc::clone(&shared.store), batch, guards).await };
    if res.is_ok() {
        if wrote { conn.watches.clear(); }
        for sk in stale_cache_keys {
            crate::search::hot_cache::invalidate(&shared.store, prefix, sk);
        }
        for r in replies {
            match r { Ok(n) => append_int(out, n), Err(e) => append_error(out, e) }
        }
    } else {
        for _ in run { append_error(out, "ERR: pfadd failed"); }
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0 / run.len() as f64;
    crate::monitor::observe_latency_batch(&shared.monitor, state::mode_label(shared.mode), "pfadd", false, ms, run.len());
}
