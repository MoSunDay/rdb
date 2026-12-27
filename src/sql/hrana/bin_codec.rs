//! Compact binary wire codec (`application/x-rdb-bin`, magic `RDBB` v1) for
//! Hrana v2/v3 `PipelineReq`/`PipelineResp` over UDS (`17-5`).

use super::proto::{
    BatchCond, BatchReq, BatchResult, BatchStep, ColMetaResp, DescribeParam, DescribeResult,
    HranaError, HranaValue, NamedArg, PipelineReq, PipelineResp, StmtReq, StmtResult, StreamReq,
    StreamResp, StreamResult,
};

pub const CONTENT_TYPE_RDB_BIN: &str = "application/x-rdb-bin";
pub const MAGIC: &[u8; 4] = b"RDBB";
const VERSION: u8 = 1;

#[inline]
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn get_varint(cur: &mut &[u8]) -> Result<u64, String> {
    let (mut v, mut shift) = (0u64, 0u32);
    for _ in 0..10 {
        let &b = cur.first().ok_or_else(|| "truncated varint".to_string())?;
        *cur = &cur[1..];
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 { return Ok(v); }
        shift += 7;
    }
    Err("overlong varint".into())
}

#[inline]
fn get_u8(cur: &mut &[u8]) -> Result<u8, String> {
    let &b = cur.first().ok_or_else(|| "truncated u8".to_string())?;
    *cur = &cur[1..];
    Ok(b)
}

#[inline]
fn get_i32(cur: &mut &[u8]) -> Result<i32, String> {
    if cur.len() < 4 { return Err("truncated i32".into()); }
    let v = i32::from_le_bytes([cur[0], cur[1], cur[2], cur[3]]);
    *cur = &cur[4..];
    Ok(v)
}

#[inline]
fn put_opt_i32(out: &mut Vec<u8>, v: Option<i32>) {
    match v {
        None => out.push(0),
        Some(id) => { out.push(1); out.extend_from_slice(&id.to_le_bytes()); }
    }
}

#[inline]
fn get_opt_i32(cur: &mut &[u8]) -> Result<Option<i32>, String> {
    match get_u8(cur)? { 0 => Ok(None), 1 => Ok(Some(get_i32(cur)?)), _ => Err("bad opt_i32".into()) }
}

#[inline]
fn put_bytes(out: &mut Vec<u8>, b: &[u8]) { put_varint(out, b.len() as u64); out.extend_from_slice(b); }

#[inline]
fn get_bytes<'a>(cur: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let len = get_varint(cur)? as usize;
    if cur.len() < len { return Err("truncated bytes".into()); }
    let (head, tail) = cur.split_at(len);
    *cur = tail;
    Ok(head)
}

#[inline]
fn get_str(cur: &mut &[u8]) -> Result<String, String> {
    std::str::from_utf8(get_bytes(cur)?).map(str::to_string).map_err(|_| "invalid utf-8".into())
}

#[inline]
fn put_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s { None => out.push(0), Some(v) => { out.push(1); put_bytes(out, v.as_bytes()); } }
}

#[inline]
fn get_opt_str(cur: &mut &[u8]) -> Result<Option<String>, String> {
    match get_u8(cur)? { 0 => Ok(None), 1 => Ok(Some(get_str(cur)?)), _ => Err("bad opt_str".into()) }
}

fn put_val(out: &mut Vec<u8>, v: &HranaValue) {
    match v {
        HranaValue::Null => out.push(0),
        HranaValue::Integer { value } => { out.push(1); out.extend_from_slice(&value.to_le_bytes()); }
        HranaValue::Float { value } => { out.push(2); out.extend_from_slice(&value.to_le_bytes()); }
        HranaValue::Text { value } => { out.push(3); put_bytes(out, value.as_bytes()); }
        HranaValue::Blob { base64 } => { out.push(4); put_bytes(out, base64); }
    }
}

fn get_val(cur: &mut &[u8]) -> Result<HranaValue, String> {
    match get_u8(cur)? {
        0 => Ok(HranaValue::Null),
        1 => {
            if cur.len() < 8 { return Err("truncated i64".into()); }
            let value = i64::from_le_bytes([cur[0], cur[1], cur[2], cur[3], cur[4], cur[5], cur[6], cur[7]]);
            *cur = &cur[8..];
            Ok(HranaValue::Integer { value })
        }
        2 => {
            if cur.len() < 8 { return Err("truncated f64".into()); }
            let value = f64::from_le_bytes([cur[0], cur[1], cur[2], cur[3], cur[4], cur[5], cur[6], cur[7]]);
            *cur = &cur[8..];
            Ok(HranaValue::Float { value })
        }
        3 => Ok(HranaValue::Text { value: get_str(cur)? }),
        4 => Ok(HranaValue::Blob { base64: get_bytes(cur)?.to_vec() }),
        _ => Err("bad HranaValue tag".into()),
    }
}

