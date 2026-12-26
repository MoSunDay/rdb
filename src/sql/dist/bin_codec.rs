//! Compact binary wire codec `RDB2PC1` for node-to-node SQL 2PC & scatter-gather RPC (`21-1`).
//!
//! Raw byte fields (`Vec<u8>`, `String`) are written directly with a u32-LE length prefix
//! (zero JSON integer-array bloat). Legacy JSON frames start with `{` or `"`, so `server.rs`
//! auto-detects `RDB2PC1` by its 7-byte magic prefix with 100% backward compatibility.

use std::io;

use super::proto::{Entry, EntryKind, Outcome, Req, Resp, WireOp};
use super::pushdown::PushFilter;
use crate::sql::storage::schema::Value;

pub const BIN_MAGIC: &[u8; 7] = b"RDB2PC1";
const MAX_ITEMS: usize = 4_000_000;
const MAX_FILTER_DEPTH: usize = 32;

#[inline]
pub fn is_bin_frame(payload: &[u8]) -> bool {
    payload.len() >= BIN_MAGIC.len() && &payload[..BIN_MAGIC.len()] == BIN_MAGIC
}

pub fn encode_req(req: &Req) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(BIN_MAGIC);
    match req {
        Req::Auth { token } => { out.push(0); put_str(&mut out, token); }
        Req::Ping => out.push(1),
        Req::Prepare { txn_id, coordinator, commit_ts, read_ts, entries } => {
            out.push(2);
            put_str(&mut out, txn_id);
            put_str(&mut out, coordinator);
            put_u64(&mut out, *commit_ts);
            put_u64(&mut out, *read_ts);
            put_u32(&mut out, entries.len() as u32);
            for e in entries {
                put_bytes(&mut out, &e.key);
                put_bytes(&mut out, &e.value);
                out.push(match e.kind {
                    EntryKind::RowPrepared => 0,
                    EntryKind::UniquePut => 1,
                    EntryKind::UniqueDel => 2,
                });
            }
        }
        Req::Decide { txn_id, commit, watermark, index_ops } => {
            out.push(3);
            put_str(&mut out, txn_id);
            out.push(u8::from(*commit));
            put_u64(&mut out, *watermark);
            put_wire_ops(&mut out, index_ops);
        }
        Req::TxnStatus { txn_id, node } => {
            out.push(4);
            put_str(&mut out, txn_id);
            put_str(&mut out, node);
        }
        Req::ScanBand { table_id, slot_lo, slot_hi, read_ts, projected_cols, push_filter } => {
            out.push(5);
            put_u32(&mut out, *table_id);
            put_u16(&mut out, *slot_lo);
            put_u16(&mut out, *slot_hi);
            put_u64(&mut out, *read_ts);
            put_opt_cols(&mut out, projected_cols.as_deref());
            put_opt_filter(&mut out, push_filter.as_ref());
        }
        Req::ScanRegion { table_id, region_ids, read_ts, projected_cols, push_filter } => {
            out.push(6);
            put_u32(&mut out, *table_id);
            put_u32(&mut out, region_ids.len() as u32);
            for rid in region_ids { put_u64(&mut out, *rid); }
            put_u64(&mut out, *read_ts);
            put_opt_cols(&mut out, projected_cols.as_deref());
            put_opt_filter(&mut out, push_filter.as_ref());
        }
        Req::ScanColumnar { table_id, read_ts } => {
            out.push(7);
            put_u32(&mut out, *table_id);
            put_u64(&mut out, *read_ts);
        }
    }
    out
}

