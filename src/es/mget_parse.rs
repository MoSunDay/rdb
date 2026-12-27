//! Request parsers & validators for ES `_mget` (`32-1` hardening + `33-1` zero-`Value` fast path).

use serde_json::{Map, Value};

use super::super::dsl::SourceFilter;
use super::super::reply::{self, Reply};

pub const MAX_MGET_DOCS: usize = 10_000;
const MAX_INDEX_LEN: usize = 255;
const MAX_ID_LEN: usize = 512;

pub(super) struct MgetItem {
    pub index: String,
    pub id: String,
    pub source_filter: SourceFilter,
}

#[inline]
pub(super) fn valid_mget_index(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_INDEX_LEN
        && !s.starts_with('_')
        && !s.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'/')
}

#[inline]
pub(super) fn valid_mget_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID_LEN
        && !s.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'/')
}

#[inline]
fn skip_ws(b: &[u8], mut p: usize) -> usize {
    while p < b.len() && matches!(b[p], b' ' | b'\t' | b'\r' | b'\n') {
        p += 1;
    }
    p
}

#[inline]
fn take_plain_str<'a>(s: &'a str, b: &[u8], mut p: usize) -> Option<(&'a str, usize)> {
    p = skip_ws(b, p);
    if p >= b.len() || b[p] != b'"' {
        return None;
    }
    let start = p + 1;
    let mut i = start;
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            return Some((&s[start..i], i + 1));
        }
        if c == b'\\' || c < 0x20 {
            return None;
        }
        i += 1;
    }
    None
}

