//! Coalesced RESP pipeline write runs for structured data types (`19-3`):
//! `ZADD`/`ZREM`, `LPUSH`/`RPUSH`/`LPOP`/`RPOP`, `XADD`, and `PFADD` flushed
//! via 2-stage Aether ELR (`commit_resp_batch_elr`, strict `fdatasync RPO=0`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

#[path = "pipeline_batch_stream_hll.rs"]
mod stream_hll;
pub(super) use self::stream_hll::{eligible_pfadd_run_len, eligible_xadd_run_len, exec_pfadd_run, exec_xadd_run};

use crate::command::{hash_cmd::WRONGTYPE, keys_core, list_cmd, zset_util};
use crate::ds::{expire, latch, list_ds, wait, zset_ds};
use crate::resp::codec::{append_bulk, append_error, append_int, append_null};
use crate::resp::typed_key_filter;
use crate::resp::write_group_commit::commit_resp_batch_elr;
use crate::state::{self, Shared};
use crate::store::{self, WriteBatch};
use crate::tx::session::ConnState;

use super::MAX_WRITE_RUN;

fn is_plain_zadd(args: &[Vec<u8>]) -> bool {
    if args.len() < 4 || !args.len().is_multiple_of(2) || !args[0].eq_ignore_ascii_case(b"zadd") {
        return false;
    }
    args[2..].as_chunks::<2>().0.iter().all(|p| zset_util::parse_score(&p[0]).is_some())
}

fn is_plain_zrem(args: &[Vec<u8>]) -> bool {
    args.len() >= 3 && args[0].eq_ignore_ascii_case(b"zrem")
}

