//! Coalesced RESP pipeline write batchers for `INCR`/`DECR`/`INCRBY`/`DECRBY` and `HSET` (`15-2`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::command::{hash_cmd, keys_core, string};
use crate::ds::{codec, expire, hash_ds, latch};
use crate::resp::codec::{append_error, append_int};
use crate::resp::write_group_commit::commit_resp_batch_elr;
use crate::state::{self, Shared};
use crate::store::{self, WriteBatch};
use crate::tx::session::ConnState;

use super::{build_meta_probe_keys, MAX_WRITE_RUN};

const NOT_INT: &str = "ERR value is not an integer or out of range";
const OVERFLOW: &str = "ERR increment or decrement would overflow";

// ---------------------------------------------------------------------------
// 3. Coalesced INCR / DECR / INCRBY / DECRBY run
// ---------------------------------------------------------------------------

struct ParsedIncr<'a> {
    key: &'a [u8],
    delta: i64,
}

fn try_parse_incr<'a>(args: &'a [Vec<u8>]) -> Option<ParsedIncr<'a>> {
    if args.len() == 2 {
        if args[0].eq_ignore_ascii_case(b"incr") {
            return Some(ParsedIncr { key: &args[1], delta: 1 });
        }
        if args[0].eq_ignore_ascii_case(b"decr") {
            return Some(ParsedIncr { key: &args[1], delta: -1 });
        }
        return None;
    }
    if args.len() == 3 {
        if args[0].eq_ignore_ascii_case(b"incrby") {
            return Some(ParsedIncr { key: &args[1], delta: hash_cmd::parse_i64(&args[2])? });
        }
        if args[0].eq_ignore_ascii_case(b"decrby") {
            let delta = hash_cmd::parse_i64(&args[2])?.checked_neg()?;
            return Some(ParsedIncr { key: &args[1], delta });
        }
    }
    None
}

