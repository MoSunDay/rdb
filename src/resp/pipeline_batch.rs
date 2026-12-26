//! RESP Pipeline write coalescer (`13-3` / `15-2`):
//! merges consecutive plain `SET`, `DEL`/`UNLINK`, `INCR`/`DECR`/`INCRBY`/`DECRBY`,
//! or `HSET` commands in a single socket read burst into ONE atomic `WriteBatch`
//! flushed via `write_group_commit::commit_resp_batch`, preserving exact order,
//! TTL envelopes, cross-type safety, per-key latches, and strict `RPO=0`.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[path = "pipeline_batch_ops.rs"]
mod ops;
#[path = "pipeline_batch_struct.rs"]
mod struct_ops;

use crate::command::{keys_core, string, string_opts};
use crate::ds::{codec, expire, latch};
use crate::resp::codec::{append_error, append_int, append_string};
use crate::resp::typed_key_filter;
use crate::resp::write_group_commit::commit_resp_batch_elr;
use crate::state::{self, Shared};
use crate::store::{self, WriteBatch};
use crate::tx::session::ConnState;

const MAX_WRITE_RUN: usize = 256;

fn can_fast_write_standalone(shared: &Shared) -> bool {
    if shared.mode == state::Mode::Backup || !shared.conf.keyspace_layout.is_ordered_native() {
        return false;
    }
    let cp = state::cluster_runtime(shared);
    crate::cluster_port::is_standalone(&cp)
}

fn can_pipeline_write(shared: &Shared, cmds: &[Vec<Vec<u8>>]) -> bool {
    cmds.len() >= 2 && can_fast_write_standalone(shared)
}

/// Unified entry point: executes either a single plain 3-arg `SET key val`
/// fast path (`17-2`) or a contiguous `>= 2` write run of `SET`, `DEL`/`UNLINK`,
/// `INCR`/`DECR`/`INCRBY`/`DECRBY`, or `HSET`.
pub async fn try_exec_write_run(
    shared: &Shared,
    cmds: &[Vec<Vec<u8>>],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) -> usize {
    if cmds.is_empty() {
        return 0;
    }
    // Zero-copy PubSub PUBLISH fast path (single or pipelined burst).
    if cmds[0].len() == 3 && cmds[0][0].eq_ignore_ascii_case(b"publish") {
        let mut n = 0usize;
        let lim = cmds.len().min(MAX_WRITE_RUN);
        let hub = &shared.wait_hub.pubsub;
        while n < lim && cmds[n].len() == 3 && cmds[n][0].eq_ignore_ascii_case(b"publish") {
            let delivered = crate::resp::pubsub_cmd::publish_message(hub, &cmds[n][1], &cmds[n][2]);
            append_int(out, delivered);
            n += 1;
        }
        return n;
    }
    if !can_fast_write_standalone(shared) {
        return 0;
    }
    if cmds.len() >= 2 {
        let set_n = eligible_set_run_len(shared, cmds);
        if set_n >= 2 {
            exec_set_run(shared, &cmds[..set_n], conn, out).await;
            return set_n;
        }
        let del_n = eligible_del_run_len(cmds);
        if del_n >= 2 {
            exec_del_run(shared, &cmds[..del_n], conn, out).await;
            return del_n;
        }
        let incr_n = ops::eligible_incr_run_len(cmds);
        if incr_n >= 2 {
            ops::exec_incr_run(shared, &cmds[..incr_n], conn, out).await;
            return incr_n;
        }
        let hset_n = ops::eligible_hset_run_len(cmds);
        if hset_n >= 2 {
            ops::exec_hset_run(shared, &cmds[..hset_n], conn, out).await;
            return hset_n;
        }
        let zset_n = struct_ops::eligible_zset_run_len(shared, cmds);
        if zset_n >= 2 {
            struct_ops::exec_zset_run(shared, &cmds[..zset_n], conn, out).await;
            return zset_n;
        }
        let list_n = struct_ops::eligible_list_run_len(shared, cmds);
        if list_n >= 2 {
            struct_ops::exec_list_run(shared, &cmds[..list_n], conn, out).await;
            return list_n;
        }
        let xadd_n = struct_ops::eligible_xadd_run_len(shared, cmds);
        if xadd_n >= 2 {
            struct_ops::exec_xadd_run(shared, &cmds[..xadd_n], conn, out).await;
            return xadd_n;
        }
        let pfadd_n = struct_ops::eligible_pfadd_run_len(shared, cmds);
        if pfadd_n >= 2 {
            struct_ops::exec_pfadd_run(shared, &cmds[..pfadd_n], conn, out).await;
            return pfadd_n;
        }
    }
    // Single plain `SET key val` fast path (`17-2`: skips dispatch/lowercase/9-probe overhead).
    if cmds[0].len() == 3
        && cmds[0][0].eq_ignore_ascii_case(b"set")
        && !typed_key_filter::might_be_typed(
            &shared.store,
            crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX,
            &cmds[0][1],
        )
    {
        exec_single_plain_set(shared, &cmds[0][1], &cmds[0][2], conn, out).await;
        return 1;
    }
    0
}