pub(super) fn eligible_zset_run_len(shared: &Shared, cmds: &[Vec<Vec<u8>>]) -> usize {
    if !shared.conf.keyspace_layout.is_ordered_native() {
        return 0;
    }
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && (is_plain_zadd(&cmds[n]) || is_plain_zrem(&cmds[n])) {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

enum ZSetState<'a> {
    Live {
        expire_ms: u64,
        count: u64,
        dirty: bool,
        scores: HashMap<&'a [u8], Option<f64>>,
        orig_scores: HashMap<&'a [u8], Option<f64>>,
    },
    WrongType,
}

pub(super) async fn exec_zset_run(
    shared: &Shared,
    run: &[Vec<Vec<u8>>],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    let start = std::time::Instant::now();
    let now = expire::now_ms();
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;

    let mut lkeys: BTreeMap<Vec<u8>, &[u8]> = BTreeMap::new();
    let mut members: Vec<(&[u8], &[u8])> = Vec::new();
    let mut seen_m: HashSet<(&[u8], &[u8])> = HashSet::new();
    for cmd in run {
        let k = cmd[1].as_slice();
        lkeys.entry(keys_core::latch_key(prefix, k)).or_insert(k);
        if cmd[0].eq_ignore_ascii_case(b"zadd") {
            for p in cmd[2..].as_chunks::<2>().0 {
                if seen_m.insert((k, p[1].as_slice())) {
                    members.push((k, p[1].as_slice()));
                }
            }
        } else {
            for m in &cmd[2..] {
                if seen_m.insert((k, m.as_slice())) {
                    members.push((k, m.as_slice()));
                }
            }
        }
    }
    let mut guards = Vec::with_capacity(lkeys.len());
    for lk in lkeys.keys() {
        guards.push(latch::lock(&shared.latch, lk).await);
    }

    let mut states: HashMap<&[u8], ZSetState<'_>> = HashMap::with_capacity(lkeys.len());
    let mut stale_cache_keys: Vec<&[u8]> = Vec::new();
    for &key in lkeys.values() {
        match zset_util::zset_state_published(&shared.store, prefix, key, now) {
            zset_util::ZSetState::ZSet { expire_ms, count } => {
                states.insert(key, ZSetState::Live {
                    expire_ms,
                    count,
                    dirty: false,
                    scores: HashMap::new(),
                    orig_scores: HashMap::new(),
                });
            }
            zset_util::ZSetState::Missing => {
                if typed_key_filter::might_be_typed(&shared.store, prefix, key) {
                    stale_cache_keys.push(key);
                }
                states.insert(key, ZSetState::Live {
                    expire_ms: 0,
                    count: 0,
                    dirty: false,
                    scores: HashMap::new(),
                    orig_scores: HashMap::new(),
                });
            }
            zset_util::ZSetState::WrongType => {
                states.insert(key, ZSetState::WrongType);
            }
        }
    }
    let mut mkeys = Vec::with_capacity(members.len());
    for &(k, m) in &members {
        mkeys.push(zset_ds::member_key(prefix, k, m));
    }
    let Ok(raws) = store::multi_get_physical_published_bytes(&shared.store, &mkeys) else {
        drop(guards);
        for _ in run { append_error(out, "ERR: zset pipeline failed"); }
        return;
    };
    for (&(k, m), raw) in members.iter().zip(raws) {
        if let Some(ZSetState::Live { scores, orig_scores, .. }) = states.get_mut(k) {
            let sc = raw
                .filter(|b| b.len() == 8)
                .map(|b| zset_ds::sortable_score(u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])));
            scores.insert(m, sc);
            orig_scores.insert(m, sc);
        }
    }

    let mut replies: Vec<Result<i64, &'static str>> = Vec::with_capacity(run.len());
    let mut notify_keys: Vec<(&[u8], usize)> = Vec::new();
    for cmd in run {
        let k = cmd[1].as_slice();
        let Some(st) = states.get_mut(k) else { replies.push(Err("ERR: zset failed")); continue; };
        let ZSetState::Live { count, dirty, scores, .. } = st else {
            replies.push(Err(WRONGTYPE));
            continue;
        };
        if cmd[0].eq_ignore_ascii_case(b"zadd") {
            let mut added = 0i64;
            for p in cmd[2..].as_chunks::<2>().0 {
                let Some(sc) = zset_util::parse_score(&p[0]) else { continue; };
                let mem = p[1].as_slice();
                let prev = scores.get(mem).copied().flatten();
                if prev == Some(sc) { continue; }
                if prev.is_none() {
                    added += 1;
                    *count += 1;
                }
                scores.insert(mem, Some(sc));
                *dirty = true;
            }
            if added > 0 { notify_keys.push((k, added as usize)); }
            replies.push(Ok(added));
        } else {
            let mut removed = 0i64;
            for m in &cmd[2..] {
                let mem = m.as_slice();
                if scores.get(mem).copied().flatten().is_some() {
                    scores.insert(mem, None);
                    *count = count.saturating_sub(1);
                    removed += 1;
                    *dirty = true;
                }
            }
            replies.push(Ok(removed));
        }
    }

    let mut batch = WriteBatch::with_capacity(members.len() * 3 + lkeys.len());
    for (k, st) in &states {
        let ZSetState::Live { expire_ms, count, dirty: true, scores, orig_scores } = st else { continue; };
        for (&m, &new_sc) in scores {
            let orig = orig_scores.get(m).copied().flatten();
            if orig == new_sc { continue; }
            if let Some(old_s) = orig {
                zset_ds::del_scored(&mut batch, prefix, k, old_s, m);
            }
            match new_sc {
                Some(ns) => {
                    zset_ds::put_member(&mut batch, prefix, k, m, ns);
                    zset_ds::put_scored(&mut batch, prefix, k, ns, m);
                }
                None => zset_ds::del_member(&mut batch, prefix, k, m),
            }
        }
        if *count == 0 {
            zset_ds::delete_family(&mut batch, prefix, k, *expire_ms);
        } else {
            zset_ds::write_meta(&mut batch, prefix, k, &zset_ds::ZSetMeta { expire_ms: *expire_ms, count: *count });
        }
    }

    let wrote = !batch.is_empty();
    let res = if !wrote {
        drop(guards);
        Ok(())
    } else {
        commit_resp_batch_elr(Arc::clone(&shared.store), batch, guards).await
    };
    if res.is_ok() {
        if wrote { conn.watches.clear(); }
        for sk in stale_cache_keys {
            crate::search::hot_cache::invalidate(&shared.store, prefix, sk);
        }
        for (k, n) in notify_keys {
            wait::notify_n(&shared.wait_hub, &zset_ds::meta_key(prefix, k), n);
        }
        for r in replies {
            match r { Ok(n) => append_int(out, n), Err(e) => append_error(out, e) }
        }
    } else {
        for _ in run { append_error(out, "ERR: zset pipeline failed"); }
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0 / run.len() as f64;
    crate::monitor::observe_latency_batch(&shared.monitor, state::mode_label(shared.mode), "zadd", false, ms, run.len());
}

fn is_plain_list_cmd(args: &[Vec<u8>]) -> bool {
    if args.len() >= 3 && (args[0].eq_ignore_ascii_case(b"lpush") || args[0].eq_ignore_ascii_case(b"rpush")) {
        return true;
    }
    args.len() == 2 && (args[0].eq_ignore_ascii_case(b"lpop") || args[0].eq_ignore_ascii_case(b"rpop"))
}

