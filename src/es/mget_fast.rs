//! Hardened ES `_mget` endpoint (`32-1`, ready for grouped `multi_get` in `33-1`):
//! Enforces `MAX_MGET_DOCS = 10_000`, validates `_index`/`_id`, and supports
//! request-level & per-doc `_source` / `_source_includes` / `_source_excludes`.

use serde_json::{json, Map, Value};

use crate::state::Shared;

use super::aliases;
use super::dsl::SourceFilter;
use super::reply::{self, Reply};
use super::source;
use super::write;

pub const MAX_MGET_DOCS: usize = 10_000;
const MAX_INDEX_LEN: usize = 255;
const MAX_ID_LEN: usize = 512;

struct MgetItem {
    index: String,
    id: String,
    source_filter: SourceFilter,
}

fn valid_mget_index(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_INDEX_LEN
        && !s.starts_with('_')
        && !s.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'/')
}

fn valid_mget_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID_LEN
        && !s.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'/')
}

fn parse_str_list(v: &Value, field: &str) -> Result<Vec<String>, Reply> {
    match v {
        Value::String(s) => Ok(vec![s.clone()]),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(reply::error(400, "parsing_exception", &format!("[{field}] entries must be strings")));
                };
                out.push(s.to_string());
            }
            Ok(out)
        }
        _ => Err(reply::error(400, "parsing_exception", &format!("[{field}] must be string or string array"))),
    }
}

fn parse_source_override(obj: &Map<String, Value>, base: &SourceFilter) -> Result<SourceFilter, Reply> {
    let has_any = obj.contains_key("_source")
        || obj.contains_key("_source_includes")
        || obj.contains_key("_source_excludes");
    if !has_any {
        return Ok(base.clone());
    }
    let mut f = SourceFilter::default();
    if let Some(sv) = obj.get("_source") {
        match sv {
            Value::Bool(false) => f.disabled = true,
            Value::Bool(true) => f.disabled = false,
            Value::String(s) => f.includes.push(s.clone()),
            Value::Array(_) => f.includes.extend(parse_str_list(sv, "_source")?),
            Value::Object(m) => {
                if let Some(inc) = m.get("includes") {
                    f.includes.extend(parse_str_list(inc, "_source.includes")?);
                }
                if let Some(exc) = m.get("excludes") {
                    f.excludes.extend(parse_str_list(exc, "_source.excludes")?);
                }
            }
            _ => return Err(reply::error(400, "parsing_exception", "invalid [_source] parameter")),
        }
    }
    if let Some(inc) = obj.get("_source_includes") {
        f.includes.extend(parse_str_list(inc, "_source_includes")?);
    }
    if let Some(exc) = obj.get("_source_excludes") {
        f.excludes.extend(parse_str_list(exc, "_source_excludes")?);
    }
    Ok(f)
}

/// `POST /_mget` and `POST /{index}/_mget`.
pub fn mget_endpoint(shared: &Shared, default_index: Option<&str>, body: &[u8]) -> Reply {
    let val: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return reply::error(400, "x_content_parse_exception", "malformed JSON body"),
    };
    let Some(root_obj) = val.as_object() else {
        return reply::error(400, "x_content_parse_exception", "mget body must be a JSON object");
    };
    let top_sf = match parse_source_override(root_obj, &SourceFilter::default()) {
        Ok(sf) => sf,
        Err(rep) => return rep,
    };
    let mut requests: Vec<MgetItem> = Vec::new();
    if let Some(docs) = root_obj.get("docs").and_then(Value::as_array) {
        if docs.len() > MAX_MGET_DOCS {
            return reply::error(
                400,
                "illegal_argument_exception",
                &format!("[_mget] exceeds maximum allowed docs ({MAX_MGET_DOCS})"),
            );
        }
        requests.reserve(docs.len());
        for item in docs {
            let Some(o) = item.as_object() else {
                return reply::error(400, "parsing_exception", "[docs] entry must be an object");
            };
            let idx = o.get("_index").and_then(Value::as_str).or(default_index).unwrap_or("");
            let Some(id) = o.get("_id").and_then(Value::as_str) else {
                return reply::error(400, "action_request_validation_exception", "missing [_id]");
            };
            if idx.is_empty() {
                return reply::error(400, "action_request_validation_exception", "missing [_index]");
            }
            if !valid_mget_index(idx) {
                return reply::error(400, "invalid_index_name_exception", &format!("invalid index name [{idx}]"));
            }
            if !valid_mget_id(id) {
                return reply::error(400, "illegal_argument_exception", &format!("invalid document id [{id}]"));
            }
            let sf = match parse_source_override(o, &top_sf) {
                Ok(sf) => sf,
                Err(rep) => return rep,
            };
            requests.push(MgetItem { index: idx.to_string(), id: id.to_string(), source_filter: sf });
        }
    } else if let Some(ids) = root_obj.get("ids").and_then(Value::as_array) {
        let Some(idx) = default_index else {
            return reply::error(400, "action_request_validation_exception", "[_mget] with [ids] requires an index in the URL");
        };
        if !valid_mget_index(idx) {
            return reply::error(400, "invalid_index_name_exception", &format!("invalid index name [{idx}]"));
        }
        if ids.len() > MAX_MGET_DOCS {
            return reply::error(
                400,
                "illegal_argument_exception",
                &format!("[_mget] exceeds maximum allowed ids ({MAX_MGET_DOCS})"),
            );
        }
        requests.reserve(ids.len());
        for id in ids {
            let Some(s) = id.as_str() else {
                return reply::error(400, "parsing_exception", "[ids] entries must be strings");
            };
            if !valid_mget_id(s) {
                return reply::error(400, "illegal_argument_exception", &format!("invalid document id [{s}]"));
            }
            requests.push(MgetItem { index: idx.to_string(), id: s.to_string(), source_filter: top_sf.clone() });
        }
    } else {
        return reply::error(400, "action_request_validation_exception", "[_mget] requires [docs] or [ids]");
    }

    let mut out = Vec::with_capacity(requests.len());
    for req in requests {
        let target = aliases::resolve_one(shared, &req.index);
        match write::get_doc(shared, &target, &req.id) {
            Ok(Some((_, rec))) => {
                if req.source_filter.disabled {
                    out.push(json!({"_index": target, "_id": req.id, "_version": 1, "found": true}));
                } else {
                    let src: Value = serde_json::from_slice(&rec.doc).unwrap_or(Value::Null);
                    let shaped = source::filter_source(&src, &req.source_filter);
                    out.push(json!({
                        "_index": target, "_id": req.id, "_version": 1, "found": true, "_source": shaped,
                    }));
                }
            }
            Ok(None) => out.push(json!({"_index": target, "_id": req.id, "found": false})),
            Err(e) => out.push(json!({
                "_index": target, "_id": req.id,
                "error": {"type": e.es_type, "reason": e.reason},
            })),
        }
    }
    reply::json(200, json!({"docs": out}))
}
