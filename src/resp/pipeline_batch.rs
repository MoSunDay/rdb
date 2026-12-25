//! RESP Pipeline write coalescer (`13-3`):
//! merges consecutive plain `SET key val [EX sec | PX ms]` commands in a single
//! socket read burst into ONE atomic `WriteBatch` + ONE `fdatasync`, preserving
//! exact last-write-wins order, TTL envelopes, per-key latches, and RPO=0.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::command::{keys_core, string, string_opts};
use crate::ds::{codec, expire, latch};
use crate::resp::codec::{append_error, append_string};
use crate::state::{self, Shared};
use crate::store::{self, WriteBatch};
use crate::tx::session::ConnState;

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
    if cmds.len() < 2
        || shared.mode == state::Mode::Backup
        || !shared.conf.keyspace_layout.is_ordered_native()
    {
        return 0;
    }
    let cp = state::cluster_runtime(shared);
    if !crate::cluster_port::is_standalone(&cp) {
        return 0;
    }
    let now = expire::now_ms();
    let mut n = 0usize;
    while n < cmds.len() && n < 256 && try_parse_plain_set(&cmds[n], now).is_some() {
        n += 1;
    }
    if n >= 2 { n } else { 0 }
}

/// Execute `run` (`>= 2` consecutive plain `SET`s) in ONE atomic `WriteBatch` + single fsync.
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

    // Acquire per-key latches in deterministic sorted order (deadlock-free).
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

    // Probe BOTH raw string key AND every typed-family meta root in ONE multi_get_physical
    // so overwriting a Hash/ZSet/List/Set/Stream/HLL/Search/TTL-String never leaves dual-type keys.
    let meta_kinds = codec::meta_kinds();
    let stride = 1 + meta_kinds.len();
    let mut probe_keys: Vec<Vec<u8>> = Vec::with_capacity(unique_lkeys.len() * stride);
    for key in unique_lkeys.values() {
        probe_keys.push(codec::string_key(prefix, key));
        for &kind in meta_kinds {
            probe_keys.push(codec::data_key(prefix, kind, key));
        }
    }
    let existing = match store::multi_get_physical(&shared.store, &probe_keys) {
        Ok(v) if v.len() == probe_keys.len() => v,
        _ => {
            drop(guards);
            let per_cmd_ms = start.elapsed().as_secs_f64() * 1000.0 / parsed.len() as f64;
            for _ in 0..parsed.len() {
                append_error(out, "ERR: set key failed");
                crate::monitor::observe_latency(&shared.monitor, state::mode_label(shared.mode), "set", false, per_cmd_ms);
            }
            return;
        }
    };

    let mut batch = WriteBatch::default();
    let mut search_invalidations: Vec<Vec<u8>> = Vec::new();
    for ((_, key), slot_slice) in unique_lkeys.iter().zip(existing.chunks_exact(stride)) {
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
                let st = keys_core::KeyState::RawString { value: raw_val.clone() };
                string::clear_key_family(&mut batch, prefix, key, &st);
            }
        }
    }

    // Keep last-write-wins semantics for duplicate keys inside the same pipeline burst.
    let mut last_idx: HashMap<&[u8], usize> = HashMap::with_capacity(parsed.len());
    for (idx, p) in parsed.iter().enumerate() {
        last_idx.insert(p.key, idx);
    }
    for (idx, p) in parsed.iter().enumerate() {
        if last_idx.get(p.key).copied() == Some(idx) {
            string::write_string_record(&mut batch, prefix, p.key, p.val, p.deadline_ms);
        }
    }

    let res = store::batch_write_async(Arc::clone(&shared.store), batch).await;
    if res.is_ok() {
        for sk in &search_invalidations {
            crate::search::hot_cache::invalidate(&shared.store, prefix, sk);
        }
    }
    drop(guards);

    // Clear any WATCH state just like single SET (`wrote = true`).
    conn.watches.clear();

    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let per_cmd_ms = elapsed_ms / parsed.len() as f64;
    match res {
        Ok(()) => {
            for _ in 0..parsed.len() {
                append_string(out, "OK");
                crate::monitor::observe_latency(&shared.monitor, state::mode_label(shared.mode), "set", false, per_cmd_ms);
            }
        }
        Err(_) => {
            for _ in 0..parsed.len() {
                append_error(out, "ERR: set key failed");
                crate::monitor::observe_latency(&shared.monitor, state::mode_label(shared.mode), "set", false, per_cmd_ms);
            }
        }
    }
}