/// Zero-`Value` fast parser for unfiltered `{"ids":[...]}` and `{"docs":[{"_index":..,"_id":..}]}`.
/// Returns `None` to fall back to `parse_requests_full` on `_source*` overrides or escapes.
pub(super) fn try_parse_fast<'a>(
    default_index: Option<&'a str>,
    body: &'a [u8],
) -> Option<Result<Vec<(&'a str, &'a str)>, Reply>> {
    let s = std::str::from_utf8(body).ok()?;
    let b = s.as_bytes();
    let mut p = skip_ws(b, 0);
    if p >= b.len() || b[p] != b'{' {
        return None;
    }
    let (top_key, next_p) = take_plain_str(s, b, p + 1)?;
    p = skip_ws(b, next_p);
    if p >= b.len() || b[p] != b':' {
        return None;
    }
    p = skip_ws(b, p + 1);
    if p >= b.len() || b[p] != b'[' {
        return None;
    }
    p = skip_ws(b, p + 1);
    let mut out: Vec<(&'a str, &'a str)> = Vec::with_capacity(64);
    if top_key == "ids" {
        let idx = default_index?;
        if !valid_mget_index(idx) {
            return Some(Err(reply::error(400, "invalid_index_name_exception", &format!("invalid index name [{idx}]"))));
        }
        if p < b.len() && b[p] == b']' {
            p = skip_ws(b, p + 1);
        } else {
            loop {
                let (id, np) = take_plain_str(s, b, p)?;
                if out.len() >= MAX_MGET_DOCS {
                    return Some(Err(reply::error(400, "illegal_argument_exception", &format!("[_mget] exceeds maximum allowed ids ({MAX_MGET_DOCS})"))));
                }
                if !valid_mget_id(id) {
                    return Some(Err(reply::error(400, "illegal_argument_exception", &format!("invalid document id [{id}]"))));
                }
                out.push((idx, id));
                p = skip_ws(b, np);
                if p < b.len() && b[p] == b',' {
                    p = skip_ws(b, p + 1);
                    continue;
                }
                if p < b.len() && b[p] == b']' {
                    p = skip_ws(b, p + 1);
                    break;
                }
                return None;
            }
        }
    } else if top_key == "docs" {
        if p < b.len() && b[p] == b']' {
            p = skip_ws(b, p + 1);
        } else {
            loop {
                if p >= b.len() || b[p] != b'{' {
                    return None;
                }
                p = skip_ws(b, p + 1);
                let mut idx_opt: Option<&'a str> = default_index;
                let mut id_opt: Option<&'a str> = None;
                if p < b.len() && b[p] == b'}' {
                    return None;
                }
                loop {
                    let (k, np) = take_plain_str(s, b, p)?;
                    p = skip_ws(b, np);
                    if p >= b.len() || b[p] != b':' {
                        return None;
                    }
                    let (v, np2) = take_plain_str(s, b, p + 1)?;
                    match k {
                        "_index" => idx_opt = Some(v),
                        "_id" => id_opt = Some(v),
                        _ => return None,
                    }
                    p = skip_ws(b, np2);
                    if p < b.len() && b[p] == b',' {
                        p = skip_ws(b, p + 1);
                        continue;
                    }
                    if p < b.len() && b[p] == b'}' {
                        p = skip_ws(b, p + 1);
                        break;
                    }
                    return None;
                }
                if out.len() >= MAX_MGET_DOCS {
                    return Some(Err(reply::error(400, "illegal_argument_exception", &format!("[_mget] exceeds maximum allowed docs ({MAX_MGET_DOCS})"))));
                }
                let idx = idx_opt?;
                let id = id_opt?;
                if !valid_mget_index(idx) {
                    return Some(Err(reply::error(400, "invalid_index_name_exception", &format!("invalid index name [{idx}]"))));
                }
                if !valid_mget_id(id) {
                    return Some(Err(reply::error(400, "illegal_argument_exception", &format!("invalid document id [{id}]"))));
                }
                out.push((idx, id));
                if p < b.len() && b[p] == b',' {
                    p = skip_ws(b, p + 1);
                    continue;
                }
                if p < b.len() && b[p] == b']' {
                    p = skip_ws(b, p + 1);
                    break;
                }
                return None;
            }
        }
    } else {
        return None;
    }
    if p < b.len() && b[p] == b'}' && skip_ws(b, p + 1) == b.len() {
        Some(Ok(out))
    } else {
        None
    }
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

pub(super) fn parse_requests_full(default_index: Option<&str>, body: &[u8]) -> Result<Vec<MgetItem>, Reply> {
    let val: Value = serde_json::from_slice(body)
        .map_err(|_| reply::error(400, "x_content_parse_exception", "malformed JSON body"))?;
    let Some(root_obj) = val.as_object() else {
        return Err(reply::error(400, "x_content_parse_exception", "mget body must be a JSON object"));
    };
    let top_sf = parse_source_override(root_obj, &SourceFilter::default())?;
    let mut requests: Vec<MgetItem> = Vec::new();
    if let Some(docs) = root_obj.get("docs").and_then(Value::as_array) {
        if docs.len() > MAX_MGET_DOCS {
            return Err(reply::error(400, "illegal_argument_exception", &format!("[_mget] exceeds maximum allowed docs ({MAX_MGET_DOCS})")));
        }
        requests.reserve(docs.len());
        for item in docs {
            let Some(o) = item.as_object() else {
                return Err(reply::error(400, "parsing_exception", "[docs] entry must be an object"));
            };
            let idx = o.get("_index").and_then(Value::as_str).or(default_index).unwrap_or("");
            let Some(id) = o.get("_id").and_then(Value::as_str) else {
                return Err(reply::error(400, "action_request_validation_exception", "missing [_id]"));
            };
            if idx.is_empty() {
                return Err(reply::error(400, "action_request_validation_exception", "missing [_index]"));
            }
            if !valid_mget_index(idx) {
                return Err(reply::error(400, "invalid_index_name_exception", &format!("invalid index name [{idx}]")));
            }
            if !valid_mget_id(id) {
                return Err(reply::error(400, "illegal_argument_exception", &format!("invalid document id [{id}]")));
            }
            let sf = parse_source_override(o, &top_sf)?;
            requests.push(MgetItem { index: idx.to_string(), id: id.to_string(), source_filter: sf });
        }
    } else if let Some(ids) = root_obj.get("ids").and_then(Value::as_array) {
        let Some(idx) = default_index else {
            return Err(reply::error(400, "action_request_validation_exception", "[_mget] with [ids] requires an index in the URL"));
        };
        if !valid_mget_index(idx) {
            return Err(reply::error(400, "invalid_index_name_exception", &format!("invalid index name [{idx}]")));
        }
        if ids.len() > MAX_MGET_DOCS {
            return Err(reply::error(400, "illegal_argument_exception", &format!("[_mget] exceeds maximum allowed ids ({MAX_MGET_DOCS})")));
        }
        requests.reserve(ids.len());
        for id in ids {
            let Some(s) = id.as_str() else {
                return Err(reply::error(400, "parsing_exception", "[ids] entries must be strings"));
            };
            if !valid_mget_id(s) {
                return Err(reply::error(400, "illegal_argument_exception", &format!("invalid document id [{s}]")));
            }
            requests.push(MgetItem { index: idx.to_string(), id: s.to_string(), source_filter: top_sf.clone() });
        }
    } else {
        return Err(reply::error(400, "action_request_validation_exception", "[_mget] requires [docs] or [ids]"));
    }
    Ok(requests)
}