pub(super) fn eligible_list_run_len(shared: &Shared, cmds: &[Vec<Vec<u8>>]) -> usize {
    if !shared.conf.keyspace_layout.is_ordered_native() {
        return 0;
    }
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && is_plain_list_cmd(&cmds[n]) {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

enum ListReply { Int(i64), Bulk(Option<Vec<u8>>), Err(&'static str) }

pub(super) async fn exec_list_run(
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

    let mut metas: HashMap<&[u8], Option<(list_ds::ListMeta, bool)>> = HashMap::with_capacity(lkeys.len());
    let mut stale_cache_keys: Vec<&[u8]> = Vec::new();
    for &k in lkeys.values() {
        match list_cmd::list_state_published(&shared.store, prefix, k, now) {
            list_cmd::ListState::List { meta, .. } => { metas.insert(k, Some((meta, false))); }
            list_cmd::ListState::Missing => {
                if typed_key_filter::might_be_typed(&shared.store, prefix, k) {
                    stale_cache_keys.push(k);
                }
                metas.insert(k, Some((list_ds::ListMeta { expire_ms: 0, l_count: 0, l_next: 0, r_count: 0, r_next: 0 }, false)));
            }
            list_cmd::ListState::WrongType => { metas.insert(k, None); }
        }
    }

    let mut staged_l: HashMap<(&[u8], u64), Vec<u8>> = HashMap::new();
    let mut staged_r: HashMap<(&[u8], u64), Vec<u8>> = HashMap::new();
    let mut batch = WriteBatch::with_capacity(run.len() * 2 + lkeys.len());
    let mut replies = Vec::with_capacity(run.len());
    let mut notifies: Vec<(&[u8], usize)> = Vec::new();

    for cmd in run {
        let k = cmd[1].as_slice();
        let Some(Some((meta, dirty))) = metas.get_mut(k) else {
            replies.push(ListReply::Err(WRONGTYPE));
            continue;
        };
        let is_lpush = cmd[0].eq_ignore_ascii_case(b"lpush");
        let is_rpush = cmd[0].eq_ignore_ascii_case(b"rpush");
        if is_lpush || is_rpush {
            for (i, elem) in cmd[2..].iter().enumerate() {
                if is_lpush {
                    let idx = meta.l_next + i as u64;
                    list_ds::put_l(&mut batch, prefix, k, idx, elem);
                    staged_l.insert((k, idx), elem.clone());
                } else {
                    let idx = meta.r_next + i as u64;
                    list_ds::put_r(&mut batch, prefix, k, idx, elem);
                    staged_r.insert((k, idx), elem.clone());
                }
            }
            let n = (cmd.len() - 2) as u64;
            if is_lpush { meta.l_next += n; meta.l_count += n; } else { meta.r_next += n; meta.r_count += n; }
            *dirty = true;
            notifies.push((k, n as usize));
            replies.push(ListReply::Int(meta.len() as i64));
        } else {
            if meta.is_empty() {
                replies.push(ListReply::Bulk(None));
                continue;
            }
            let left_pop = cmd[0].eq_ignore_ascii_case(b"lpop");
            let (from_l, idx) = if left_pop { list_ds::pop_left_target(meta) } else { list_ds::pop_right_target(meta) };
            let val = if from_l {
                if let Some(v) = staged_l.remove(&(k, idx)) { Some(v) } else { list_ds::get_l_published(&shared.store, prefix, k, idx).ok().flatten() }
            } else if let Some(v) = staged_r.remove(&(k, idx)) {
                Some(v)
            } else {
                list_ds::get_r_published(&shared.store, prefix, k, idx).ok().flatten()
            };
            if from_l {
                list_ds::del_l(&mut batch, prefix, k, idx);
                meta.l_count -= 1;
                if left_pop { meta.l_next -= 1; }
            } else {
                list_ds::del_r(&mut batch, prefix, k, idx);
                meta.r_count -= 1;
                if !left_pop { meta.r_next -= 1; }
            }
            *dirty = true;
            replies.push(ListReply::Bulk(val));
        }
    }
    for (k, entry) in &metas {
        if let Some((meta, true)) = entry {
            if meta.is_empty() {
                list_ds::delete_family(&mut batch, prefix, k, meta.expire_ms);
            } else {
                let root = list_ds::meta_key(prefix, k);
                expire::set_ttl_entries(&mut batch, prefix, root, meta.expire_ms, meta.expire_ms);
                list_ds::write_meta(&mut batch, prefix, k, meta);
            }
        }
    }

    let wrote = !batch.is_empty();
    let res = if !wrote { drop(guards); Ok(()) } else { commit_resp_batch_elr(Arc::clone(&shared.store), batch, guards).await };
    if res.is_ok() {
        if wrote { conn.watches.clear(); }
        for sk in stale_cache_keys {
            crate::search::hot_cache::invalidate(&shared.store, prefix, sk);
        }
        for (k, n) in notifies { wait::notify_n(&shared.wait_hub, &list_ds::meta_key(prefix, k), n); }
        for r in replies {
            match r {
                ListReply::Int(n) => append_int(out, n),
                ListReply::Bulk(Some(v)) => append_bulk(out, &v),
                ListReply::Bulk(None) => append_null(out),
                ListReply::Err(e) => append_error(out, e),
            }
        }
    } else {
        for _ in run { append_error(out, "ERR: list pipeline failed"); }
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0 / run.len() as f64;
    crate::monitor::observe_latency_batch(&shared.monitor, state::mode_label(shared.mode), "lpush", false, ms, run.len());
}

