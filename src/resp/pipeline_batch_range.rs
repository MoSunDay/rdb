//! Zero-copy RESP batched range-read pipeline (`ZRANGE`, `LRANGE`) (`21-4`).
//!
//! Executes an entire pipelined burst under ONE pinned ORkv `LsmReadSnapshot` via
//! `ops::for_each_batch`:
//! - `ZRANGE`: exact LEB128 count decoding + `keys_only` prefix-hinted snapshot scans.
//! - `LRANGE`: contiguous forward scans over dense `L` / `R` physical key runs (1 seek
//!   + `O(1)` next hops instead of `N` point binary searches).

use crate::command::hash_cmd::WRONGTYPE;
use crate::command::zset_util::append_score;
use crate::ds::{codec, expire, list_ds, zset_ds};
use crate::resp::codec::{append_array, append_bulk, append_error};
use crate::resp::frame_slice::ArgSlices;
use crate::resp::pipeline_batch_read::{probe_unique_family, FamilyProbe};
use crate::state::Shared;
use crate::store::ops::{self, BatchScanReq};
use crate::store::rocksdb::key_upper_bound;

#[inline]
fn parse_i64_slice(b: &[u8]) -> Option<i64> {
    std::str::from_utf8(b).ok()?.parse::<i64>().ok()
}

#[inline]
fn clamp_range(start: i64, stop: i64, len: u64) -> Option<(u64, u64)> {
    let n = len as i64;
    if n == 0 {
        return None;
    }
    let s = if start < 0 { (n + start).max(0) } else { start };
    let e = if stop < 0 { n + stop } else { stop.min(n - 1) };
    if s > e || s >= n || e < 0 {
        None
    } else {
        Some((s as u64, e as u64))
    }
}

struct ZRangePlan {
    base: Vec<u8>,
    upper: Option<Vec<u8>>,
    from: u64,
    to: u64,
    withscores: bool,
}

