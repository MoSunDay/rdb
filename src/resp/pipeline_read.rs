//! Zero-copy RESP Pipeline read batcher (`15-2`):
//! coalesces consecutive `>= 2` `GET`, `EXISTS`, or `MGET` commands in a single
//! socket read burst into ONE `store::multi_get_physical_bytes` call and writes
//! bulk slices straight into the reusable response buffer with zero intermediate
//! `Vec<u8>` clones, preserving exact TTL lazy-expiry, WRONGTYPE, and RESP2/3
//! null encoding semantics.

use crate::command::hash_cmd::WRONGTYPE;
use crate::ds::{codec, expire};
use crate::resp::codec::{append_array, append_bulk, append_error, append_int, append_null};
use crate::state::{self, Shared};
use crate::store;

const MAX_READ_RUN: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    Get,
    Exists,
    Mget,
}

#[inline]
fn classify_read(args: &[Vec<u8>]) -> Option<ReadKind> {
    let cmd = args.first()?;
    if cmd.len() == 3 && cmd.eq_ignore_ascii_case(b"get") && args.len() == 2 {
        Some(ReadKind::Get)
    } else if cmd.len() == 6 && cmd.eq_ignore_ascii_case(b"exists") && args.len() >= 2 {
        Some(ReadKind::Exists)
    } else if cmd.len() == 4 && cmd.eq_ignore_ascii_case(b"mget") && args.len() >= 2 {
        Some(ReadKind::Mget)
    } else {
        None
    }
}

#[inline]
fn append_null_for_proto(out: &mut Vec<u8>, proto_ver: u8) {
    if proto_ver >= 3 {
        out.extend_from_slice(b"_\r\n");
    } else {
        append_null(out);
    }
}

