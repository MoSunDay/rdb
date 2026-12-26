//! Zero-copy RESP batched point-read pipeline (`21-4`):
//! executes contiguous bursts of `GET`, `EXISTS`, `MGET`, `HGET`, `HMGET`, `ZSCORE`,
//! and dispatches range bursts (`ZRANGE`, `LRANGE`, `XRANGE`) to `pipeline_batch_range`,
//! borrowing directly from [`ArgSlices`] views over the TCP read buffer with zero
//! `Vec<Vec<u8>>` command allocations and single `store::multi_get_physical_slices` calls.

use std::collections::HashMap;

use crate::command::hash_cmd::WRONGTYPE;
use crate::command::zset_util::append_score;
use crate::ds::{codec, expire, hash_ds, zset_ds};
use crate::resp::codec::{append_array, append_bulk, append_error, append_int, append_null};
use crate::resp::frame_slice::{parse_slice_command, ArgSlices, SliceParseOutcome};
use crate::resp::pipeline_batch_range::{exec_lrange_burst, exec_zrange_burst};
use crate::resp::pipeline_batch_stream::exec_xrange_burst;
use crate::resp::typed_key_filter;
use crate::state::{self, Shared};
use crate::store;

const MAX_READ_BURST: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BurstKind {
    Get,
    Exists,
    Mget,
    Hget,
    Hmget,
    Zscore,
    Zrange,
    Lrange,
    Xrange,
}

#[inline]
fn classify_slice(a: &ArgSlices<'_>) -> Option<BurstKind> {
    let cmd = a.first()?;
    match cmd.len() {
        3 if cmd.eq_ignore_ascii_case(b"get") && a.len() == 2 => Some(BurstKind::Get),
        4 if cmd.eq_ignore_ascii_case(b"mget") && a.len() >= 2 => Some(BurstKind::Mget),
        4 if cmd.eq_ignore_ascii_case(b"hget") && a.len() == 3 => Some(BurstKind::Hget),
        5 if cmd.eq_ignore_ascii_case(b"hmget") && a.len() >= 3 => Some(BurstKind::Hmget),
        6 if cmd.eq_ignore_ascii_case(b"exists") && a.len() >= 2 => Some(BurstKind::Exists),
        6 if cmd.eq_ignore_ascii_case(b"zscore") && a.len() == 3 => Some(BurstKind::Zscore),
        6 if cmd.eq_ignore_ascii_case(b"lrange") && a.len() == 4 => Some(BurstKind::Lrange),
        6 if cmd.eq_ignore_ascii_case(b"zrange") && (a.len() == 4 || a.len() == 5) => {
            if a.len() == 5 && !a.get(4)?.eq_ignore_ascii_case(b"withscores") {
                return None;
            }
            Some(BurstKind::Zrange)
        }
        6 if cmd.eq_ignore_ascii_case(b"xrange") && (a.len() == 4 || a.len() == 6) => {
            if a.len() == 6 && !a.get(4)?.eq_ignore_ascii_case(b"count") {
                return None;
            }
            Some(BurstKind::Xrange)
        }
        _ => None,
    }
}

#[inline]
fn append_null_proto(out: &mut Vec<u8>, proto_ver: u8) {
    if proto_ver >= 3 { out.extend_from_slice(b"_\r\n"); } else { append_null(out); }
}