async fn exec_single_plain_set(
    shared: &Shared,
    key: &[u8],
    val: &[u8],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    let start = std::time::Instant::now();
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let phys = codec::string_key(prefix, key);
    let guard = latch::lock(&shared.latch, &phys).await;
    let mut batch = WriteBatch::with_capacity(1);
    batch.put_bytes_owned(phys, bytes::Bytes::copy_from_slice(val));
    let res = commit_resp_batch_elr(Arc::clone(&shared.store), batch, guard).await;
    if res.is_ok() {
        conn.watches.clear();
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let mode = state::mode_label(shared.mode);
    match res {
        Ok(()) => append_string(out, "OK"),
        Err(_) => append_error(out, "ERR: set key failed"),
    }
    crate::monitor::observe_latency(&shared.monitor, mode, "set", false, ms);
}

// ---------------------------------------------------------------------------
// 1. Plain SET run
// ---------------------------------------------------------------------------

struct ParsedSet<'a> {
    key: &'a [u8],
    val: &'a [u8],
    deadline_ms: u64,
}

fn try_parse_plain_set<'a>(args: &'a [Vec<u8>], now_ms: u64) -> Option<ParsedSet<'a>> {
    if args.len() != 3 && args.len() != 5 {
        return None;
    }
    if !args[0].eq_ignore_ascii_case(b"set") {
        return None;
    }
    if args.len() == 3 {
        return Some(ParsedSet {
            key: &args[1],
            val: &args[2],
            deadline_ms: 0,
        });
    }
    let opts = string_opts::parse(&args[3..]).ok()?;
    if opts.nx || opts.xx || opts.get || opts.keepttl {
        return None;
    }
    let deadline_ms = string_opts::resolve_ttl(opts.ttl, now_ms).unwrap_or(0);
    Some(ParsedSet {
        key: &args[1],
        val: &args[2],
        deadline_ms,
    })
}

