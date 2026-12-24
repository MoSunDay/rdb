//! `json_each(doc[, path])` Table-Valued Function and O(1) HashSet `IN`/`NOT IN`
//! membership evaluator with strict SQL NULL three-valued logic (`03-3`).

use std::collections::HashSet;

use serde_json::Value as JVal;

use crate::sql::exec::expr::{eq_values, eval};
use crate::sql::exec::func::json_path::{
    json_to_sql_unwrapped, json_type_name, lookup_path, parse_doc_arg, parse_path,
};
use crate::sql::exec::scan::{FromScope, ScopeSide, Source};
use crate::sql::parse::ast::Expr;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{SqlType, Value};

/// Materialize a table-valued function in a `FROM` clause (`json_each(doc[, path])`).
pub(crate) fn materialize_tvf(
    shared: &crate::state::Shared,
    txn: Option<&crate::sql::tx::Txn>,
    name: &str,
    args: &[Expr],
    alias: Option<&str>,
) -> SqlResult<Source> {
    if name.eq_ignore_ascii_case("pragma_table_info") {
        return materialize_pragma_table_info(shared, txn, args, alias);
    }
    if !name.eq_ignore_ascii_case("json_each") {
        return Err(SqlError::unsupported(format!(
            "table-valued function '{name}' (supported: json_each, pragma_table_info)"
        )));
    }
    if !(1..=2).contains(&args.len()) {
        return Err(crate::sql::exec::func::wrong_param_count("json_each"));
    }
    let empty_scope = FromScope::default();
    let doc_val = eval(&args[0], &empty_scope, &[])?;
    let path_str = if args.len() == 2 {
        match eval(&args[1], &empty_scope, &[])? {
            Value::Null => return Ok(empty_json_each_source(alias)),
            Value::Str(s) => Some(s),
            other => {
                return Err(SqlError::new(
                    ErrorCode::WrongValue,
                    format!("json_each path must be text, got {other:?}"),
                ));
            }
        }
    } else {
        None
    };

    let Some(doc) = parse_doc_arg(&doc_val)? else {
        return Ok(empty_json_each_source(alias));
    };
    let (base_path, target) = match path_str {
        Some(p) => {
            let steps = parse_path(&p)?;
            match lookup_path(&doc, &steps) {
                Some(t) => (p, t),
                None => return Ok(empty_json_each_source(alias)),
            }
        }
        None => ("$".to_string(), &doc),
    };

    let mut rows = Vec::new();
    match target {
        JVal::Array(arr) => {
            for (idx, item) in arr.iter().enumerate() {
                let fullkey = format!("{base_path}[{idx}]");
                rows.push(build_tvf_row(
                    Value::Int(idx as i64),
                    item,
                    (idx + 1) as i64,
                    fullkey,
                    &base_path,
                ));
            }
        }
        JVal::Object(map) => {
            for (seq, (k, item)) in map.iter().enumerate() {
                let fullkey = format!("{base_path}.{k}");
                rows.push(build_tvf_row(
                    Value::Str(k.clone()),
                    item,
                    (seq + 1) as i64,
                    fullkey,
                    &base_path,
                ));
            }
        }
        scalar => {
            rows.push(build_tvf_row(
                Value::Null,
                scalar,
                1,
                base_path.clone(),
                &base_path,
            ));
        }
    }

    Ok(Source {
        scope: json_each_scope(alias),
        rows,
    })
}

fn build_tvf_row(key: Value, item: &JVal, id: i64, fullkey: String, path: &str) -> Vec<Value> {
    let val = json_to_sql_unwrapped(item);
    let ty = Value::Str(json_type_name(item).to_string());
    let atom = match item {
        JVal::Array(_) | JVal::Object(_) => Value::Null,
        _ => val.clone(),
    };
    vec![
        key,
        val,
        ty,
        atom,
        Value::Int(id),
        Value::Null,
        Value::Str(fullkey),
        Value::Str(path.to_string()),
    ]
}

fn json_each_scope(alias: Option<&str>) -> FromScope {
    let qualifier = alias.unwrap_or("json_each").to_string();
    let side = ScopeSide {
        qualifier,
        table: "json_each".to_string(),
        columns: vec![
            "key".into(),
            "value".into(),
            "type".into(),
            "atom".into(),
            "id".into(),
            "parent".into(),
            "fullkey".into(),
            "path".into(),
        ],
        types: vec![
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::Int,
            SqlType::Int,
            SqlType::VarChar,
            SqlType::VarChar,
        ],
        nullable: vec![true, true, false, true, false, true, false, false],
        key_pos: Vec::new(),
        offset: 0,
    };
    FromScope { sides: vec![side] }
}

fn empty_json_each_source(alias: Option<&str>) -> Source {
    Source {
        scope: json_each_scope(alias),
        rows: Vec::new(),
    }
}

