//! `_bulk` NDJSON framing + execution: action/source line pairs
//! (`index|create|delete|update`) routed op-by-op through the write
//! path -- each op latches and fsyncs independently, mirroring the
//! RESP FT.ADD granularity. COMPAT decisions: `update` is rejected
//! per-item (400, errors:true); a `delete` miss reports
//! result:"not_found" WITHOUT flipping the top-level `errors` flag
//! (ES marks only real failures); ids may be omitted for
//! index/create (server-generated).

use serde_json::Value;

use crate::state::Shared;

use super::reply::{self, BulkItemFast, Reply};
use super::write;

/// One parsed action line: action name, optional `_index` override
/// and optional `_id` ("" on index/create = auto-generate).
#[derive(Debug)]
pub struct BulkOp {
    pub action: String,
    pub index: String,
    pub id: String,
}

pub(super) const MAX_ID_LEN: usize = 512;
const MAX_INDEX_LEN: usize = 255;

/// Upper bound on parsed (action, source) pairs per `_bulk` request:
/// every op latches and fsyncs independently, so item count -- not
/// just the 64 MiB body cap -- must be bounded (each item also
/// materializes a source copy plus a reply item).
const MAX_BULK_OPS: usize = 100_000;

type BulkParseResult = Result<Vec<(BulkOp, Option<Vec<u8>>)>, String>;

/// Split an NDJSON body into (action, source) pairs. Blank lines are
/// skipped; `delete` takes no source; every other action must be
/// followed by one source line. Errors carry the 1-based line number.
pub fn parse_ndjson(body: &[u8]) -> BulkParseResult {
    let text = std::str::from_utf8(body).map_err(|_| "bulk body must be UTF-8".to_string())?;
    let mut out = Vec::new();
    let mut pending: Option<BulkOp> = None;
    for (i, raw) in text.split('\n').enumerate() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        match pending.take() {
            None => {
                let op =
                    parse_action_line(line.trim()).map_err(|e| format!("line {}: {e}", i + 1))?;
                if op.action == "delete" {
                    if out.len() >= MAX_BULK_OPS {
                        return Err(format!(
                            "bulk request exceeds the maximum allowed number of items ({MAX_BULK_OPS})"
                        ));
                    }
                    out.push((op, None));
                } else {
                    pending = Some(op);
                }
            }
            Some(op) => {
                if out.len() >= MAX_BULK_OPS {
                    return Err(format!(
                        "bulk request exceeds the maximum allowed number of items ({MAX_BULK_OPS})"
                    ));
                }
                out.push((op, Some(line.as_bytes().to_vec())));
            }
        }
    }
    if let Some(op) = pending {
        return Err(format!("missing source line for '{}' action", op.action));
    }
    Ok(out)
}

/// Zero-`Value` fast path for standard single-line bulk actions like
/// `{"index":{"_index":"i","_id":"1"}}` (`17-4`); returns `None` to fall back
/// to the full `serde_json::Value` validator on unusual/malformed inputs.
fn parse_action_line_fast(line: &str) -> Option<BulkOp> {
    let b = line.as_bytes();
    if b.len() < 8 || b[0] != b'{' || b[b.len() - 1] != b'}' || b.contains(&b'\\') {
        return None;
    }
    let s = line[1..line.len() - 1].trim();
    if !s.starts_with('"') { return None; }
    let q_end = s[1..].find('"')? + 1;
    let action = &s[1..q_end];
    if !matches!(action, "index" | "create" | "delete" | "update") {
        return None;
    }
    let rest = s[q_end + 1..].trim_start();
    let rest = rest.strip_prefix(':')?.trim();
    if !rest.starts_with('{') || !rest.ends_with('}') { return None; }
    let inner = rest[1..rest.len() - 1].trim();
    let mut index = String::new();
    let mut id = String::new();
    if !inner.is_empty() {
        for part in inner.split(',') {
            let p = part.trim();
            let (k, v) = p.split_once(':')?;
            let k = k.trim();
            let v = v.trim();
            if !(k.starts_with('"') && k.ends_with('"') && k.len() >= 2) { return None; }
            let key = &k[1..k.len() - 1];
            if v == "null" { continue; }
            if !(v.starts_with('"') && v.ends_with('"') && v.len() >= 2) { return None; }
            let val = &v[1..v.len() - 1];
            match key {
                "_index" => index = val.to_string(),
                "_id" => id = val.to_string(),
                _ => {}
            }
        }
    }
    if id.is_empty() && (action == "delete" || action == "update") {
        return None;
    }
    Some(BulkOp { action: action.to_string(), index, id })
}