pub(super) fn eligible_incr_run_len(cmds: &[Vec<Vec<u8>>]) -> usize {
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && try_parse_incr(&cmds[n]).is_some() {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

enum IncrKeyState {
    Int { val: i64, expire_ms: u64, dirty: bool, purge_expired: Option<(u8, u64)> },
    NotInt,
    WrongType,
}

pub(super) async fn exec_incr_run(
    shared: &Shared,
    run: &[Vec<Vec<u8>>],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    let start = std::time::Instant::now();
    let now = expire::now_ms();
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;

    let mut parsed = Vec::with_capacity(run.len());
    for cmd in run {
        if let Some(p) = try_parse_incr(cmd) {
            parsed.push(p);
        }
    }
    let mut unique_lkeys: BTreeMap<Vec<u8>, &[u8]> = BTreeMap::new();
    for p in &parsed {
        unique_lkeys
            .entry(keys_core::latch_key(prefix, p.key))
            .or_insert(p.key);
    }
    let mut guards = Vec::with_capacity(unique_lkeys.len());
    for lk in unique_lkeys.keys() {
        guards.push(latch::lock(&shared.latch, lk).await);
    }

    let any_typed = unique_lkeys
        .values()
        .any(|key| crate::resp::typed_key_filter::might_be_typed(&shared.store, prefix, key));
    let mut states: HashMap<&[u8], IncrKeyState> = HashMap::with_capacity(unique_lkeys.len());
    if !any_typed {
        let probe_keys: Vec<Vec<u8>> = unique_lkeys
            .values()
            .map(|key| codec::string_key(prefix, key))
            .collect();
        let Ok(existing) = store::multi_get_physical_published_bytes(&shared.store, &probe_keys) else {
            drop(guards);
            for _ in &parsed {
                append_error(out, "ERR: incr failed");
            }
            return;
        };
        for ((_, key), opt_raw) in unique_lkeys.iter().zip(existing) {
            let st = match opt_raw {
                Some(raw) => match hash_cmd::parse_i64(&raw) {
                    Some(n) => IncrKeyState::Int { val: n, expire_ms: 0, dirty: false, purge_expired: None },
                    None => IncrKeyState::NotInt,
                },
                None => IncrKeyState::Int { val: 0, expire_ms: 0, dirty: false, purge_expired: None },
            };
            states.insert(*key, st);
        }
    } else {
        let meta_kinds = codec::meta_kinds();
        let stride = 1 + meta_kinds.len();
        let probe_keys = build_meta_probe_keys(prefix, &unique_lkeys, 0);
        let Ok(existing) = store::multi_get_physical_published_bytes(&shared.store, &probe_keys) else {
            drop(guards);
            for _ in &parsed {
                append_error(out, "ERR: incr failed");
            }
            return;
        };
        for ((_, key), slot_slice) in unique_lkeys.iter().zip(existing.chunks_exact(stride)) {
            let mut resolved = None;
            for (&kind, opt_val) in meta_kinds.iter().zip(&slot_slice[1..]) {
                if let Some(val) = opt_val {
                    let (expire_ms, payload) = codec::decode_envelope(val);
                    if expire::is_expired(expire_ms, now) {
                        resolved = Some(IncrKeyState::Int { val: 0, expire_ms: 0, dirty: false, purge_expired: Some((kind, expire_ms)) });
                    } else if kind == codec::KIND_STRING_TTL {
                        resolved = Some(match hash_cmd::parse_i64(payload) {
                            Some(n) => IncrKeyState::Int { val: n, expire_ms, dirty: false, purge_expired: None },
                            None => IncrKeyState::NotInt,
                        });
                    } else {
                        resolved = Some(IncrKeyState::WrongType);
                    }
                    break;
                }
            }
            let st = match resolved {
                Some(s) => s,
                None => match &slot_slice[0] {
                    Some(raw) => match hash_cmd::parse_i64(raw) {
                        Some(n) => IncrKeyState::Int { val: n, expire_ms: 0, dirty: false, purge_expired: None },
                        None => IncrKeyState::NotInt,
                    },
                    None => IncrKeyState::Int { val: 0, expire_ms: 0, dirty: false, purge_expired: None },
                },
            };
            states.insert(*key, st);
        }
    }

    let mut replies: Vec<Result<i64, &'static str>> = Vec::with_capacity(parsed.len());
    for p in &parsed {
        let Some(st) = states.get_mut(p.key) else {
            replies.push(Err(hash_cmd::WRONGTYPE));
            continue;
        };
        match st {
            IncrKeyState::WrongType => replies.push(Err(hash_cmd::WRONGTYPE)),
            IncrKeyState::NotInt => replies.push(Err(NOT_INT)),
            IncrKeyState::Int { val, dirty, .. } => match val.checked_add(p.delta) {
                Some(next) => {
                    *val = next;
                    *dirty = true;
                    replies.push(Ok(next));
                }
                None => replies.push(Err(OVERFLOW)),
            },
        }
    }

    let mut batch = WriteBatch::with_capacity(states.len() * 2);
    let mut stream_reaps: Vec<Vec<u8>> = Vec::new();
    let mut search_invs: Vec<Vec<u8>> = Vec::new();
    for (key, st) in &states {
        if let IncrKeyState::Int {
            val,
            expire_ms,
            dirty: true,
            purge_expired,
        } = st
        {
            if let Some((kind, old_exp)) = *purge_expired {
                let fam = codec::family_of(kind).unwrap_or(codec::STRING_FAMILY);
                expire::family_delete_entries(&mut batch, Some(&shared.store), prefix, fam, key, old_exp);
                if fam == codec::STREAM_FAMILY {
                    stream_reaps.push(key.to_vec());
                }
                if fam == codec::SEARCH_FAMILY {
                    search_invs.push(key.to_vec());
                }
            }
            let txt = val.to_string();
            string::write_string_record(&mut batch, prefix, key, txt.as_bytes(), *expire_ms);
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
        for sk in &stream_reaps {
            shared.lite.stream_reaped(prefix, sk);
        }
        for sk in &search_invs {
            crate::search::hot_cache::invalidate(&shared.store, prefix, sk);
        }
        if wrote {
            conn.watches.clear();
        }
    }

    let per_cmd_ms = start.elapsed().as_secs_f64() * 1000.0 / parsed.len() as f64;
    let mode = state::mode_label(shared.mode);
    match res {
        Ok(()) => {
            for r in replies {
                match r {
                    Ok(v) => append_int(out, v),
                    Err(e) => append_error(out, e),
                }
            }
        }
        Err(_) => {
            for _ in 0..parsed.len() {
                append_error(out, "ERR: incr failed");
            }
        }
    }
    crate::monitor::observe_latency_batch(&shared.monitor, mode, "incr", false, per_cmd_ms, parsed.len());
}

// ---------------------------------------------------------------------------
// 4. Coalesced HSET run
// ---------------------------------------------------------------------------

fn is_hset_cmd(args: &[Vec<u8>]) -> bool {
    (args.len() >= 4
        && args.len().is_multiple_of(2)
        && (args[0].eq_ignore_ascii_case(b"hset") || args[0].eq_ignore_ascii_case(b"hmset")))
        || (args.len() >= 3 && args[0].eq_ignore_ascii_case(b"hdel"))
}

pub(super) fn eligible_hset_run_len(cmds: &[Vec<Vec<u8>>]) -> usize {
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && is_hset_cmd(&cmds[n]) {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

enum HashRunState<'a> {
    Hash {
        expire_ms: u64,
        count: u64,
        dirty: bool,
        purge_expired: Option<(u8, u64)>,
        known_fields: HashSet<&'a [u8]>,
        pending_puts: HashMap<&'a [u8], &'a [u8]>,
        pending_dels: HashSet<&'a [u8]>,
    },
    WrongType,
}

pub(super) async fn exec_hset_run(
    shared: &Shared,
    run: &[Vec<Vec<u8>>],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    let start = std::time::Instant::now();
    let now = expire::now_ms();
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;

    let mut unique_lkeys: BTreeMap<Vec<u8>, &[u8]> = BTreeMap::new();
    let mut unique_fields: Vec<(&[u8], &[u8])> = Vec::new();
    let mut seen_fields: HashSet<(&[u8], &[u8])> = HashSet::new();
    for cmd in run {
        let k = cmd[1].as_slice();
        unique_lkeys
            .entry(keys_core::latch_key(prefix, k))
            .or_insert(k);
        if cmd[0].eq_ignore_ascii_case(b"hdel") {
            for f in &cmd[2..] {
                let kf = (k, f.as_slice());
                if seen_fields.insert(kf) {
                    unique_fields.push(kf);
                }
            }
        } else {
            for pair in cmd[2..].as_chunks::<2>().0 {
                let kf = (k, pair[0].as_slice());
                if seen_fields.insert(kf) {
                    unique_fields.push(kf);
                }
            }
        }
    }
    let mut guards = Vec::with_capacity(unique_lkeys.len());
    for lk in unique_lkeys.keys() {
        guards.push(latch::lock(&shared.latch, lk).await);
    }

    let meta_kinds = codec::meta_kinds();
    let stride = 1 + meta_kinds.len();
    let meta_probe_len = unique_lkeys.len() * stride;
    let mut probe_keys = build_meta_probe_keys(prefix, &unique_lkeys, unique_fields.len());
    for &(k, f) in &unique_fields {
        probe_keys.push(hash_ds::field_key(prefix, k, f));
    }
    let Ok(existing) = store::multi_get_physical_published_bytes(&shared.store, &probe_keys) else {
        drop(guards);
        for _ in run {
            append_error(out, "ERR: hset failed");
        }
        return;
    };

    let (meta_res, field_res) = existing.split_at(meta_probe_len);
    let mut states: HashMap<&[u8], HashRunState<'_>> = HashMap::with_capacity(unique_lkeys.len());
    for ((_, key), slot_slice) in unique_lkeys.iter().zip(meta_res.chunks_exact(stride)) {
        let mut resolved = None;
        for (&kind, opt_val) in meta_kinds.iter().zip(&slot_slice[1..]) {
            if let Some(val) = opt_val {
                let (expire_ms, payload) = codec::decode_envelope(val);
                if expire::is_expired(expire_ms, now) {
                    resolved = Some(HashRunState::Hash { expire_ms: 0, count: 0, dirty: false, purge_expired: Some((kind, expire_ms)), known_fields: HashSet::new(), pending_puts: HashMap::new(), pending_dels: HashSet::new() });
                } else if kind == codec::KIND_HASH_META {
                    resolved = Some(HashRunState::Hash { expire_ms, count: codec::decode_count(payload), dirty: false, purge_expired: None, known_fields: HashSet::new(), pending_puts: HashMap::new(), pending_dels: HashSet::new() });
                } else {
                    resolved = Some(HashRunState::WrongType);
                }
                break;
            }
        }
        let st = match resolved {
            Some(s) => s,
            None => {
                if slot_slice[0].is_some() {
                    HashRunState::WrongType
                } else {
                    HashRunState::Hash { expire_ms: 0, count: 0, dirty: false, purge_expired: None, known_fields: HashSet::new(), pending_puts: HashMap::new(), pending_dels: HashSet::new() }
                }
            }
        };
        states.insert(*key, st);
    }

    for (&(k, f), opt_v) in unique_fields.iter().zip(field_res) {
        if opt_v.is_some() {
            if let Some(HashRunState::Hash {
                purge_expired: None,
                known_fields,
                ..
            }) = states.get_mut(k)
            {
                known_fields.insert(f);
            }
        }
    }

    let mut replies: Vec<Result<i64, &'static str>> = Vec::with_capacity(run.len());
    for cmd in run {
        let k = cmd[1].as_slice();
        let Some(st) = states.get_mut(k) else {
            replies.push(Err(hash_cmd::WRONGTYPE));
            continue;
        };
        match st {
            HashRunState::WrongType => replies.push(Err(hash_cmd::WRONGTYPE)),
            HashRunState::Hash {
                count,
                dirty,
                known_fields,
                pending_puts,
                pending_dels,
                ..
            } => {
                if cmd[0].eq_ignore_ascii_case(b"hdel") {
                    let mut removed = 0i64;
                    for f in &cmd[2..] {
                        let fs = f.as_slice();
                        if known_fields.remove(fs) {
                            *count = count.saturating_sub(1);
                            removed += 1;
                            pending_puts.remove(fs);
                            pending_dels.insert(fs);
                            *dirty = true;
                        }
                    }
                    replies.push(Ok(removed));
                } else {
                    let mut added = 0i64;
                    for pair in cmd[2..].as_chunks::<2>().0 {
                        let f = pair[0].as_slice();
                        let v = pair[1].as_slice();
                        if known_fields.insert(f) {
                            *count += 1;
                            added += 1;
                        }
                        pending_dels.remove(f);
                        pending_puts.insert(f, v);
                        *dirty = true;
                    }
                    replies.push(Ok(added));
                }
            }
        }
    }

    let mut batch = WriteBatch::with_capacity(unique_fields.len() + states.len() * 2);
    let mut stream_reaps: Vec<Vec<u8>> = Vec::new();
    let mut search_invs: Vec<Vec<u8>> = Vec::new();
    for (key, st) in &states {
        if let HashRunState::Hash {
            expire_ms,
            count,
            dirty: true,
            purge_expired,
            pending_puts,
            pending_dels,
            ..
        } = st
        {
            if let Some((kind, old_exp)) = *purge_expired {
                let fam = codec::family_of(kind).unwrap_or(codec::HASH_FAMILY);
                expire::family_delete_entries(&mut batch, Some(&shared.store), prefix, fam, key, old_exp);
                if fam == codec::STREAM_FAMILY {
                    stream_reaps.push(key.to_vec());
                }
                if fam == codec::SEARCH_FAMILY {
                    search_invs.push(key.to_vec());
                }
            }
            for f in pending_dels {
                batch.delete(hash_ds::field_key(prefix, key, f));
            }
            for (f, v) in pending_puts {
                batch.put(hash_ds::field_key(prefix, key, f), *v);
            }
            if *count == 0 {
                hash_ds::delete_family(&mut batch, prefix, key, *expire_ms);
            } else {
                hash_ds::write_meta(&mut batch, prefix, key, *expire_ms, *count);
            }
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
        for sk in &stream_reaps {
            shared.lite.stream_reaped(prefix, sk);
        }
        for sk in &search_invs {
            crate::search::hot_cache::invalidate(&shared.store, prefix, sk);
        }
        if wrote {
            conn.watches.clear();
        }
    }

    let per_cmd_ms = start.elapsed().as_secs_f64() * 1000.0 / run.len() as f64;
    let mode = state::mode_label(shared.mode);
    match res {
        Ok(()) => {
            for (cmd, r) in run.iter().zip(replies) {
                match r {
                    Ok(n) => {
                        if cmd[0].eq_ignore_ascii_case(b"hmset") {
                            crate::resp::codec::append_string(out, "OK");
                        } else {
                            append_int(out, n);
                        }
                    }
                    Err(e) => append_error(out, e),
                }
            }
            crate::monitor::observe_latency_batch(&shared.monitor, mode, "hset", false, per_cmd_ms, run.len());
        }
        Err(_) => {
            for _ in run {
                append_error(out, "ERR: hset failed");
                crate::monitor::observe_latency(&shared.monitor, mode, "hset", false, per_cmd_ms);
            }
        }
    }
}