pub fn decode_req(payload: &[u8]) -> io::Result<Req> {
    if !is_bin_frame(payload) {
        return Err(bad("missing RDB2PC1 magic"));
    }
    let mut cur = &payload[BIN_MAGIC.len()..];
    let req = match take_u8(&mut cur)? {
        0 => Req::Auth { token: take_str(&mut cur)? },
        1 => Req::Ping,
        2 => {
            let txn_id = take_str(&mut cur)?;
            let coordinator = take_str(&mut cur)?;
            let commit_ts = take_u64(&mut cur)?;
            let read_ts = take_u64(&mut cur)?;
            let n = take_count(&mut cur)?;
            let mut entries = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                let key = take_bytes(&mut cur)?;
                let value = take_bytes(&mut cur)?;
                let kind = match take_u8(&mut cur)? {
                    0 => EntryKind::RowPrepared,
                    1 => EntryKind::UniquePut,
                    2 => EntryKind::UniqueDel,
                    _ => return Err(bad("invalid EntryKind")),
                };
                entries.push(Entry { key, value, kind });
            }
            Req::Prepare { txn_id, coordinator, commit_ts, read_ts, entries }
        }
        3 => Req::Decide {
            txn_id: take_str(&mut cur)?,
            commit: take_bool(&mut cur)?,
            watermark: take_u64(&mut cur)?,
            index_ops: take_wire_ops(&mut cur)?,
        },
        4 => Req::TxnStatus { txn_id: take_str(&mut cur)?, node: take_str(&mut cur)? },
        5 => Req::ScanBand {
            table_id: take_u32(&mut cur)?,
            slot_lo: take_u16(&mut cur)?,
            slot_hi: take_u16(&mut cur)?,
            read_ts: take_u64(&mut cur)?,
            projected_cols: take_opt_cols(&mut cur)?,
            push_filter: take_opt_filter(&mut cur, 0)?,
        },
        6 => {
            let table_id = take_u32(&mut cur)?;
            let n = take_count(&mut cur)?;
            let mut region_ids = Vec::with_capacity(n.min(1024));
            for _ in 0..n { region_ids.push(take_u64(&mut cur)?); }
            Req::ScanRegion {
                table_id,
                region_ids,
                read_ts: take_u64(&mut cur)?,
                projected_cols: take_opt_cols(&mut cur)?,
                push_filter: take_opt_filter(&mut cur, 0)?,
            }
        }
        7 => Req::ScanColumnar { table_id: take_u32(&mut cur)?, read_ts: take_u64(&mut cur)? },
        _ => return Err(bad("unknown Req tag")),
    };
    if !cur.is_empty() {
        return Err(bad("trailing bytes in RDB2PC1 Req"));
    }
    Ok(req)
}

pub fn encode_resp(resp: &Resp) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(BIN_MAGIC);
    match resp {
        Resp::Pong => out.push(0),
        Resp::Vote { yes, reason } => { out.push(1); out.push(u8::from(*yes)); put_str(&mut out, reason); }
        Resp::Ack => out.push(2),
        Resp::Status { outcome } => {
            out.push(3);
            match outcome {
                Outcome::Committed { index_ops } => { out.push(0); put_wire_ops(&mut out, index_ops); }
                Outcome::Aborted => out.push(1),
                Outcome::Unknown => out.push(2),
            }
        }
        Resp::BandRows { rows, error } => {
            out.push(4);
            put_str(&mut out, error);
            put_u32(&mut out, rows.len() as u32);
            for (k, v) in rows { put_bytes(&mut out, k); put_bytes(&mut out, v); }
        }
        Resp::ColumnarRows { rows, error } => {
            out.push(5);
            put_str(&mut out, error);
            put_u32(&mut out, rows.len() as u32);
            for row in rows {
                put_u32(&mut out, row.len() as u32);
                for val in row { put_value(&mut out, val); }
            }
        }
    }
    out
}

pub fn decode_resp(payload: &[u8]) -> io::Result<Resp> {
    if !is_bin_frame(payload) {
        return Err(bad("missing RDB2PC1 magic"));
    }
    let mut cur = &payload[BIN_MAGIC.len()..];
    let resp = match take_u8(&mut cur)? {
        0 => Resp::Pong,
        1 => Resp::Vote { yes: take_bool(&mut cur)?, reason: take_str(&mut cur)? },
        2 => Resp::Ack,
        3 => {
            let outcome = match take_u8(&mut cur)? {
                0 => Outcome::Committed { index_ops: take_wire_ops(&mut cur)? },
                1 => Outcome::Aborted,
                2 => Outcome::Unknown,
                _ => return Err(bad("invalid Outcome tag")),
            };
            Resp::Status { outcome }
        }
        4 => {
            let error = take_str(&mut cur)?;
            let n = take_count(&mut cur)?;
            let mut rows = Vec::with_capacity(n.min(4096));
            for _ in 0..n { rows.push((take_bytes(&mut cur)?, take_bytes(&mut cur)?)); }
            Resp::BandRows { rows, error }
        }
        5 => {
            let error = take_str(&mut cur)?;
            let n = take_count(&mut cur)?;
            let mut rows = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                let cols = take_count(&mut cur)?;
                let mut row = Vec::with_capacity(cols.min(256));
                for _ in 0..cols { row.push(take_value(&mut cur)?); }
                rows.push(row);
            }
            Resp::ColumnarRows { rows, error }
        }
        _ => return Err(bad("unknown Resp tag")),
    };
    if !cur.is_empty() {
        return Err(bad("trailing bytes in RDB2PC1 Resp"));
    }
    Ok(resp)
}

