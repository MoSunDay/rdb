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

    // Batch-check existing raw keys via single multi_get_physical to clear any non-string / TTL family.
    let phys_keys: Vec<Vec<u8>> = unique_lkeys
        .values()
        .map(|k| codec::string_key(prefix, k))
        .collect();
    let existing = store::multi_get_physical(&shared.store, &phys_keys).unwrap_or_default();
    let mut cleared: HashMap<&[u8], bool> = HashMap::with_capacity(unique_lkeys.len());
    let mut batch = WriteBatch::default();

    for ((_, key), raw_opt) in unique_lkeys.iter().zip(existing) {
        if raw_opt.is_some() {
            let st = keys_core::resolve_arc(&shared.store, prefix, key, now);
            string::clear_key_family(&mut batch, prefix, key, &st);
        }
        cleared.insert(*key, true);
    }

    // Keep last-write-wins semantics for duplicate keys inside the same pipeline burst.
    let mut last_idx: HashMap<&[u8], usize> = HashMap::with_capacity(parsed.len());
    for (idx, p) in parsed.iter().enumerate() {
        last_idx.insert(p.key, idx);
    }
    for (idx, p) in parsed.iter().enumerate() {
        if last_idx.get(p.key).copied() == Some(idx) {
            let _ = cleared.get(p.key);
            string::write_string_record(&mut batch, prefix, p.key, p.val, p.deadline_ms);
        }
    }

    let res = store::batch_write_async(Arc::clone(&shared.store), batch).await;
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
