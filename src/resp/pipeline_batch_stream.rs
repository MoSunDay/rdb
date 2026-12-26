//! Zero-copy RESP batched `XRANGE` pipeline (`21-4`):
//! executes an entire pipelined `XRANGE` burst under ONE pinned ORkv `LsmReadSnapshot`
//! with a zero-allocation wire decoder & stack `<ms>-<seq>` formatter.

use crate::ds::codec;
use crate::lite::model;
use crate::resp::codec::{append_array, append_bulk, append_error};
use crate::resp::frame_slice::ArgSlices;
use crate::state::Shared;
use crate::store::ops::{self, BatchScanReq};
use crate::store::rocksdb::key_upper_bound;

#[inline]
fn write_u64_ascii(mut n: u64, buf: &mut [u8; 44], pos: &mut usize) {
    let mut tmp = [0u8; 20];
    let mut len = 0usize;
    if n == 0 {
        buf[*pos] = b'0';
        *pos += 1;
        return;
    }
    while n > 0 {
        tmp[len] = b'0' + (n % 10) as u8;
        n /= 10;
        len += 1;
    }
    while len > 0 {
        len -= 1;
        buf[*pos] = tmp[len];
        *pos += 1;
    }
}

#[inline]
fn format_stream_id_stack(ms: u64, seq: u64, buf: &mut [u8; 44]) -> usize {
    let mut pos = 0usize;
    write_u64_ascii(ms, buf, &mut pos);
    buf[pos] = b'-';
    pos += 1;
    write_u64_ascii(seq, buf, &mut pos);
    pos
}

/// Zero-allocation decode of a stream entry envelope straight into RESP array wire bytes.
#[inline]
fn append_stream_entry_raw(scratch: &mut Vec<u8>, ms: u64, seq: u64, raw: &[u8]) -> bool {
    let (_, body) = codec::decode_envelope(raw);
    if body.len() < 4 {
        return false;
    }
    let n = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    if n > body.len() / 8 {
        return false;
    }
    let mut chk = 4usize;
    for _ in 0..n {
        if chk + 4 > body.len() {
            return false;
        }
        let fl = u32::from_be_bytes([body[chk], body[chk + 1], body[chk + 2], body[chk + 3]]) as usize;
        chk += 4;
        if chk + fl + 4 > body.len() {
            return false;
        }
        chk += fl;
        let vl = u32::from_be_bytes([body[chk], body[chk + 1], body[chk + 2], body[chk + 3]]) as usize;
        chk += 4;
        if chk + vl > body.len() {
            return false;
        }
        chk += vl;
    }
    append_array(scratch, 2);
    let mut id_buf = [0u8; 44];
    let id_len = format_stream_id_stack(ms, seq, &mut id_buf);
    append_bulk(scratch, &id_buf[..id_len]);
    append_array(scratch, n * 2);
    let mut i = 4usize;
    for _ in 0..n {
        let fl = u32::from_be_bytes([body[i], body[i + 1], body[i + 2], body[i + 3]]) as usize;
        i += 4;
        append_bulk(scratch, &body[i..i + fl]);
        i += fl;
        let vl = u32::from_be_bytes([body[i], body[i + 1], body[i + 2], body[i + 3]]) as usize;
        i += 4;
        append_bulk(scratch, &body[i..i + vl]);
        i += vl;
    }
    true
}

struct XRangePlan {
    base: Vec<u8>,
    from: Vec<u8>,
    upper: Option<Vec<u8>>,
    excl_start: bool,
    end: model::RangeBound,
    count: usize,
}

enum XCmdOutcome {
    Err(String),
    Scan(usize),
}