/// Count how many consecutive commands starting at `cmds[0]` are eligible for
/// single-batch coalesced `SET` execution.
pub fn eligible_set_run_len(shared: &Shared, cmds: &[Vec<Vec<u8>>]) -> usize {
    if !can_pipeline_write(shared, cmds) {
        return 0;
    }
    let now = expire::now_ms();
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && try_parse_plain_set(&cmds[n], now).is_some() {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

/// Execute `run` (`>= 2` consecutive plain `SET`s) in ONE atomic `WriteBatch`.
pub async fn exec_set_run(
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
        if let Some(p) = try_parse_plain_set(cmd, now) {
            parsed.push(p);
        }
    }
    if parsed.is_empty() {
        return;
    }

    // Contiguous sort+dedup keeping the LAST write index per unique key (0 BTreeMap/HashMap allocs).
    let mut order: Vec<(&[u8], usize)> = Vec::with_capacity(parsed.len());
    for (idx, p) in parsed.iter().enumerate() {
        order.push((p.key, idx));
    }
    order.sort_unstable_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
    let mut unique: Vec<(&[u8], usize)> = Vec::with_capacity(order.len());
    for (k, idx) in order {
        if let Some(last) = unique.last_mut() {
            if last.0 == k {
                last.1 = idx;
                continue;
            }
        }
        unique.push((k, idx));
    }

    let mut guards = Vec::with_capacity(unique.len());
    let mut latch_buf = Vec::with_capacity(prefix.len() + 64);
    for (key, _) in &unique {
        latch_buf.clear();
        latch_buf.extend_from_slice(prefix);
        latch_buf.extend_from_slice(key);
        guards.push(latch::lock(&shared.latch, &latch_buf).await);
    }

    // TypedKeyFilter (`17-2`): only probe keys that might have a non-raw-string/TTL record.
    let mut typed_candidates: Vec<&[u8]> = Vec::new();
    for (key, _) in &unique {
        if typed_key_filter::might_be_typed(&shared.store, prefix, key) {
            typed_candidates.push(key);
        }
    }

    let mut batch = WriteBatch::with_capacity(unique.len() + typed_candidates.len() * 2);
    let mut search_invalidations: Vec<Vec<u8>> = Vec::new();
    if !typed_candidates.is_empty() {
        let meta_kinds = codec::meta_kinds();
        let stride = 1 + meta_kinds.len();
        let mut probe_keys: Vec<Vec<u8>> = Vec::with_capacity(typed_candidates.len() * stride);
        for key in &typed_candidates {
            probe_keys.push(codec::string_key(prefix, key));
            for &kind in meta_kinds {
                probe_keys.push(codec::data_key(prefix, kind, key));
            }
        }
        let existing = match store::multi_get_physical_published_bytes(&shared.store, &probe_keys) {
            Ok(v) if v.len() == probe_keys.len() => v,
            _ => {
                drop(guards);
                let per_cmd_ms = start.elapsed().as_secs_f64() * 1000.0 / parsed.len() as f64;
                for _ in 0..parsed.len() {
                    append_error(out, "ERR: set key failed");
                }
                crate::monitor::observe_latency_batch(
                    &shared.monitor,
                    state::mode_label(shared.mode),
                    "set",
                    false,
                    per_cmd_ms,
                    parsed.len(),
                );
                return;
            }
        };
        for (key, slot_slice) in typed_candidates.iter().zip(existing.chunks_exact(stride)) {
            let mut had_typed = false;
            for (&kind, opt_val) in meta_kinds.iter().zip(&slot_slice[1..]) {
                if let Some(val) = opt_val {
                    let (expire_ms, payload) = codec::decode_envelope(val);
                    let st = keys_core::KeyState::Enveloped {
                        kind,
                        expire_ms,
                        payload: payload.to_vec(),
                    };
                    string::clear_key_family(&mut batch, prefix, key, &st);
                    if kind == codec::KIND_SEARCH_META {
                        search_invalidations.push(key.to_vec());
                    }
                    had_typed = true;
                }
            }
            if !had_typed {
                if let Some(raw_val) = &slot_slice[0] {
                    let st = keys_core::KeyState::RawString {
                        value: raw_val.to_vec(),
                    };
                    string::clear_key_family(&mut batch, prefix, key, &st);
                }
            }
        }
    }

    for (_, idx) in &unique {
        let p = &parsed[*idx];
        if p.deadline_ms == 0 {
            batch.put_bytes_owned(
                codec::string_key(prefix, p.key),
                bytes::Bytes::copy_from_slice(p.val),
            );
        } else {
            string::write_string_record(&mut batch, prefix, p.key, p.val, p.deadline_ms);
        }
    }

    let res = commit_resp_batch_elr(Arc::clone(&shared.store), batch, guards).await;
    if res.is_ok() {
        for sk in &search_invalidations {
            crate::search::hot_cache::invalidate(&shared.store, prefix, sk);
        }
        conn.watches.clear();
    }

    let per_cmd_ms = start.elapsed().as_secs_f64() * 1000.0 / parsed.len() as f64;
    let mode = state::mode_label(shared.mode);
    match res {
        Ok(()) => {
            const OK16: &[u8] = b"+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n+OK\r\n";
            let mut rem = parsed.len();
            out.reserve(rem * 5);
            while rem >= 16 {
                out.extend_from_slice(OK16);
                rem -= 16;
            }
            while rem > 0 {
                out.extend_from_slice(b"+OK\r\n");
                rem -= 1;
            }
        }
        Err(_) => {
            for _ in 0..parsed.len() {
                append_error(out, "ERR: set key failed");
            }
        }
    }
    crate::monitor::observe_latency_batch(&shared.monitor, mode, "set", false, per_cmd_ms, parsed.len());
}

// ---------------------------------------------------------------------------
// 2. Coalesced DEL / UNLINK run
// ---------------------------------------------------------------------------

fn is_del_cmd(args: &[Vec<u8>]) -> bool {
    args.len() >= 2
        && (args[0].eq_ignore_ascii_case(b"del") || args[0].eq_ignore_ascii_case(b"unlink"))
}

fn eligible_del_run_len(cmds: &[Vec<Vec<u8>>]) -> usize {
    let mut n = 0usize;
    let lim = cmds.len().min(MAX_WRITE_RUN);
    while n < lim && is_del_cmd(&cmds[n]) {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

async fn exec_del_run(
    shared: &Shared,
    run: &[Vec<Vec<u8>>],
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    let start = std::time::Instant::now();
    let now = expire::now_ms();
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;

    let mut unique_lkeys: BTreeMap<Vec<u8>, &[u8]> = BTreeMap::new();
    for cmd in run {
        for k in &cmd[1..] {
            unique_lkeys
                .entry(keys_core::latch_key(prefix, k))
                .or_insert(k.as_slice());
        }
    }
    let mut guards = Vec::with_capacity(unique_lkeys.len());
    for lk in unique_lkeys.keys() {
        guards.push(latch::lock(&shared.latch, lk).await);
    }

    let any_typed = unique_lkeys
        .values()
        .any(|key| typed_key_filter::might_be_typed(&shared.store, prefix, key));
    let mut batch = WriteBatch::with_capacity(unique_lkeys.len() * 2);
    let mut live_keys: HashSet<&[u8]> = HashSet::with_capacity(unique_lkeys.len());
    let mut stream_reaps: Vec<Vec<u8>> = Vec::new();
    let mut search_invs: Vec<Vec<u8>> = Vec::new();

    if !any_typed {
        let probe_keys: Vec<Vec<u8>> = unique_lkeys
            .values()
            .map(|key| codec::string_key(prefix, key))
            .collect();
        let Ok(existing) = store::multi_get_physical_published_bytes(&shared.store, &probe_keys) else {
            drop(guards);
            for _ in run {
                append_error(out, "ERR: delete failed");
            }
            return;
        };
        for (((_, key), pkey), opt_val) in unique_lkeys.iter().zip(probe_keys).zip(existing) {
            if opt_val.is_some() {
                batch.delete_owned(pkey);
                live_keys.insert(*key);
            }
        }
    } else {
        let meta_kinds = codec::meta_kinds();
        let stride = 1 + meta_kinds.len();
        let mut probe_keys: Vec<Vec<u8>> = Vec::with_capacity(unique_lkeys.len() * stride);
        for key in unique_lkeys.values() {
            probe_keys.push(codec::string_key(prefix, key));
            for &kind in meta_kinds {
                probe_keys.push(codec::data_key(prefix, kind, key));
            }
        }
        let Ok(existing) = store::multi_get_physical_published_bytes(&shared.store, &probe_keys) else {
            drop(guards);
            for _ in run {
                append_error(out, "ERR: delete failed");
            }
            return;
        };
        for ((_, key), slot_slice) in unique_lkeys.iter().zip(existing.chunks_exact(stride)) {
            let mut had_enveloped = false;
            for (&kind, opt_val) in meta_kinds.iter().zip(&slot_slice[1..]) {
                if let Some(val) = opt_val {
                    had_enveloped = true;
                    let (expire_ms, _) = codec::decode_envelope(val);
                    let family = codec::family_of(kind).unwrap_or(codec::STRING_FAMILY);
                    expire::family_delete_entries(
                        &mut batch,
                        Some(&shared.store),
                        prefix,
                        family,
                        key,
                        expire_ms,
                    );
                    if family == codec::STREAM_FAMILY {
                        stream_reaps.push(key.to_vec());
                    }
                    if family == codec::SEARCH_FAMILY {
                        search_invs.push(key.to_vec());
                    }
                    if !expire::is_expired(expire_ms, now) {
                        live_keys.insert(*key);
                    }
                }
            }
            if !had_enveloped && slot_slice[0].is_some() {
                batch.delete(codec::string_key(prefix, key));
                live_keys.insert(*key);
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
            for cmd in run {
                let mut removed = 0i64;
                for k in &cmd[1..] {
                    if live_keys.remove(k.as_slice()) {
                        removed += 1;
                    }
                }
                append_int(out, removed);
            }
        }
        Err(_) => {
            for _ in run {
                append_error(out, "ERR: delete failed");
            }
        }
    }
    crate::monitor::observe_latency_batch(&shared.monitor, mode, "del", false, per_cmd_ms, run.len());
}


pub(super) fn build_meta_probe_keys(
    prefix: &[u8],
    unique_lkeys: &BTreeMap<Vec<u8>, &[u8]>,
    extra: usize,
) -> Vec<Vec<u8>> {
    let meta_kinds = codec::meta_kinds();
    let mut keys = Vec::with_capacity(unique_lkeys.len() * (1 + meta_kinds.len()) + extra);
    for key in unique_lkeys.values() {
        keys.push(codec::string_key(prefix, key));
        for &kind in meta_kinds {
            keys.push(codec::data_key(prefix, kind, key));
        }
    }
    keys
}

#[cfg(test)]
#[path = "pipeline_batch_tests.rs"]
mod tests;
