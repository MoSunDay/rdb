//! SQLite JSON1 scalar function family (`03-3`):
//! `json`, `json_extract`, `json_type`, `json_valid`, `json_object`,
//! `json_array`, `json_set`, `json_remove`, `json_array_length`,
//! plus `->` (`json_arrow`) and `->>` (`json_arrow_text`).

use serde_json::{Map, Value as JVal};

use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::Value;

use super::json_path::{
    check_depth, json_to_sql_unwrapped, json_type_name, lookup_path, parse_doc_arg,
    parse_json_checked, parse_path, remove_path, set_path, sql_to_json,
};
use super::wrong_param_count;

/// Evaluate one JSON scalar function; `None` if `name` is not in this family.
pub(crate) fn eval(name: &str, args: &[Value]) -> Option<SqlResult<Value>> {
    match name {
        "json" => Some(fn_json(args)),
        "json_valid" => Some(fn_json_valid(args)),
        "json_type" => Some(fn_json_type(args)),
        "json_extract" => Some(fn_json_extract(args)),
        "json_arrow" => Some(fn_json_arrow(args, false)),
        "json_arrow_text" => Some(fn_json_arrow(args, true)),
        "json_object" => Some(fn_json_object(args)),
        "json_array" => Some(fn_json_array(args)),
        "json_set" => Some(fn_json_set(args)),
        "json_remove" => Some(fn_json_remove(args)),
        "json_array_length" => Some(fn_json_array_length(args)),
        _ => None,
    }
}

fn path_arg(v: &Value) -> SqlResult<Option<String>> {
    match v {
        Value::Null => Ok(None),
        Value::Str(s) => Ok(Some(s.clone())),
        Value::Int(i) => Ok(Some(format!("$[{i}]"))),
        other => Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("JSON path must be text or integer, got {other:?}"),
        )),
    }
}

fn normalize_arrow_path(v: &Value) -> SqlResult<Option<String>> {
    match v {
        Value::Null => Ok(None),
        Value::Int(i) => Ok(Some(format!("$[{i}]"))),
        Value::Str(s) => {
            if s.starts_with('$') {
                Ok(Some(s.clone()))
            } else {
                Ok(Some(format!("$.\"{s}\"")))
            }
        }
        other => Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("JSON arrow path must be text or integer, got {other:?}"),
        )),
    }
}

fn fn_json(args: &[Value]) -> SqlResult<Value> {
    if args.len() != 1 {
        return Err(wrong_param_count("json"));
    }
    Ok(match parse_doc_arg(&args[0])? {
        None => Value::Null,
        Some(v) => Value::Str(v.to_string()),
    })
}

fn fn_json_valid(args: &[Value]) -> SqlResult<Value> {
    if args.len() != 1 {
        return Err(wrong_param_count("json_valid"));
    }
    match &args[0] {
        Value::Null => Ok(Value::Null),
        Value::Str(s) => Ok(Value::Int(i64::from(parse_json_checked(s).is_ok()))),
        Value::Bytes(b) => {
            let ok = std::str::from_utf8(b)
                .ok()
                .is_some_and(|s| parse_json_checked(s).is_ok());
            Ok(Value::Int(i64::from(ok)))
        }
        _ => Ok(Value::Int(0)),
    }
}

fn fn_json_type(args: &[Value]) -> SqlResult<Value> {
    if !(1..=2).contains(&args.len()) {
        return Err(wrong_param_count("json_type"));
    }
    let Some(doc) = parse_doc_arg(&args[0])? else {
        return Ok(Value::Null);
    };
    let target = if args.len() == 2 {
        let Some(p) = path_arg(&args[1])? else {
            return Ok(Value::Null);
        };
        let steps = parse_path(&p)?;
        match lookup_path(&doc, &steps) {
            Some(v) => v,
            None => return Ok(Value::Null),
        }
    } else {
        &doc
    };
    Ok(Value::Str(json_type_name(target).to_string()))
}