pub(super) fn exec_xrange_burst(shared: &Shared, cmds: &[ArgSlices<'_>], out: &mut Vec<u8>) -> bool {
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    let mut plans: Vec<XRangePlan> = Vec::with_capacity(cmds.len());
    let mut outcomes: Vec<XCmdOutcome> = Vec::with_capacity(cmds.len());
    for c in cmds {
        let count = if c.len() == 6 {
            match std::str::from_utf8(c.get(5).unwrap_or_default())
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
            {
                Some(n) if n > 0 => n,
                _ => {
                    outcomes.push(XCmdOutcome::Err("ERR value is not an integer or out of range".into()));
                    continue;
                }
            }
        } else {
            usize::MAX
        };
        let (Some(start), Some(end)) = (
            model::parse_bound(c.get(2).unwrap_or_default()),
            model::parse_bound(c.get(3).unwrap_or_default()),
        ) else {
            outcomes.push(XCmdOutcome::Err(
                "ERR Invalid stream ID specified as stream command argument".into(),
            ));
            continue;
        };
        let raw_stream = c.get(1).unwrap_or_default();
        let stream_name: &[u8] = match raw_stream.iter().position(|&b| b == b'/') {
            Some(slash)
                if slash > 0
                    && slash + 1 < raw_stream.len()
                    && !raw_stream[slash + 1..].contains(&b'/')
                    && !raw_stream.iter().any(|&b| b == 0 || b.is_ascii_whitespace()) =>
            {
                raw_stream
            }
            _ => match crate::lite::parse_topic_name(raw_stream) {
                Ok(crate::lite::TopicName::Parent(_)) => {
                    outcomes.push(XCmdOutcome::Err(
                        "ERR a full stream name 'parent/child' is required".into(),
                    ));
                    continue;
                }
                Err(e) => {
                    outcomes.push(XCmdOutcome::Err(e));
                    continue;
                }
                Ok(crate::lite::TopicName::Stream(_, _)) => raw_stream,
            },
        };
        let base = model::entry_base(prefix, stream_name);
        let from = model::entry_key(prefix, stream_name, start.id);
        let upper = key_upper_bound(&base);
        let idx = plans.len();
        plans.push(XRangePlan { base, from, upper, excl_start: start.excl, end, count });
        outcomes.push(XCmdOutcome::Scan(idx));
    }
    let reqs: Vec<BatchScanReq<'_>> = plans
        .iter()
        .map(|p| BatchScanReq {
            lower: &p.from,
            upper: p.upper.as_deref(),
            prefix_hint: Some(&p.base),
            excl_lower: p.excl_start,
            keys_only: false,
            limit: if p.count == usize::MAX { 0 } else { p.count },
        })
        .collect();
    let mut emitted = vec![0usize; plans.len()];
    let mut replies: Vec<Vec<u8>> = (0..plans.len()).map(|_| Vec::with_capacity(512)).collect();
    if ops::for_each_batch(&shared.store, &reqs, &mut |idx, k, v| {
        let p = &plans[idx];
        if !k.starts_with(&p.base) || k.len() != p.base.len() + 16 {
            return false;
        }
        let id_b = &k[p.base.len()..];
        let ms = u64::from_be_bytes([
            id_b[0], id_b[1], id_b[2], id_b[3], id_b[4], id_b[5], id_b[6], id_b[7],
        ]);
        let seq = u64::from_be_bytes([
            id_b[8], id_b[9], id_b[10], id_b[11], id_b[12], id_b[13], id_b[14], id_b[15],
        ]);
        let id = model::EntryId { ms, seq };
        if if p.end.excl { id >= p.end.id } else { id > p.end.id } {
            return false;
        }
        if append_stream_entry_raw(&mut replies[idx], ms, seq, v) {
            emitted[idx] += 1;
        }
        emitted[idx] < p.count
    })
    .is_err()
    {
        return false;
    }
    for oc in outcomes {
        match oc {
            XCmdOutcome::Err(e) => append_error(out, &e),
            XCmdOutcome::Scan(idx) => {
                append_array(out, emitted[idx]);
                out.extend_from_slice(&replies[idx]);
            }
        }
    }
    true
}