enum ZCmdOutcome {
    Err(&'static str),
    Empty,
    Scan(usize),
}

pub(super) fn exec_zrange_burst(shared: &Shared, cmds: &[ArgSlices<'_>], out: &mut Vec<u8>) -> bool {
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let now = expire::now_ms();
    let Some(states) = probe_unique_family(shared, prefix, cmds, codec::KIND_ZSET_META, now) else {
        return false;
    };
    let mut plans: Vec<ZRangePlan> = Vec::with_capacity(cmds.len());
    let mut outcomes: Vec<ZCmdOutcome> = Vec::with_capacity(cmds.len());
    for c in cmds {
        let (Some(start), Some(stop)) = (
            parse_i64_slice(c.get(2).unwrap_or_default()),
            parse_i64_slice(c.get(3).unwrap_or_default()),
        ) else {
            outcomes.push(ZCmdOutcome::Err("ERR value is not an integer or out of range"));
            continue;
        };
        let withscores = c.len() == 5;
        let k = c.get(1).unwrap_or_default();
        let Some((st, payload)) = states.get(k) else {
            outcomes.push(ZCmdOutcome::Empty);
            continue;
        };
        match st {
            FamilyProbe::WrongType => outcomes.push(ZCmdOutcome::Err(WRONGTYPE)),
            FamilyProbe::Missing => outcomes.push(ZCmdOutcome::Empty),
            FamilyProbe::Live => {
                let count = payload.as_deref().map_or(0, codec::decode_count);
                let Some((from, to)) = clamp_range(start, stop, count) else {
                    outcomes.push(ZCmdOutcome::Empty);
                    continue;
                };
                let base = codec::data_key(prefix, codec::KIND_ZSET_SCORE, k);
                let upper = key_upper_bound(&base);
                let idx = plans.len();
                plans.push(ZRangePlan { base, upper, from, to, withscores });
                outcomes.push(ZCmdOutcome::Scan(idx));
            }
        }
    }
    let reqs: Vec<BatchScanReq<'_>> = plans
        .iter()
        .map(|p| BatchScanReq {
            lower: &p.base,
            upper: p.upper.as_deref(),
            prefix_hint: Some(&p.base),
            excl_lower: false,
            keys_only: true,
            limit: (p.to as usize).saturating_add(1),
        })
        .collect();
    let mut ranks = vec![0u64; plans.len()];
    let mut emitted = vec![0usize; plans.len()];
    let mut replies: Vec<Vec<u8>> = (0..plans.len()).map(|_| Vec::with_capacity(256)).collect();
    if ops::for_each_batch(&shared.store, &reqs, &mut |idx, k, _| {
        let p = &plans[idx];
        if !k.starts_with(&p.base) || k.len() < p.base.len() + 8 {
            return false;
        }
        let cur = ranks[idx];
        ranks[idx] = cur + 1;
        if cur < p.from {
            return true;
        }
        if cur > p.to {
            return false;
        }
        let suffix = &k[p.base.len()..];
        let buf = &mut replies[idx];
        append_bulk(buf, &suffix[8..]);
        if p.withscores {
            let bits = u64::from_be_bytes([
                suffix[0], suffix[1], suffix[2], suffix[3], suffix[4], suffix[5], suffix[6], suffix[7],
            ]);
            append_score(buf, zset_ds::sortable_score(bits));
        }
        emitted[idx] += 1;
        cur < p.to
    })
    .is_err()
    {
        return false;
    }
    for oc in outcomes {
        match oc {
            ZCmdOutcome::Err(e) => append_error(out, e),
            ZCmdOutcome::Empty => append_array(out, 0),
            ZCmdOutcome::Scan(idx) => {
                let n = if plans[idx].withscores { emitted[idx] * 2 } else { emitted[idx] };
                append_array(out, n);
                out.extend_from_slice(&replies[idx]);
            }
        }
    }
    true
}

struct LScanSub {
    cmd_idx: usize,
    lower: Vec<u8>,
    last: Vec<u8>,
    base: Vec<u8>,
    upper: Option<Vec<u8>>,
    limit: usize,
}

enum LCmdOutcome {
    Err(&'static str),
    Empty,
    Scan(usize),
}

pub(super) fn exec_lrange_burst(shared: &Shared, cmds: &[ArgSlices<'_>], out: &mut Vec<u8>) -> bool {
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let now = expire::now_ms();
    let Some(states) = probe_unique_family(shared, prefix, cmds, codec::KIND_LIST_META, now) else {
        return false;
    };
    let mut subs: Vec<LScanSub> = Vec::with_capacity(cmds.len());
    let mut outcomes: Vec<LCmdOutcome> = Vec::with_capacity(cmds.len());
    let mut live_cmds = 0usize;
    for c in cmds {
        let (Some(start), Some(stop)) = (
            parse_i64_slice(c.get(2).unwrap_or_default()),
            parse_i64_slice(c.get(3).unwrap_or_default()),
        ) else {
            outcomes.push(LCmdOutcome::Err("ERR value is not an integer or out of range"));
            continue;
        };
        let k = c.get(1).unwrap_or_default();
        let Some((st, payload)) = states.get(k) else {
            outcomes.push(LCmdOutcome::Empty);
            continue;
        };
        match st {
            FamilyProbe::WrongType => outcomes.push(LCmdOutcome::Err(WRONGTYPE)),
            FamilyProbe::Missing => outcomes.push(LCmdOutcome::Empty),
            FamilyProbe::Live => {
                let Some(meta) = payload.as_deref().map(|p| list_ds::decode_meta_payload(0, p)) else {
                    outcomes.push(LCmdOutcome::Empty);
                    continue;
                };
                let Some((from, to)) = clamp_range(start, stop, meta.len()) else {
                    outcomes.push(LCmdOutcome::Empty);
                    continue;
                };
                let cid = live_cmds;
                live_cmds += 1;
                if from < meta.l_count {
                    let le = to.min(meta.l_count - 1);
                    let base = codec::data_key(prefix, codec::KIND_LIST_L, k);
                    let upper = key_upper_bound(&base);
                    subs.push(LScanSub {
                        cmd_idx: cid,
                        lower: list_ds::l_key(prefix, k, meta.l_next - 1 - from),
                        last: list_ds::l_key(prefix, k, meta.l_next - 1 - le),
                        base,
                        upper,
                        limit: (le - from + 1) as usize,
                    });
                }
                if to >= meta.l_count {
                    let rs = from.max(meta.l_count) - meta.l_count;
                    let re = to - meta.l_count;
                    let base = codec::data_key(prefix, codec::KIND_LIST_R, k);
                    let upper = key_upper_bound(&base);
                    subs.push(LScanSub {
                        cmd_idx: cid,
                        lower: list_ds::r_key(prefix, k, meta.r_base() + rs),
                        last: list_ds::r_key(prefix, k, meta.r_base() + re),
                        base,
                        upper,
                        limit: (re - rs + 1) as usize,
                    });
                }
                outcomes.push(LCmdOutcome::Scan(cid));
            }
        }
    }
    let reqs: Vec<BatchScanReq<'_>> = subs
        .iter()
        .map(|s| BatchScanReq {
            lower: &s.lower,
            upper: s.upper.as_deref(),
            prefix_hint: Some(&s.base),
            excl_lower: false,
            keys_only: false,
            limit: s.limit,
        })
        .collect();
    let mut counts = vec![0usize; live_cmds];
    let mut replies: Vec<Vec<u8>> = (0..live_cmds).map(|_| Vec::with_capacity(256)).collect();
    if ops::for_each_batch(&shared.store, &reqs, &mut |sub_i, k, v| {
        let s = &subs[sub_i];
        if k > s.last.as_slice() {
            return false;
        }
        append_bulk(&mut replies[s.cmd_idx], v);
        counts[s.cmd_idx] += 1;
        true
    })
    .is_err()
    {
        return false;
    }
    for oc in outcomes {
        match oc {
            LCmdOutcome::Err(e) => append_error(out, e),
            LCmdOutcome::Empty => append_array(out, 0),
            LCmdOutcome::Scan(cid) => {
                append_array(out, counts[cid]);
                out.extend_from_slice(&replies[cid]);
            }
        }
    }
    true
}
