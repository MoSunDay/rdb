//! JSON parsing, depth guard (`MAX_JSON_DEPTH = 128`), JSONPath lookup/mutation,
//! and SQL <-> JSON value conversion shared by `func::json` and `exec::tvf_json` (`03-3`).

use serde_json::{Map, Number, Value as JVal};

use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::Value;

pub(crate) const MAX_JSON_DEPTH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathStep {
    Key(String),
    Index(isize), // negative = from end (`$[#-1]`)
}

/// Parse JSON text enforcing `MAX_JSON_DEPTH`.
pub(crate) fn parse_json_checked(raw: &str) -> SqlResult<JVal> {
    let v: JVal = serde_json::from_str(raw).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("recursion limit") {
            SqlError::new(
                ErrorCode::WrongValue,
                format!("JSON nesting depth exceeds limit ({MAX_JSON_DEPTH})"),
            )
        } else {
            SqlError::new(ErrorCode::WrongValue, format!("malformed JSON: {msg}"))
        }
    })?;
    check_depth(&v, 0)?;
    Ok(v)
}

pub(crate) fn check_depth(v: &JVal, depth: usize) -> SqlResult<()> {
    if depth > MAX_JSON_DEPTH {
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("JSON nesting depth exceeds limit ({MAX_JSON_DEPTH})"),
        ));
    }
    match v {
        JVal::Array(arr) => {
            for item in arr {
                check_depth(item, depth + 1)?;
            }
        }
        JVal::Object(map) => {
            for val in map.values() {
                check_depth(val, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Convert a SQL value representing a JSON document into a `serde_json::Value`.
pub(crate) fn parse_doc_arg(v: &Value) -> SqlResult<Option<JVal>> {
    match v {
        Value::Null => Ok(None),
        Value::Str(s) => Ok(Some(parse_json_checked(s)?)),
        Value::Bytes(b) => {
            let s = std::str::from_utf8(b).map_err(|_| {
                SqlError::new(ErrorCode::WrongValue, "JSON blob is not valid UTF-8")
            })?;
            Ok(Some(parse_json_checked(s)?))
        }
        other => Ok(Some(sql_to_json(other))),
    }
}

/// Convert a SQL `Value` into a JSON value for `json_object`/`json_array`/`json_set`.
pub(crate) fn sql_to_json(v: &Value) -> JVal {
    match v {
        Value::Null => JVal::Null,
        Value::Bool(b) => JVal::Bool(*b),
        Value::Int(i) => JVal::Number(Number::from(*i)),
        Value::Double(d) => Number::from_f64(*d).map_or(JVal::Null, JVal::Number),
        Value::Decimal(m, s) => {
            let txt = crate::sql::storage::schema::format_decimal(*m, *s);
            txt.parse::<f64>()
                .ok()
                .and_then(Number::from_f64)
                .map_or(JVal::String(txt), JVal::Number)
        }
        Value::Str(s) => JVal::String(s.clone()),
        Value::Bytes(b) => JVal::String(String::from_utf8_lossy(b).into_owned()),
        Value::Date(d) => JVal::String(crate::sql::temporal::format_date(*d)),
        Value::DateTime(us) => JVal::String(crate::sql::temporal::format_datetime(*us)),
        Value::Vector(vec) => JVal::String(crate::sql::storage::vector::format_vector(vec)),
    }
}

/// Unwrap a JSON value to a SQLite-compatible SQL `Value`.
pub(crate) fn json_to_sql_unwrapped(v: &JVal) -> Value {
    match v {
        JVal::Null => Value::Null,
        JVal::Bool(b) => Value::Int(i64::from(*b)),
        JVal::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(u) = n.as_u64().and_then(|x| i64::try_from(x).ok()) {
                Value::Int(u)
            } else if let Some(f) = n.as_f64() {
                Value::Double(f)
            } else {
                Value::Str(n.to_string())
            }
        }
        JVal::String(s) => Value::Str(s.clone()),
        JVal::Array(_) | JVal::Object(_) => Value::Str(v.to_string()),
    }
}

/// SQLite `json_type` string name for one JSON value.
pub(crate) fn json_type_name(v: &JVal) -> &'static str {
    match v {
        JVal::Null => "null",
        JVal::Bool(true) => "true",
        JVal::Bool(false) => "false",
        JVal::Number(n) if n.is_i64() || n.is_u64() => "integer",
        JVal::Number(_) => "real",
        JVal::String(_) => "text",
        JVal::Array(_) => "array",
        JVal::Object(_) => "object",
    }
}

/// Parse a SQLite JSONPath (`$`, `$.a.b[0]`, `$."k.1"[#-1]`).
pub(crate) fn parse_path(path: &str) -> SqlResult<Vec<PathStep>> {
    let bytes = path.as_bytes();
    if bytes.first() != Some(&b'$') {
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("bad JSON path: '{path}' (must start with '$')"),
        ));
    }
    let mut steps = Vec::new();
    let mut i = 1;
    while i < bytes.len() {
        if steps.len() >= MAX_JSON_DEPTH {
            return Err(SqlError::new(ErrorCode::WrongValue, "JSON path too deep"));
        }
        match bytes[i] {
            b'.' => {
                i += 1;
                if i < bytes.len() && bytes[i] == b'"' {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'"' {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err(SqlError::new(
                            ErrorCode::WrongValue,
                            format!("unclosed quote in JSON path '{path}'"),
                        ));
                    }
                    steps.push(PathStep::Key(path[start..i].to_string()));
                    i += 1;
                } else {
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                        i += 1;
                    }
                    if i == start {
                        return Err(SqlError::new(
                            ErrorCode::WrongValue,
                            format!("empty key in JSON path '{path}'"),
                        ));
                    }
                    steps.push(PathStep::Key(path[start..i].to_string()));
                }
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(SqlError::new(
                        ErrorCode::WrongValue,
                        format!("unclosed '[' in JSON path '{path}'"),
                    ));
                }
                let inner = &path[start..i];
                i += 1;
                if let Some(rest) = inner.strip_prefix("#-") {
                    let off: isize = rest.parse().map_err(|_| {
                        SqlError::new(
                            ErrorCode::WrongValue,
                            format!("bad array index '[{inner}]'"),
                        )
                    })?;
                    steps.push(PathStep::Index(-off));
                } else {
                    let idx: isize = inner.parse().map_err(|_| {
                        SqlError::new(
                            ErrorCode::WrongValue,
                            format!("bad array index '[{inner}]'"),
                        )
                    })?;
                    if idx < 0 {
                        return Err(SqlError::new(
                            ErrorCode::WrongValue,
                            format!("negative array index '[{inner}]'"),
                        ));
                    }
                    steps.push(PathStep::Index(idx));
                }
            }
            _ => {
                return Err(SqlError::new(
                    ErrorCode::WrongValue,
                    format!("unexpected token in JSON path '{path}' at byte {i}"),
                ));
            }
        }
    }
    Ok(steps)
}