/// Try to execute a contiguous run of `>= 2` `GET`/`EXISTS`/`MGET` commands
/// starting at `cmds[0]`. Returns the number of commands consumed (`0` if not
/// eligible so the caller dispatches normally).
pub fn try_exec_read_run(
    shared: &Shared,
    cmds: &[Vec<Vec<u8>>],
    proto_ver: u8,
    out: &mut Vec<u8>,
) -> usize {
    if cmds.len() < 2 || !shared.conf.keyspace_layout.is_ordered_native() {
        return 0;
    }
    let cp = state::cluster_runtime(shared);
    if !crate::cluster_port::is_standalone(&cp) {
        return 0;
    }
    let Some(first_kind) = classify_read(&cmds[0]) else {
        return 0;
    };
    let mut run_len = 1usize;
    let limit = cmds.len().min(MAX_READ_RUN);
    while run_len < limit && classify_read(&cmds[run_len]) == Some(first_kind) {
        run_len += 1;
    }
    if run_len < 2 {
        return 0;
    }

    let start = std::time::Instant::now();
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let run = &cmds[..run_len];
    let total_keys: usize = match first_kind {
        ReadKind::Get => run_len,
        ReadKind::Exists | ReadKind::Mget => run.iter().map(|c| c.len() - 1).sum(),
    };

    // Pass 1: single batched `multi_get_physical_bytes` over raw string keys.
    let mut raw_keys: Vec<Vec<u8>> = Vec::with_capacity(total_keys);
    let mut user_keys: Vec<&[u8]> = Vec::with_capacity(total_keys);
    for cmd in run {
        for k in &cmd[1..] {
            raw_keys.push(codec::string_key(prefix, k));
            user_keys.push(k.as_slice());
        }
    }
    let Ok(raw_vals) = store::multi_get_physical_bytes(&shared.store, &raw_keys) else {
        return 0;
    };
    if raw_vals.len() != total_keys {
        return 0;
    }

    // Pass 2 (lazy): probe typed-family meta roots ONLY for keys that missed raw strings.
    let mut miss_positions: Vec<usize> = Vec::new();
    for (i, v) in raw_vals.iter().enumerate() {
        if v.is_none() {
            miss_positions.push(i);
        }
    }

    let meta_kinds = codec::meta_kinds();
    let stride = meta_kinds.len();
    let mut resolved_misses: Vec<MissOutcome> = Vec::new();
    if !miss_positions.is_empty() {
        let now = expire::now_ms();
        let mut meta_keys: Vec<Vec<u8>> = Vec::with_capacity(miss_positions.len() * stride);
        for &pos in &miss_positions {
            let uk = user_keys[pos];
            for &kind in meta_kinds {
                meta_keys.push(codec::data_key(prefix, kind, uk));
            }
        }
        let Ok(meta_vals) = store::multi_get_physical_bytes(&shared.store, &meta_keys) else {
            return 0;
        };
        if meta_vals.len() != meta_keys.len() {
            return 0;
        }
        resolved_misses.reserve(miss_positions.len());
        for (&_pos, slot) in miss_positions.iter().zip(meta_vals.chunks_exact(stride)) {
            let mut outcome = MissOutcome::Missing;
            for (&kind, opt_b) in meta_kinds.iter().zip(slot) {
                if let Some(buf) = opt_b {
                    let (expire_ms, payload) = codec::decode_envelope(buf);
                    if expire::is_expired(expire_ms, now) {
                        continue;
                    }
                    if kind == codec::KIND_STRING_TTL {
                        outcome = MissOutcome::TtlString(buf.slice_ref(payload));
                    } else {
                        outcome = MissOutcome::OtherType;
                    }
                    break;
                }
            }
            resolved_misses.push(outcome);
        }
    }

    // Fast lookup helper from flat index `i` -> MissOutcome (miss_positions is strictly sorted).
    let mut miss_cursor = 0usize;
    let mut next_miss = |flat_idx: usize| -> &MissOutcome {
        debug_assert_eq!(miss_positions[miss_cursor], flat_idx);
        let out = &resolved_misses[miss_cursor];
        miss_cursor += 1;
        out
    };

    match first_kind {
        ReadKind::Get => {
            for (i, opt_b) in raw_vals.iter().enumerate() {
                if let Some(b) = opt_b {
                    append_bulk(out, b);
                } else {
                    match next_miss(i) {
                        MissOutcome::TtlString(b) => append_bulk(out, b),
                        MissOutcome::OtherType => append_error(out, WRONGTYPE),
                        MissOutcome::Missing => append_null_for_proto(out, proto_ver),
                    }
                }
            }
        }
        ReadKind::Exists => {
            let mut flat_i = 0usize;
            for cmd in run {
                let mut count = 0i64;
                for _ in &cmd[1..] {
                    if raw_vals[flat_i].is_some()
                        || !matches!(next_miss(flat_i), MissOutcome::Missing)
                    {
                        count += 1;
                    }
                    flat_i += 1;
                }
                append_int(out, count);
            }
        }
        ReadKind::Mget => {
            let mut flat_i = 0usize;
            let mut tmp_hits: Vec<Option<&[u8]>> = Vec::new();
            for cmd in run {
                let n = cmd.len() - 1;
                tmp_hits.clear();
                tmp_hits.reserve(n);
                let mut wrong_type = false;
                for _ in 0..n {
                    if let Some(b) = &raw_vals[flat_i] {
                        tmp_hits.push(Some(b.as_ref()));
                    } else {
                        match next_miss(flat_i) {
                            MissOutcome::TtlString(b) => tmp_hits.push(Some(b.as_ref())),
                            MissOutcome::OtherType => wrong_type = true,
                            MissOutcome::Missing => tmp_hits.push(None),
                        }
                    }
                    flat_i += 1;
                }
                if wrong_type {
                    append_error(out, WRONGTYPE);
                } else {
                    append_array(out, n);
                    for h in &tmp_hits {
                        match h {
                            Some(b) => append_bulk(out, b),
                            None => append_null_for_proto(out, proto_ver),
                        }
                    }
                }
            }
        }
    }

    let label = match first_kind {
        ReadKind::Get => "get",
        ReadKind::Exists => "exists",
        ReadKind::Mget => "mget",
    };
    let per_cmd_ms = start.elapsed().as_secs_f64() * 1000.0 / run_len as f64;
    let mode = state::mode_label(shared.mode);
    for _ in 0..run_len {
        crate::monitor::observe_latency(&shared.monitor, mode, label, false, per_cmd_ms);
    }
    run_len
}