fn put_stmt_req(out: &mut Vec<u8>, st: &StmtReq) {
    put_opt_str(out, st.sql.as_deref());
    put_opt_i32(out, st.sql_id);
    put_varint(out, st.args.len() as u64);
    for a in &st.args { put_val(out, a); }
    put_varint(out, st.named_args.len() as u64);
    for na in &st.named_args { put_bytes(out, na.name.as_bytes()); put_val(out, &na.value); }
    out.push(match st.want_rows { None => 0, Some(false) => 1, Some(true) => 2 });
}

fn get_stmt_req(cur: &mut &[u8]) -> Result<StmtReq, String> {
    let sql = get_opt_str(cur)?;
    let sql_id = get_opt_i32(cur)?;
    let n_args = get_varint(cur)? as usize;
    let mut args = Vec::with_capacity(n_args.min(4096));
    for _ in 0..n_args { args.push(get_val(cur)?); }
    let n_named = get_varint(cur)? as usize;
    let mut named_args = Vec::with_capacity(n_named.min(4096));
    for _ in 0..n_named { named_args.push(NamedArg { name: get_str(cur)?, value: get_val(cur)? }); }
    let want_rows = match get_u8(cur)? { 0 => None, 1 => Some(false), 2 => Some(true), _ => return Err("bad want_rows".into()) };
    Ok(StmtReq { sql, sql_id, args, named_args, want_rows })
}

fn put_cond(out: &mut Vec<u8>, c: &BatchCond) {
    match c {
        BatchCond::Ok { step } => { out.push(0); put_varint(out, u64::from(*step)); }
        BatchCond::Error { step } => { out.push(1); put_varint(out, u64::from(*step)); }
        BatchCond::Not { cond } => { out.push(2); put_cond(out, cond); }
        BatchCond::And { conds } => { out.push(3); put_varint(out, conds.len() as u64); for x in conds { put_cond(out, x); } }
        BatchCond::Or { conds } => { out.push(4); put_varint(out, conds.len() as u64); for x in conds { put_cond(out, x); } }
        BatchCond::IsAutocommit => out.push(5),
    }
}

fn get_cond(cur: &mut &[u8]) -> Result<BatchCond, String> {
    match get_u8(cur)? {
        0 => Ok(BatchCond::Ok { step: get_varint(cur)? as u32 }),
        1 => Ok(BatchCond::Error { step: get_varint(cur)? as u32 }),
        2 => Ok(BatchCond::Not { cond: Box::new(get_cond(cur)?) }),
        tag @ (3 | 4) => {
            let n = get_varint(cur)? as usize;
            let mut v = Vec::with_capacity(n.min(256));
            for _ in 0..n { v.push(get_cond(cur)?); }
            Ok(if tag == 3 { BatchCond::And { conds: v } } else { BatchCond::Or { conds: v } })
        }
        5 => Ok(BatchCond::IsAutocommit),
        _ => Err("bad BatchCond tag".into()),
    }
}

pub fn encode_pipeline_req(req: &PipelineReq) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + req.requests.len() * 48);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    put_opt_str(&mut out, req.baton.as_deref());
    put_varint(&mut out, req.requests.len() as u64);
    for r in &req.requests {
        match r {
            StreamReq::Execute { stmt } => { out.push(0); put_stmt_req(&mut out, stmt); }
            StreamReq::Close => out.push(1),
            StreamReq::Sequence { sql, sql_id } => { out.push(2); put_opt_str(&mut out, sql.as_deref()); put_opt_i32(&mut out, *sql_id); }
            StreamReq::Batch { batch } => {
                out.push(3);
                put_varint(&mut out, batch.steps.len() as u64);
                for st in &batch.steps {
                    match &st.condition { None => out.push(0), Some(c) => { out.push(1); put_cond(&mut out, c); } }
                    put_stmt_req(&mut out, &st.stmt);
                }
            }
            StreamReq::Describe { sql, sql_id } => { out.push(4); put_opt_str(&mut out, sql.as_deref()); put_opt_i32(&mut out, *sql_id); }
            StreamReq::StoreSql { sql_id, sql } => { out.push(5); out.extend_from_slice(&sql_id.to_le_bytes()); put_bytes(&mut out, sql.as_bytes()); }
            StreamReq::CloseSql { sql_id } => { out.push(6); out.extend_from_slice(&sql_id.to_le_bytes()); }
            StreamReq::GetAutocommit => out.push(7),
        }
    }
    out
}