/// `{"<action>": {"_index"?: s, "_id"?: s}}` -> [`BulkOp`].
fn parse_action_line(line: &str) -> Result<BulkOp, String> {
    if let Some(op) = parse_action_line_fast(line) {
        return Ok(op);
    }
    let v: Value =
        serde_json::from_str(line).map_err(|_| "malformed JSON action line".to_string())?;
    let Some(obj) = v.as_object() else {
        return Err("action line must be a JSON object".to_string());
    };
    if obj.len() != 1 {
        return Err("action line must carry exactly one action".to_string());
    }
    let Some((action, meta)) = obj.iter().next() else {
        return Err("action line must carry exactly one action".to_string());
    };
    if !matches!(action.as_str(), "index" | "create" | "delete" | "update") {
        return Err(format!("unknown bulk action '{action}'"));
    }
    let Some(meta) = meta.as_object() else {
        return Err(format!("action '{action}' metadata must be an object"));
    };
    let str_field = |k: &str| -> Result<String, String> {
        match meta.get(k) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(_) => Err(format!("action '{action}' field [{k}] must be a string")),
        }
    };
    let index = str_field("_index")?;
    let id = str_field("_id")?;
    if id.is_empty() && (action == "delete" || action == "update") {
        return Err(format!("action '{action}' requires an _id"));
    }
    Ok(BulkOp {
        action: action.clone(),
        index,
        id,
    })
}

/// Run one `_bulk` request against `default_index` (the URL's index;
/// per-op `_index` wins, both empty -> per-item validation error).
/// Never fails the whole request: per-op problems become item errors
/// and only flip the top-level `errors` flag.
pub async fn run_bulk(shared: &Shared, default_index: &str, body: &[u8]) -> Reply {
    let ops = match parse_ndjson(body) {
        Ok(ops) => ops,
        Err(e) => return reply::error(400, "illegal_argument_exception", &e),
    };
    if let Err(e) = check_cap(ops.len()) {
        return reply::error(400, "illegal_argument_exception", &e);
    }
    let mut items: Vec<BulkItemFast> = Vec::with_capacity(ops.len());
    let mut errors = false;
    let mut idx_pos = 0usize;
    while idx_pos < ops.len() {
        let first_idx = if ops[idx_pos].0.index.is_empty() {
            default_index
        } else {
            ops[idx_pos].0.index.as_str()
        };
        if valid_name(first_idx, MAX_INDEX_LEN)
            && super::bulk_batch::can_batch_action(&ops[idx_pos].0.action)
        {
            let mut run_end = idx_pos + 1;
            while run_end < ops.len() && (run_end - idx_pos) < super::bulk_batch::CHUNK_MAX {
                let cur_idx = if ops[run_end].0.index.is_empty() {
                    default_index
                } else {
                    ops[run_end].0.index.as_str()
                };
                if cur_idx == first_idx
                    && super::bulk_batch::can_batch_action(&ops[run_end].0.action)
                {
                    run_end += 1;
                } else {
                    break;
                }
            }
            if run_end - idx_pos >= 2 {
                if let Some((chunk_items, chunk_err)) =
                    super::bulk_batch::exec_chunk(shared, first_idx, &ops[idx_pos..run_end]).await
                {
                    items.extend(chunk_items);
                    errors |= chunk_err;
                    idx_pos = run_end;
                    continue;
                }
            }
        }
        let (op, source) = &ops[idx_pos];
        idx_pos += 1;
        let index = if op.index.is_empty() {
            default_index.to_string()
        } else {
            op.index.clone()
        };
        if !valid_name(&index, MAX_INDEX_LEN) {
            errors = true;
            items.push(item_err(
                &op.action,
                &index,
                &op.id,
                "invalid_index_name_exception",
                "missing or invalid index name",
            ));
            continue;
        }
        match op.action.as_str() {
            "update" => {
                let Some(src) = source.as_deref() else {
                    continue;
                };
                if !valid_name(&op.id, MAX_ID_LEN) {
                    errors = true;
                    items.push(item_err(
                        &op.action,
                        &index,
                        &op.id,
                        "illegal_argument_exception",
                        "invalid document id",
                    ));
                    continue;
                }
                match super::ops_ext::update_doc(shared, &index, &op.id, src).await {
                    Ok(true) => items.push(item_ok(&op.action, &index, &op.id, 201, "created")),
                    Ok(false) => items.push(item_ok(&op.action, &index, &op.id, 200, "updated")),
                    Err(e) => {
                        errors = true;
                        items.push(item_err_status(&op.action, &index, &op.id, e.status, &e.es_type, &e.reason));
                    }
                }
            }
            "delete" => match write::del_doc(shared, &index, &op.id).await {
                Ok(Some(())) => items.push(item_ok(&op.action, &index, &op.id, 200, "deleted")),
                Ok(None) => items.push(item_ok(&op.action, &index, &op.id, 404, "not_found")),
                Err(e) => {
                    errors = true;
                    items.push(item_err(&op.action, &index, &op.id, &e.es_type, &e.reason));
                }
            },
            act => {
                let Some(src) = source.as_deref() else {
                    continue; // parser guarantees a source for index/create
                };
                // `_id` may be omitted for index/create (server-generated); a
                // PRESENT id must be valid. The old `!valid_name(&op.id, ..)` was
                // true for every empty id, so bare `{"index":{}}` items always
                // failed with "invalid document id" and the auto_id branch below
                // was dead code.
                if !op.id.is_empty() && !valid_name(&op.id, MAX_ID_LEN) {
                    errors = true;
                    items.push(item_err(
                        &op.action,
                        &index,
                        &op.id,
                        "illegal_argument_exception",
                        "invalid document id",
                    ));
                    continue;
                }
                let (id, create_only) = if op.id.is_empty() {
                    (write::auto_id(), false)
                } else {
                    (op.id.clone(), act == "create")
                };
                match write::put_doc(shared, &index, &id, src, create_only).await {
                    Ok(true) => items.push(item_ok(&op.action, &index, &id, 201, "created")),
                    Ok(false) => items.push(item_ok(&op.action, &index, &id, 200, "updated")),
                    Err(e) => {
                        errors = true;
                        items.push(item_err(&op.action, &index, &id, &e.es_type, &e.reason));
                    }
                }
            }
        }
    }
    reply::bulk_fast(errors, &items)
}