/// Pre-indexed HashSet for O(1) `IN` / `NOT IN` evaluation over large literal
/// or materialized subquery lists (`IN (SELECT value FROM json_each(?))`),
/// strictly preserving SQL NULL three-valued logic and cross-type numeric equality.
#[derive(Debug, Clone, PartialEq)]
pub struct InHashSet {
    ints: HashSet<i64>,
    strs: HashSet<String>,
    bools: HashSet<bool>,
    bytes: HashSet<Vec<u8>>,
    /// Values requiring cross-type / non-hash comparison (Double/Decimal/Date/Vector).
    fallback: Vec<Value>,
    has_null: bool,
}

/// Build an [`InHashSet`] once when an uncorrelated `IN` subquery materializes.
pub fn build_in_hash_set(values: &[Value]) -> InHashSet {
    let mut ints = HashSet::new();
    let mut strs = HashSet::new();
    let mut bools = HashSet::new();
    let mut bytes = HashSet::new();
    let mut fallback = Vec::new();
    let mut has_null = false;
    for v in values {
        match v {
            Value::Null => has_null = true,
            Value::Int(i) => {
                ints.insert(*i);
            }
            Value::Str(s) => {
                strs.insert(s.clone());
            }
            Value::Bool(b) => {
                bools.insert(*b);
            }
            Value::Bytes(b) => {
                bytes.insert(b.clone());
            }
            other => fallback.push(other.clone()),
        }
    }
    InHashSet {
        ints,
        strs,
        bools,
        bytes,
        fallback,
        has_null,
    }
}

/// Evaluate `v [NOT] IN set` in O(1) average time, preserving SQL NULL three-valued logic:
/// - `NULL IN (...)` / `NULL NOT IN (...)` -> `NULL`
/// - match found -> `Bool(!negated)` (short-circuits even when `has_null`)
/// - no match + `has_null` -> `NULL`
/// - no match + no NULL -> `Bool(negated)`
pub(crate) fn eval_in_hash_set(v: &Value, set: &InHashSet, negated: bool) -> SqlResult<Value> {
    if matches!(v, Value::Null) {
        return Ok(Value::Null);
    }
    let fast_hit = match v {
        Value::Int(i) => set.ints.contains(i),
        Value::Str(s) => set.strs.contains(s),
        Value::Bool(b) => set.bools.contains(b),
        Value::Bytes(b) => set.bytes.contains(b),
        _ => false,
    };
    if fast_hit {
        return Ok(Value::Bool(!negated));
    }
    // Cross-type fallback (e.g. Int vs Double/Bool or Str vs Bytes).
    for item in &set.fallback {
        if eq_values(v, item)? {
            return Ok(Value::Bool(!negated));
        }
    }
    if matches!(v, Value::Double(_) | Value::Decimal(_, _) | Value::Bool(_)) && !set.ints.is_empty()
    {
        for &i in &set.ints {
            if eq_values(v, &Value::Int(i))? {
                return Ok(Value::Bool(!negated));
            }
        }
    }
    if matches!(v, Value::Int(_)) && !set.bools.is_empty() {
        for &b in &set.bools {
            if eq_values(v, &Value::Bool(b))? {
                return Ok(Value::Bool(!negated));
            }
        }
    }
    if set.has_null {
        return Ok(Value::Null);
    }
    Ok(Value::Bool(negated))
}

fn materialize_pragma_table_info(
    shared: &crate::state::Shared,
    txn: Option<&crate::sql::tx::Txn>,
    args: &[Expr],
    alias: Option<&str>,
) -> SqlResult<Source> {
    if args.len() != 1 {
        return Err(crate::sql::exec::func::wrong_param_count(
            "pragma_table_info",
        ));
    }
    let empty_scope = FromScope::default();
    let table_name = match eval(&args[0], &empty_scope, &[])? {
        Value::Str(s) => s,
        other => {
            return Err(SqlError::new(
                ErrorCode::WrongValue,
                format!("pragma_table_info table must be text, got {other:?}"),
            ));
        }
    };
    let out = crate::sql::exec::pragma_meta::pragma_table_info(
        shared,
        txn,
        Some(&Value::Str(table_name)),
    )?;
    let rows = match out {
        crate::sql::exec::ExecOutcome::Rows { rows, .. } => rows,
        _ => Vec::new(),
    };
    let qualifier = alias.unwrap_or("pragma_table_info").to_string();
    let scope = FromScope {
        sides: vec![ScopeSide {
            qualifier,
            table: "pragma_table_info".to_string(),
            columns: vec![
                "cid".into(),
                "name".into(),
                "type".into(),
                "notnull".into(),
                "dflt_value".into(),
                "pk".into(),
            ],
            types: vec![
                SqlType::Int,
                SqlType::VarChar,
                SqlType::VarChar,
                SqlType::Int,
                SqlType::VarChar,
                SqlType::Int,
            ],
            nullable: vec![false, false, false, false, true, false],
            key_pos: Vec::new(),
            offset: 0,
        }],
    };
    Ok(Source { scope, rows })
}