enum MissOutcome {
    Missing,
    TtlString(bytes::Bytes),
    OtherType,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conf::Config;
    use crate::monitor;
    use crate::storage_port::keyspace::KeyspaceLayout;
    use crate::store::WriteBatch;
    use crate::topology;
    use std::sync::{Arc, RwLock};

    fn test_shared() -> (tempfile::TempDir, Arc<Shared>) {
        let dir = tempfile::tempdir().unwrap();
        let st = store::open_with_sync(dir.path().to_str().unwrap(), store::SyncMode::Off).unwrap();
        let conf = Config {
            keyspace_layout: KeyspaceLayout::OrderedNative,
            ..Default::default()
        };
        let shared = Arc::new(Shared {
            mode: state::Mode::Normal,
            store: Arc::new(st),
            topology: Arc::new(RwLock::new(topology::empty())),
            raft: Arc::new(RwLock::new(state::stub_raft(&conf))),
            monitor: Arc::new(monitor::new_collector()),
            latch: crate::ds::latch::Latch::new(),
            wait_hub: crate::ds::wait::WaitHub::new(),
            lite: Arc::new(crate::lite::new_runtime()),
            sql_ts: Arc::new(crate::sql::tx::Oracle::new()),
            migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
            importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
            migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            conf,
        });
        (dir, shared)
    }

    #[test]
    fn batched_get_exists_mget_preserve_ttl_wrongtype_and_resp3() {
        let (_dir, shared) = test_shared();
        let pfx = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
        let now = expire::now_ms();
        let mut wb = WriteBatch::default();
        wb.put(codec::string_key(pfx, b"k1"), b"v1");
        wb.put(
            codec::data_key(pfx, codec::KIND_STRING_TTL, b"k_ttl"),
            codec::encode_envelope(now + 60_000, b"alive"),
        );
        wb.put(
            codec::data_key(pfx, codec::KIND_STRING_TTL, b"k_exp"),
            codec::encode_envelope(now.saturating_sub(1000).max(1), b"dead"),
        );
        wb.put(
            codec::data_key(pfx, codec::KIND_HASH_META, b"k_hash"),
            codec::encode_envelope(0, &codec::encode_count(1)),
        );
        store::ops::batch_write(&shared.store, wb).unwrap();

        let cmds = vec![
            vec![b"GET".to_vec(), b"k1".to_vec()],
            vec![b"GET".to_vec(), b"k_ttl".to_vec()],
            vec![b"GET".to_vec(), b"k_exp".to_vec()],
            vec![b"GET".to_vec(), b"k_hash".to_vec()],
            vec![b"GET".to_vec(), b"missing".to_vec()],
        ];
        let mut out = Vec::new();
        assert_eq!(try_exec_read_run(&shared, &cmds, 2, &mut out), 5);
        assert_eq!(
            out,
            b"$2\r\nv1\r\n$5\r\nalive\r\n$-1\r\n-WRONGTYPE Operation against a key holding the wrong kind of value\r\n$-1\r\n"
        );

        let mut out3 = Vec::new();
        assert_eq!(try_exec_read_run(&shared, &cmds[2..5], 3, &mut out3), 3);
        assert_eq!(
            out3,
            b"_\r\n-WRONGTYPE Operation against a key holding the wrong kind of value\r\n_\r\n"
        );

        let ex_cmds = vec![
            vec![b"EXISTS".to_vec(), b"k1".to_vec(), b"k_hash".to_vec(), b"k_exp".to_vec()],
            vec![b"EXISTS".to_vec(), b"k_ttl".to_vec(), b"missing".to_vec()],
        ];
        let mut out_ex = Vec::new();
        assert_eq!(try_exec_read_run(&shared, &ex_cmds, 2, &mut out_ex), 2);
        assert_eq!(out_ex, b":2\r\n:1\r\n");
    }
}