fn bad(msg: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, msg) }
fn put_u16(out: &mut Vec<u8>, v: u16) { out.extend_from_slice(&v.to_le_bytes()); }
fn put_u32(out: &mut Vec<u8>, v: u32) { out.extend_from_slice(&v.to_le_bytes()); }
fn put_u64(out: &mut Vec<u8>, v: u64) { out.extend_from_slice(&v.to_le_bytes()); }
fn put_bytes(out: &mut Vec<u8>, b: &[u8]) { put_u32(out, b.len() as u32); out.extend_from_slice(b); }
fn put_str(out: &mut Vec<u8>, s: &str) { put_bytes(out, s.as_bytes()); }
fn put_wire_ops(out: &mut Vec<u8>, ops: &[WireOp]) {
    put_u32(out, ops.len() as u32);
    for (k, v) in ops {
        put_bytes(out, k);
        match v {
            Some(val) => { out.push(1); put_bytes(out, val); }
            None => out.push(0),
        }
    }
}
fn put_opt_cols(out: &mut Vec<u8>, cols: Option<&[usize]>) {
    match cols {
        None => out.push(0),
        Some(list) => {
            out.push(1);
            put_u32(out, list.len() as u32);
            for &c in list { put_u32(out, c as u32); }
        }
    }
}
fn put_opt_filter(out: &mut Vec<u8>, f: Option<&PushFilter>) {
    match f {
        None => out.push(0),
        Some(pf) => { out.push(1); put_filter(out, pf); }
    }
}
fn put_filter(out: &mut Vec<u8>, f: &PushFilter) {
    match f {
        PushFilter::Eq { col, val } => { out.push(0); put_u32(out, *col as u32); put_value(out, val); }
        PushFilter::Ne { col, val } => { out.push(1); put_u32(out, *col as u32); put_value(out, val); }
        PushFilter::Gt { col, val } => { out.push(2); put_u32(out, *col as u32); put_value(out, val); }
        PushFilter::Ge { col, val } => { out.push(3); put_u32(out, *col as u32); put_value(out, val); }
        PushFilter::Lt { col, val } => { out.push(4); put_u32(out, *col as u32); put_value(out, val); }
        PushFilter::Le { col, val } => { out.push(5); put_u32(out, *col as u32); put_value(out, val); }
        PushFilter::Between { col, lo, hi } => {
            out.push(6); put_u32(out, *col as u32); put_value(out, lo); put_value(out, hi);
        }
        PushFilter::IsNull { col, negated } => {
            out.push(7); put_u32(out, *col as u32); out.push(u8::from(*negated));
        }
        PushFilter::And(items) => {
            out.push(8);
            put_u32(out, items.len() as u32);
            for sub in items { put_filter(out, sub); }
        }
    }
}
fn put_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(0),
        Value::Bool(b) => { out.push(1); out.push(u8::from(*b)); }
        Value::Int(i) => { out.push(2); out.extend_from_slice(&i.to_le_bytes()); }
        Value::Double(d) => { out.push(3); out.extend_from_slice(&d.to_le_bytes()); }
        Value::Decimal(m, s) => { out.push(4); out.extend_from_slice(&m.to_le_bytes()); out.push(*s); }
        Value::Date(d) => { out.push(5); out.extend_from_slice(&d.to_le_bytes()); }
        Value::DateTime(dt) => { out.push(6); out.extend_from_slice(&dt.to_le_bytes()); }
        Value::Str(s) => { out.push(7); put_str(out, s); }
        Value::Bytes(b) => { out.push(8); put_bytes(out, b); }
        Value::Vector(vec) => {
            out.push(9);
            put_u32(out, vec.len() as u32);
            for &x in vec { out.extend_from_slice(&x.to_le_bytes()); }
        }
    }
}