/// Try parsing and executing a zero-allocation read burst directly from the raw TCP read
/// buffer `&buf[..]`. Returns `bytes_consumed` (`0` if leading frame is ineligible/incomplete).
pub fn try_exec_raw_read_burst(
    shared: &Shared,
    buf: &[u8],
    proto_ver: u8,
    out: &mut Vec<u8>,
) -> usize {
    if buf.is_empty() || buf[0] != b'*' || !shared.conf.keyspace_layout.is_ordered_native() {
        return 0;
    }
    let cp = state::cluster_runtime(shared);
    if !crate::cluster_port::is_standalone(&cp) {
        return 0;
    }
    let SliceParseOutcome::Complete(first, first_n) = parse_slice_command(buf) else {
        return 0;
    };
    let Some(kind) = classify_slice(&first) else {
        return 0;
    };
    let mut cmds: Vec<ArgSlices<'_>> = Vec::with_capacity(64);
    cmds.push(first);
    let mut consumed = first_n;
    while cmds.len() < MAX_READ_BURST && consumed < buf.len() {
        match parse_slice_command(&buf[consumed..]) {
            SliceParseOutcome::Complete(a, n) if classify_slice(&a) == Some(kind) => {
                cmds.push(a);
                consumed += n;
            }
            _ => break,
        }
    }
    let ok = match kind {
        BurstKind::Get | BurstKind::Exists | BurstKind::Mget => {
            exec_string_burst(shared, kind, &cmds, proto_ver, out)
        }
        BurstKind::Hget | BurstKind::Hmget => exec_hash_burst(shared, kind, &cmds, proto_ver, out),
        BurstKind::Zscore => exec_zscore_burst(shared, &cmds, proto_ver, out),
        BurstKind::Zrange => exec_zrange_burst(shared, &cmds, out),
        BurstKind::Lrange => exec_lrange_burst(shared, &cmds, out),
        BurstKind::Xrange => exec_xrange_burst(shared, &cmds, out),
    };
    if ok { consumed } else { 0 }
}