pub fn decode_pipeline_req(buf: &[u8]) -> Result<PipelineReq, String> {
    if buf.len() < 5 || &buf[..4] != MAGIC || buf[4] != VERSION {
        return Err("invalid RDBB request header".into());
    }
    let mut cur = &buf[5..];
    let baton = get_opt_str(&mut cur)?;
    let n = get_varint(&mut cur)? as usize;
    let mut requests = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let req = match get_u8(&mut cur)? {
            0 => StreamReq::Execute { stmt: get_stmt_req(&mut cur)? },
            1 => StreamReq::Close,
            2 => StreamReq::Sequence { sql: get_opt_str(&mut cur)?, sql_id: get_opt_i32(&mut cur)? },
            3 => {
                let ns = get_varint(&mut cur)? as usize;
                let mut steps = Vec::with_capacity(ns.min(1024));
                for _ in 0..ns {
                    let condition = match get_u8(&mut cur)? { 0 => None, 1 => Some(get_cond(&mut cur)?), _ => return Err("bad cond".into()) };
                    steps.push(BatchStep { condition, stmt: get_stmt_req(&mut cur)? });
                }
                StreamReq::Batch { batch: BatchReq { steps } }
            }
            4 => StreamReq::Describe { sql: get_opt_str(&mut cur)?, sql_id: get_opt_i32(&mut cur)? },
            5 => StreamReq::StoreSql { sql_id: get_i32(&mut cur)?, sql: get_str(&mut cur)? },
            6 => StreamReq::CloseSql { sql_id: get_i32(&mut cur)? },
            7 => StreamReq::GetAutocommit,
            _ => return Err("bad StreamReq tag".into()),
        };
        requests.push(req);
    }
    Ok(PipelineReq { baton, requests })
}

fn put_stmt_res(out: &mut Vec<u8>, r: &StmtResult) {
    put_varint(out, r.cols.len() as u64);
    for c in &r.cols { put_opt_str(out, c.name.as_deref()); put_opt_str(out, c.decltype.as_deref()); }
    put_varint(out, r.rows.len() as u64);
    for row in &r.rows {
        put_varint(out, row.len() as u64);
        for v in row { put_val(out, v); }
    }
    put_varint(out, r.affected_row_count);
    put_opt_str(out, r.last_insert_rowid.as_deref());
    put_opt_str(out, r.replication_index.as_deref());
    put_varint(out, r.rows_read);
    put_varint(out, r.rows_written);
    out.extend_from_slice(&r.query_duration_ms.to_le_bytes());
}

fn get_stmt_res(cur: &mut &[u8]) -> Result<StmtResult, String> {
    let nc = get_varint(cur)? as usize;
    let mut cols = Vec::with_capacity(nc.min(1024));
    for _ in 0..nc { cols.push(ColMetaResp { name: get_opt_str(cur)?, decltype: get_opt_str(cur)? }); }
    let nr = get_varint(cur)? as usize;
    let mut rows = Vec::with_capacity(nr.min(65536));
    for _ in 0..nr {
        let ncell = get_varint(cur)? as usize;
        let mut row = Vec::with_capacity(ncell.min(1024));
        for _ in 0..ncell { row.push(get_val(cur)?); }
        rows.push(row);
    }
    let affected_row_count = get_varint(cur)?;
    let last_insert_rowid = get_opt_str(cur)?;
    let replication_index = get_opt_str(cur)?;
    let rows_read = get_varint(cur)?;
    let rows_written = get_varint(cur)?;
    if cur.len() < 8 { return Err("truncated duration".into()); }
    let query_duration_ms = f64::from_le_bytes([cur[0], cur[1], cur[2], cur[3], cur[4], cur[5], cur[6], cur[7]]);
    *cur = &cur[8..];
    Ok(StmtResult { cols, rows, affected_row_count, last_insert_rowid, replication_index, rows_read, rows_written, query_duration_ms })
}