/// Names are non-empty (when required), slash-free and length-capped.
fn valid_name(s: &str, max: usize) -> bool {
    !s.is_empty() && !s.contains('/') && s.len() <= max
}

/// Cap admission: `Err(reason)` when the parsed op count exceeds
/// [`MAX_BULK_OPS`]. Pure.
fn check_cap(n: usize) -> Result<(), String> {
    if n > MAX_BULK_OPS {
        Err(format!(
            "bulk request exceeds the maximum allowed number of items ({MAX_BULK_OPS})"
        ))
    } else {
        Ok(())
    }
}

fn item_ok(action: &str, index: &str, id: &str, status: u16, res: &'static str) -> BulkItemFast {
    BulkItemFast {
        action: action.to_string(),
        index: index.to_string(),
        id: id.to_string(),
        status,
        result: Some(res),
        err_type: None,
        err_reason: None,
    }
}

fn item_err_status(action: &str, index: &str, id: &str, status: u16, es_type: &str, reason: &str) -> BulkItemFast {
    BulkItemFast {
        action: action.to_string(),
        index: index.to_string(),
        id: id.to_string(),
        status,
        result: None,
        err_type: Some(es_type.to_string()),
        err_reason: Some(reason.to_string()),
    }
}

fn item_err(action: &str, index: &str, id: &str, es_type: &str, reason: &str) -> BulkItemFast {
    item_err_status(action, index, id, 400, es_type, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_blank_lines_and_crlf() {
        let body = b"\r\n{\"index\":{\"_index\":\"i\",\"_id\":\"1\"}}\n\n{\"a\":1}\r\n{\"delete\":{\"_index\":\"i\",\"_id\":\"2\"}}\n";
        let ops = parse_ndjson(body).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].0.action, "index");
        assert_eq!(ops[0].0.index, "i");
        assert_eq!(ops[1].0.action, "delete");
        assert!(ops[1].1.is_none());
        assert_eq!(ops[0].1.as_deref(), Some(&br#"{"a":1}"#[..]));
    }

    #[test]
    fn auto_id_index_without_id() {
        let body = b"{\"index\":{}}\n{\"a\":1}\n";
        let ops = parse_ndjson(body).unwrap();
        assert_eq!(ops[0].0.id, "");
        assert_eq!(ops[0].0.index, "");
    }

    #[test]
    fn missing_source_is_reported_with_action() {
        let err = parse_ndjson(b"{\"index\":{\"_id\":\"1\"}}\n").unwrap_err();
        assert_eq!(err, "missing source line for 'index' action");
    }

    #[test]
    fn bad_json_and_unknown_action_carry_line_numbers() {
        let err = parse_ndjson(b"{\"a\":1,\"b\":2}\n").unwrap_err();
        assert_eq!(err, "line 1: action line must carry exactly one action");
        let err =
            parse_ndjson(b"{\"index\":{\"_id\":\"1\"}}\n{}\n{\"frobnicate\":{}}\n{\"x\":1}\n")
                .unwrap_err();
        assert_eq!(err, "line 3: unknown bulk action 'frobnicate'");
        let err = parse_ndjson(b"{\"delete\":{\"_index\":\"i\"}}\n").unwrap_err();
        assert!(err.contains("requires an _id"), "{err}");
    }

    #[test]
    fn bulk_ops_cap_boundary() {
        assert!(check_cap(MAX_BULK_OPS).is_ok());
        let err = check_cap(MAX_BULK_OPS + 1).unwrap_err();
        assert!(err.contains(&format!("{MAX_BULK_OPS}")), "{err}");
    }
}