fn fn_json_extract(args: &[Value]) -> SqlResult<Value> {
    if args.len() < 2 {
        return Err(wrong_param_count("json_extract"));
    }
    let Some(doc) = parse_doc_arg(&args[0])? else {
        return Ok(Value::Null);
    };
    if args.len() == 2 {
        let Some(p) = path_arg(&args[1])? else {
            return Ok(Value::Null);
        };
        let steps = parse_path(&p)?;
        return Ok(match lookup_path(&doc, &steps) {
            Some(v) => json_to_sql_unwrapped(v),
            None => Value::Null,
        });
    }
    let mut out = Vec::with_capacity(args.len() - 1);
    for a in &args[1..] {
        match path_arg(a)? {
            None => out.push(JVal::Null),
            Some(p) => {
                let steps = parse_path(&p)?;
                out.push(lookup_path(&doc, &steps).cloned().unwrap_or(JVal::Null));
            }
        }
    }
    Ok(Value::Str(JVal::Array(out).to_string()))
}

fn fn_json_arrow(args: &[Value], unwrap_text: bool) -> SqlResult<Value> {
    if args.len() != 2 {
        return Err(wrong_param_count(if unwrap_text { "->>" } else { "->" }));
    }
    let Some(doc) = parse_doc_arg(&args[0])? else {
        return Ok(Value::Null);
    };
    let Some(p) = normalize_arrow_path(&args[1])? else {
        return Ok(Value::Null);
    };
    let steps = parse_path(&p)?;
    Ok(match lookup_path(&doc, &steps) {
        None => Value::Null,
        Some(v) if unwrap_text => json_to_sql_unwrapped(v),
        Some(v) => Value::Str(v.to_string()),
    })
}

fn fn_json_object(args: &[Value]) -> SqlResult<Value> {
    if !args.len().is_multiple_of(2) {
        return Err(wrong_param_count("json_object"));
    }
    let mut map = Map::with_capacity(args.len() / 2);
    for pair in args.as_chunks::<2>().0 {
        if matches!(pair[0], Value::Null) {
            return Err(SqlError::new(
                ErrorCode::WrongValue,
                "json_object() labels must be non-NULL text",
            ));
        }
        let k = crate::sql::exec::func::value_text(&pair[0])?;
        map.insert(k, sql_to_json(&pair[1]));
    }
    Ok(Value::Str(JVal::Object(map).to_string()))
}

fn fn_json_array(args: &[Value]) -> SqlResult<Value> {
    let arr: Vec<JVal> = args.iter().map(sql_to_json).collect();
    Ok(Value::Str(JVal::Array(arr).to_string()))
}

fn fn_json_set(args: &[Value]) -> SqlResult<Value> {
    if args.is_empty() || !(args.len() - 1).is_multiple_of(2) {
        return Err(wrong_param_count("json_set"));
    }
    let Some(mut doc) = parse_doc_arg(&args[0])? else {
        return Ok(Value::Null);
    };
    for pair in args[1..].as_chunks::<2>().0 {
        let Some(p) = path_arg(&pair[0])? else {
            continue;
        };
        let steps = parse_path(&p)?;
        set_path(&mut doc, &steps, sql_to_json(&pair[1]))?;
    }
    check_depth(&doc, 0)?;
    Ok(Value::Str(doc.to_string()))
}

fn fn_json_remove(args: &[Value]) -> SqlResult<Value> {
    if args.is_empty() {
        return Err(wrong_param_count("json_remove"));
    }
    let Some(mut doc) = parse_doc_arg(&args[0])? else {
        return Ok(Value::Null);
    };
    for a in &args[1..] {
        let Some(p) = path_arg(a)? else {
            return Ok(Value::Null);
        };
        let steps = parse_path(&p)?;
        remove_path(&mut doc, &steps);
    }
    Ok(Value::Str(doc.to_string()))
}

fn fn_json_array_length(args: &[Value]) -> SqlResult<Value> {
    if !(1..=2).contains(&args.len()) {
        return Err(wrong_param_count("json_array_length"));
    }
    let Some(doc) = parse_doc_arg(&args[0])? else {
        return Ok(Value::Null);
    };
    let target = if args.len() == 2 {
        let Some(p) = path_arg(&args[1])? else {
            return Ok(Value::Null);
        };
        let steps = parse_path(&p)?;
        match lookup_path(&doc, &steps) {
            Some(v) => v,
            None => return Ok(Value::Null),
        }
    } else {
        &doc
    };
    Ok(match target {
        JVal::Array(arr) => Value::Int(arr.len() as i64),
        _ => Value::Int(0),
    })
}