pub fn encode_pipeline_resp(resp: &PipelineResp) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + resp.results.len() * 64);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    put_opt_str(&mut out, resp.baton.as_deref());
    put_opt_str(&mut out, resp.base_url.as_deref());
    put_varint(&mut out, resp.results.len() as u64);
    for item in &resp.results {
        match item {
            StreamResult::Error { error } => { out.push(255); put_bytes(&mut out, error.code.as_bytes()); put_bytes(&mut out, error.message.as_bytes()); }
            StreamResult::Ok { response } => match response {
                StreamResp::Execute { result } => { out.push(0); put_stmt_res(&mut out, result); }
                StreamResp::Close => out.push(1),
                StreamResp::Sequence => out.push(2),
                StreamResp::Batch { result } => {
                    out.push(3);
                    put_varint(&mut out, result.step_results.len() as u64);
                    for sr in &result.step_results {
                        match sr { None => out.push(0), Some(v) => { out.push(1); put_stmt_res(&mut out, v); } }
                    }
                    put_varint(&mut out, result.step_errors.len() as u64);
                    for se in &result.step_errors {
                        match se { None => out.push(0), Some(e) => { out.push(1); put_bytes(&mut out, e.code.as_bytes()); put_bytes(&mut out, e.message.as_bytes()); } }
                    }
                }
                StreamResp::Describe { result } => {
                    out.push(4);
                    put_varint(&mut out, result.params.len() as u64);
                    for p in &result.params { put_opt_str(&mut out, p.name.as_deref()); }
                    put_varint(&mut out, result.cols.len() as u64);
                    for c in &result.cols { put_opt_str(&mut out, c.name.as_deref()); put_opt_str(&mut out, c.decltype.as_deref()); }
                    out.push(u8::from(result.is_explain) | (u8::from(result.is_readonly) << 1));
                }
                StreamResp::StoreSql => out.push(5),
                StreamResp::CloseSql => out.push(6),
                StreamResp::GetAutocommit { is_autocommit } => { out.push(7); out.push(u8::from(*is_autocommit)); }
            },
        }
    }
    out
}

pub fn decode_pipeline_resp(buf: &[u8]) -> Result<PipelineResp, String> {
    if buf.len() < 5 || &buf[..4] != MAGIC || buf[4] != VERSION {
        return Err("invalid RDBB response header".into());
    }
    let mut cur = &buf[5..];
    let baton = get_opt_str(&mut cur)?;
    let base_url = get_opt_str(&mut cur)?;
    let n = get_varint(&mut cur)? as usize;
    let mut results = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let item = match get_u8(&mut cur)? {
            255 => StreamResult::Error { error: HranaError { code: get_str(&mut cur)?, message: get_str(&mut cur)? } },
            0 => StreamResult::Ok { response: StreamResp::Execute { result: get_stmt_res(&mut cur)? } },
            1 => StreamResult::Ok { response: StreamResp::Close },
            2 => StreamResult::Ok { response: StreamResp::Sequence },
            3 => {
                let nr = get_varint(&mut cur)? as usize;
                let mut step_results = Vec::with_capacity(nr.min(1024));
                for _ in 0..nr {
                    step_results.push(match get_u8(&mut cur)? { 0 => None, 1 => Some(get_stmt_res(&mut cur)?), _ => return Err("bad sr".into()) });
                }
                let ne = get_varint(&mut cur)? as usize;
                let mut step_errors = Vec::with_capacity(ne.min(1024));
                for _ in 0..ne {
                    step_errors.push(match get_u8(&mut cur)? { 0 => None, 1 => Some(HranaError { code: get_str(&mut cur)?, message: get_str(&mut cur)? }), _ => return Err("bad se".into()) });
                }
                StreamResult::Ok { response: StreamResp::Batch { result: BatchResult { step_results, step_errors } } }
            }
            4 => {
                let np = get_varint(&mut cur)? as usize;
                let mut params = Vec::with_capacity(np.min(1024));
                for _ in 0..np { params.push(DescribeParam { name: get_opt_str(&mut cur)? }); }
                let nc = get_varint(&mut cur)? as usize;
                let mut cols = Vec::with_capacity(nc.min(1024));
                for _ in 0..nc { cols.push(ColMetaResp { name: get_opt_str(&mut cur)?, decltype: get_opt_str(&mut cur)? }); }
                let flags = get_u8(&mut cur)?;
                StreamResult::Ok { response: StreamResp::Describe { result: DescribeResult { params, cols, is_explain: (flags & 1) != 0, is_readonly: (flags & 2) != 0 } } }
            }
            5 => StreamResult::Ok { response: StreamResp::StoreSql },
            6 => StreamResult::Ok { response: StreamResp::CloseSql },
            7 => StreamResult::Ok { response: StreamResp::GetAutocommit { is_autocommit: get_u8(&mut cur)? != 0 } },
            _ => return Err("bad StreamResult tag".into()),
        };
        results.push(item);
    }
    Ok(PipelineResp { baton, base_url, results })
}