/// Resolve `steps` inside `root`, returning `None` if any step misses.
pub(crate) fn lookup_path<'a>(mut cur: &'a JVal, steps: &[PathStep]) -> Option<&'a JVal> {
    for step in steps {
        match (cur, step) {
            (JVal::Object(map), PathStep::Key(k)) => cur = map.get(k)?,
            (JVal::Array(arr), PathStep::Index(idx)) => {
                let pos = resolve_array_pos(arr.len(), *idx)?;
                cur = arr.get(pos)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

pub(crate) fn set_path(cur: &mut JVal, steps: &[PathStep], val: JVal) -> SqlResult<()> {
    let Some((first, rest)) = steps.split_first() else {
        *cur = val;
        return Ok(());
    };
    match (cur, first) {
        (JVal::Object(map), PathStep::Key(k)) => {
            if rest.is_empty() {
                map.insert(k.clone(), val);
            } else {
                let entry = map.entry(k.clone()).or_insert_with(|| {
                    if matches!(rest.first(), Some(PathStep::Key(_))) {
                        JVal::Object(Map::new())
                    } else {
                        JVal::Null
                    }
                });
                set_path(entry, rest, val)?;
            }
        }
        (JVal::Array(arr), PathStep::Index(idx)) => {
            if let Some(pos) = resolve_array_pos(arr.len(), *idx) {
                if let Some(slot) = arr.get_mut(pos) {
                    set_path(slot, rest, val)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn remove_path(cur: &mut JVal, steps: &[PathStep]) {
    let Some((first, rest)) = steps.split_first() else {
        return;
    };
    match (cur, first) {
        (JVal::Object(map), PathStep::Key(k)) => {
            if rest.is_empty() {
                map.remove(k);
            } else if let Some(child) = map.get_mut(k) {
                remove_path(child, rest);
            }
        }
        (JVal::Array(arr), PathStep::Index(idx)) => {
            if let Some(pos) = resolve_array_pos(arr.len(), *idx) {
                if pos < arr.len() {
                    if rest.is_empty() {
                        arr.remove(pos);
                    } else {
                        remove_path(&mut arr[pos], rest);
                    }
                }
            }
        }
        _ => {}
    }
}

fn resolve_array_pos(len: usize, idx: isize) -> Option<usize> {
    if idx < 0 {
        len.checked_sub(idx.unsigned_abs())
    } else {
        Some(idx as usize)
    }
}