fn take_exact<const N: usize>(cur: &mut &[u8]) -> io::Result<[u8; N]> {
    if cur.len() < N { return Err(bad("truncated RDB2PC1 frame")); }
    let (head, rest) = cur.split_at(N);
    *cur = rest;
    head.try_into().map_err(|_| bad("slice conversion"))
}
fn take_u8(cur: &mut &[u8]) -> io::Result<u8> { Ok(take_exact::<1>(cur)?[0]) }
fn take_bool(cur: &mut &[u8]) -> io::Result<bool> {
    match take_u8(cur)? { 0 => Ok(false), 1 => Ok(true), _ => Err(bad("invalid bool")) }
}
fn take_u16(cur: &mut &[u8]) -> io::Result<u16> { Ok(u16::from_le_bytes(take_exact::<2>(cur)?)) }
fn take_u32(cur: &mut &[u8]) -> io::Result<u32> { Ok(u32::from_le_bytes(take_exact::<4>(cur)?)) }
fn take_u64(cur: &mut &[u8]) -> io::Result<u64> { Ok(u64::from_le_bytes(take_exact::<8>(cur)?)) }
fn take_count(cur: &mut &[u8]) -> io::Result<usize> {
    let n = take_u32(cur)? as usize;
    if n > MAX_ITEMS { return Err(bad("count exceeds limit")); }
    Ok(n)
}
fn take_bytes(cur: &mut &[u8]) -> io::Result<Vec<u8>> {
    let n = take_u32(cur)? as usize;
    if cur.len() < n { return Err(bad("truncated byte field")); }
    let (head, rest) = cur.split_at(n);
    *cur = rest;
    Ok(head.to_vec())
}
fn take_str(cur: &mut &[u8]) -> io::Result<String> {
    String::from_utf8(take_bytes(cur)?).map_err(|_| bad("invalid utf8"))
}
fn take_wire_ops(cur: &mut &[u8]) -> io::Result<Vec<WireOp>> {
    let n = take_count(cur)?;
    let mut ops = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        let k = take_bytes(cur)?;
        let v = if take_bool(cur)? { Some(take_bytes(cur)?) } else { None };
        ops.push((k, v));
    }
    Ok(ops)
}
fn take_opt_cols(cur: &mut &[u8]) -> io::Result<Option<Vec<usize>>> {
    if !take_bool(cur)? { return Ok(None); }
    let n = take_count(cur)?;
    let mut cols = Vec::with_capacity(n.min(256));
    for _ in 0..n { cols.push(take_u32(cur)? as usize); }
    Ok(Some(cols))
}
fn take_opt_filter(cur: &mut &[u8], depth: usize) -> io::Result<Option<PushFilter>> {
    if !take_bool(cur)? { return Ok(None); }
    Ok(Some(take_filter(cur, depth)?))
}
fn take_filter(cur: &mut &[u8], depth: usize) -> io::Result<PushFilter> {
    if depth >= MAX_FILTER_DEPTH { return Err(bad("PushFilter recursion depth exceeded")); }
    match take_u8(cur)? {
        0 => Ok(PushFilter::Eq { col: take_u32(cur)? as usize, val: take_value(cur)? }),
        1 => Ok(PushFilter::Ne { col: take_u32(cur)? as usize, val: take_value(cur)? }),
        2 => Ok(PushFilter::Gt { col: take_u32(cur)? as usize, val: take_value(cur)? }),
        3 => Ok(PushFilter::Ge { col: take_u32(cur)? as usize, val: take_value(cur)? }),
        4 => Ok(PushFilter::Lt { col: take_u32(cur)? as usize, val: take_value(cur)? }),
        5 => Ok(PushFilter::Le { col: take_u32(cur)? as usize, val: take_value(cur)? }),
        6 => Ok(PushFilter::Between { col: take_u32(cur)? as usize, lo: take_value(cur)?, hi: take_value(cur)? }),
        7 => Ok(PushFilter::IsNull { col: take_u32(cur)? as usize, negated: take_bool(cur)? }),
        8 => {
            let n = take_count(cur)?;
            let mut items = Vec::with_capacity(n.min(64));
            for _ in 0..n { items.push(take_filter(cur, depth + 1)?); }
            Ok(PushFilter::And(items))
        }
        _ => Err(bad("invalid PushFilter tag")),
    }
}
fn take_value(cur: &mut &[u8]) -> io::Result<Value> {
    match take_u8(cur)? {
        0 => Ok(Value::Null),
        1 => Ok(Value::Bool(take_bool(cur)?)),
        2 => Ok(Value::Int(i64::from_le_bytes(take_exact::<8>(cur)?))),
        3 => Ok(Value::Double(f64::from_le_bytes(take_exact::<8>(cur)?))),
        4 => Ok(Value::Decimal(i128::from_le_bytes(take_exact::<16>(cur)?), take_u8(cur)?)),
        5 => Ok(Value::Date(i64::from_le_bytes(take_exact::<8>(cur)?))),
        6 => Ok(Value::DateTime(i64::from_le_bytes(take_exact::<8>(cur)?))),
        7 => Ok(Value::Str(take_str(cur)?)),
        8 => Ok(Value::Bytes(take_bytes(cur)?)),
        9 => {
            let n = take_count(cur)?;
            let mut v = Vec::with_capacity(n.min(2048));
            for _ in 0..n { v.push(f32::from_le_bytes(take_exact::<4>(cur)?)); }
            Ok(Value::Vector(v))
        }
        _ => Err(bad("invalid Value tag")),
    }
}