pub(super) fn check_other_family_exists(
    shared: &Shared,
    prefix: &[u8],
    user_key: &[u8],
    skip_kind: u8,
    now: u64,
) -> bool {
    if skip_kind != 0 {
        let sk = codec::string_key(prefix, user_key);
        if matches!(store::get_physical_bytes(&shared.store, &sk), Ok(Some(_))) {
            return true;
        }
    }
    if !typed_key_filter::might_be_typed(&shared.store, prefix, user_key) {
        return false;
    }
    for &k in codec::meta_kinds() {
        if k == skip_kind { continue; }
        let mk = codec::data_key(prefix, k, user_key);
        if let Ok(Some(raw)) = store::get_physical_bytes(&shared.store, &mk) {
            let (exp, _) = codec::decode_envelope(&raw);
            if !expire::is_expired(exp, now) {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
pub(super) enum FamilyProbe { Live, Missing, WrongType }
pub(super) type FamilyProbeMap<'a> = HashMap<&'a [u8], (FamilyProbe, Option<Vec<u8>>)>;

pub(super) fn probe_unique_family<'a>(
    shared: &Shared,
    prefix: &[u8],
    cmds: &[ArgSlices<'a>],
    kind: u8,
    now: u64,
) -> Option<FamilyProbeMap<'a>> {
    let mut uniq: Vec<&'a [u8]> = Vec::with_capacity(cmds.len().min(32));
    let mut seen: HashMap<&'a [u8], (FamilyProbe, Option<Vec<u8>>)> = HashMap::with_capacity(16);
    for c in cmds {
        let k = c.get(1)?;
        if !seen.contains_key(k) {
            seen.insert(k, (FamilyProbe::Missing, None));
            uniq.push(k);
        }
    }
    let mkeys: Vec<Vec<u8>> = uniq.iter().map(|&k| codec::data_key(prefix, kind, k)).collect();
    let refs: Vec<&[u8]> = mkeys.iter().map(Vec::as_slice).collect();
    let raws = store::multi_get_physical_slices(&shared.store, &refs).ok()?;
    for (&uk, raw) in uniq.iter().zip(raws) {
        let state = match raw {
            Some(buf) => {
                let (exp, payload) = codec::decode_envelope(&buf);
                if expire::is_expired(exp, now) {
                    (FamilyProbe::Missing, None)
                } else {
                    (FamilyProbe::Live, Some(payload.to_vec()))
                }
            }
            None => {
                if check_other_family_exists(shared, prefix, uk, kind, now) {
                    (FamilyProbe::WrongType, None)
                } else {
                    (FamilyProbe::Missing, None)
                }
            }
        };
        seen.insert(uk, state);
    }
    Some(seen)
}

enum StringMiss {
    Missing,
    TtlString(bytes::Bytes),
    OtherType,
}

fn exec_string_burst(
    shared: &Shared, kind: BurstKind, cmds: &[ArgSlices<'_>], proto_ver: u8, out: &mut Vec<u8>,
) -> bool {
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let total_keys: usize = cmds.iter().map(|c| c.len() - 1).sum();
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(total_keys);
    let mut ukeys: Vec<&[u8]> = Vec::with_capacity(total_keys);
    for c in cmds {
        for uk in c.iter().skip(1) {
            keys.push(codec::string_key(prefix, uk));
            ukeys.push(uk);
        }
    }
    let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    let Ok(vals) = store::multi_get_physical_slices(&shared.store, &refs) else { return false; };
    if vals.len() != total_keys { return false; }

    let mut miss_pos: Vec<usize> = Vec::new();
    for (i, v) in vals.iter().enumerate() {
        if v.is_none() { miss_pos.push(i); }
    }
    let meta_kinds = codec::meta_kinds();
    let stride = meta_kinds.len();
    let mut resolved: Vec<StringMiss> = Vec::with_capacity(miss_pos.len());
    if !miss_pos.is_empty() {
        let now = expire::now_ms();
        let mut mkeys: Vec<Vec<u8>> = Vec::with_capacity(miss_pos.len() * stride);
        for &pos in &miss_pos {
            for &mk in meta_kinds { mkeys.push(codec::data_key(prefix, mk, ukeys[pos])); }
        }
        let mrefs: Vec<&[u8]> = mkeys.iter().map(Vec::as_slice).collect();
        let Ok(mvals) = store::multi_get_physical_slices(&shared.store, &mrefs) else { return false; };
        if mvals.len() != mkeys.len() { return false; }
        for slot in mvals.chunks_exact(stride) {
            let mut outcome = StringMiss::Missing;
            for (&mk, opt_b) in meta_kinds.iter().zip(slot) {
                if let Some(buf) = opt_b {
                    let (exp, payload) = codec::decode_envelope(buf);
                    if expire::is_expired(exp, now) { continue; }
                    outcome = if mk == codec::KIND_STRING_TTL {
                        StringMiss::TtlString(buf.slice_ref(payload))
                    } else {
                        StringMiss::OtherType
                    };
                    break;
                }
            }
            resolved.push(outcome);
        }
    }
    let mut mc = 0usize;
    let mut next_miss = || -> &StringMiss {
        let m = &resolved[mc];
        mc += 1;
        m
    };
    let mut cur = 0usize;
    for c in cmds {
        let kcnt = c.len() - 1;
        match kind {
            BurstKind::Get => match &vals[cur] {
                Some(raw) => append_bulk(out, raw),
                None => match next_miss() {
                    StringMiss::TtlString(b) => append_bulk(out, b),
                    StringMiss::OtherType => append_error(out, WRONGTYPE),
                    StringMiss::Missing => append_null_proto(out, proto_ver),
                },
            },
            BurstKind::Exists => {
                let mut found = 0i64;
                for v in &vals[cur..cur + kcnt] {
                    if v.is_some() || !matches!(next_miss(), StringMiss::Missing) { found += 1; }
                }
                append_int(out, found);
            }
            BurstKind::Mget => {
                let mut hits: Vec<Option<&[u8]>> = Vec::with_capacity(kcnt);
                let mut wrong = false;
                for v in &vals[cur..cur + kcnt] {
                    match v {
                        Some(raw) => hits.push(Some(raw.as_ref())),
                        None => match next_miss() {
                            StringMiss::TtlString(b) => hits.push(Some(b.as_ref())),
                            StringMiss::OtherType => wrong = true,
                            StringMiss::Missing => hits.push(None),
                        },
                    }
                }
                if wrong {
                    append_error(out, WRONGTYPE);
                } else {
                    append_array(out, kcnt);
                    for h in hits {
                        match h {
                            Some(b) => append_bulk(out, b),
                            None => append_null_proto(out, proto_ver),
                        }
                    }
                }
            }
            _ => {}
        }
        cur += kcnt;
    }
    true
}

fn exec_hash_burst(
    shared: &Shared, kind: BurstKind, cmds: &[ArgSlices<'_>], proto_ver: u8, out: &mut Vec<u8>,
) -> bool {
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let now = expire::now_ms();
    let Some(states) = probe_unique_family(shared, prefix, cmds, codec::KIND_HASH_META, now) else {
        return false;
    };
    let mut fkeys: Vec<Vec<u8>> = Vec::with_capacity(cmds.len());
    for c in cmds {
        let k = c.get(1).unwrap_or_default();
        if matches!(states.get(k).map(|s| s.0), Some(FamilyProbe::Live)) {
            for f in c.iter().skip(2) { fkeys.push(hash_ds::field_key(prefix, k, f)); }
        }
    }
    let refs: Vec<&[u8]> = fkeys.iter().map(Vec::as_slice).collect();
    let Ok(vals) = store::multi_get_physical_slices(&shared.store, &refs) else { return false; };
    let mut fi = 0usize;
    for c in cmds {
        let k = c.get(1).unwrap_or_default();
        let st = states.get(k).map_or(FamilyProbe::Missing, |s| s.0);
        match (kind, st) {
            (_, FamilyProbe::WrongType) => append_error(out, WRONGTYPE),
            (BurstKind::Hget, FamilyProbe::Missing) => append_null_proto(out, proto_ver),
            (BurstKind::Hmget, FamilyProbe::Missing) => {
                append_array(out, c.len() - 2);
                for _ in 2..c.len() { append_null_proto(out, proto_ver); }
            }
            (BurstKind::Hget, FamilyProbe::Live) => {
                match &vals[fi] {
                    Some(v) => append_bulk(out, v),
                    None => append_null_proto(out, proto_ver),
                }
                fi += 1;
            }
            (BurstKind::Hmget, FamilyProbe::Live) => {
                let n = c.len() - 2;
                append_array(out, n);
                for v in &vals[fi..fi + n] {
                    match v {
                        Some(b) => append_bulk(out, b),
                        None => append_null_proto(out, proto_ver),
                    }
                }
                fi += n;
            }
            _ => {}
        }
    }
    true
}

fn exec_zscore_burst(
    shared: &Shared, cmds: &[ArgSlices<'_>], proto_ver: u8, out: &mut Vec<u8>,
) -> bool {
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let now = expire::now_ms();
    let Some(states) = probe_unique_family(shared, prefix, cmds, codec::KIND_ZSET_META, now) else {
        return false;
    };
    let mut mkeys: Vec<Vec<u8>> = Vec::with_capacity(cmds.len());
    for c in cmds {
        let k = c.get(1).unwrap_or_default();
        if matches!(states.get(k).map(|s| s.0), Some(FamilyProbe::Live)) {
            mkeys.push(zset_ds::member_key(prefix, k, c.get(2).unwrap_or_default()));
        }
    }
    let refs: Vec<&[u8]> = mkeys.iter().map(Vec::as_slice).collect();
    let Ok(vals) = store::multi_get_physical_slices(&shared.store, &refs) else { return false; };
    let mut mi = 0usize;
    for c in cmds {
        let k = c.get(1).unwrap_or_default();
        match states.get(k).map_or(FamilyProbe::Missing, |s| s.0) {
            FamilyProbe::WrongType => append_error(out, WRONGTYPE),
            FamilyProbe::Missing => append_null_proto(out, proto_ver),
            FamilyProbe::Live => {
                match vals[mi].as_deref().filter(|b| b.len() == 8) {
                    Some(b) => {
                        let bits = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                        let score = zset_ds::sortable_score(bits);
                        if proto_ver >= 3 {
                            crate::resp::resp3::append_double(out, score, proto_ver);
                        } else {
                            append_score(out, score);
                        }
                    }
                    None => append_null_proto(out, proto_ver),
                }
                mi += 1;
            }
        }
    }
    true
}
