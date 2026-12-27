//! Bool / match_phrase / prefix / query_string DSL parsers split from `es::dsl` (`26-4`).

use super::*;

pub(super) fn parse_bool(spec: &Value) -> Result<Plan, DslError> {
    let Some(obj) = spec.as_object() else {
        return Err(err(400, "parsing_exception", "[bool] must be an object"));
    };
    let mut must = Vec::new();
    let mut filter = Vec::new();
    let mut should = Vec::new();
    let mut must_not = Vec::new();
    let mut msm = None;
    for (key, v) in obj {
        match key.as_str() {
            "must" => must = clause_list(v, "must")?,
            "filter" => filter = clause_list(v, "filter")?,
            "should" => should = clause_list(v, "should")?,
            "must_not" => must_not = clause_list(v, "must_not")?,
            "minimum_should_match" => msm = Some(parse_msm(v)?),
            _ => {} // boost tolerated and ignored
        }
    }
    Ok(Plan::Bool {
        must,
        filter,
        should,
        must_not,
        msm,
    })
}

/// `minimum_should_match`: non-negative integer or `0-100%`. The
/// Lucene combination forms (`"2<-25%"`, negative counts) are a 400.
fn parse_msm(v: &Value) -> Result<MinShouldMatch, DslError> {
    let bad = || {
        err(
            400,
            "parsing_exception",
            "[minimum_should_match] must be a non-negative integer or a 0-100 percent",
        )
    };
    let text = match v {
        Value::Number(n) => {
            let f = n.as_f64().ok_or_else(bad)?;
            if f.fract() != 0.0 || f < 0.0 {
                return Err(bad());
            }
            return Ok(MinShouldMatch::Count(f as u64));
        }
        Value::String(s) => s.clone(),
        _ => return Err(bad()),
    };
    match text.strip_suffix('%') {
        Some(p) => p
            .parse::<u32>()
            .ok()
            .filter(|x| *x <= 100)
            .map(MinShouldMatch::Percent)
            .ok_or_else(bad),
        None => text
            .parse::<u64>()
            .map(MinShouldMatch::Count)
            .map_err(|_| bad()),
    }
}

/// `{"field": "text"}` or `{"field": {"query": ".."}}`; tokens come
/// from the SAME tokenizer as indexing, so they line up with posting
/// keys. An empty token list matches nothing (ES alignment).
pub(super) fn parse_match_phrase(spec: &Value) -> Result<Plan, DslError> {
    let Some(obj) = spec.as_object() else {
        return Err(err(
            400,
            "parsing_exception",
            "[match_phrase] must be an object",
        ));
    };
    let Some((field, cfg)) = obj.iter().next() else {
        return Err(err(
            400,
            "parsing_exception",
            "[match_phrase] requires a field name",
        ));
    };
    let text = match cfg {
        Value::String(s) => s.clone(),
        Value::Object(body) => match body.get("query") {
            Some(Value::String(s)) => s.clone(),
            _ => {
                return Err(err(
                    400,
                    "parsing_exception",
                    "[match_phrase] query must be a string",
                ))
            }
        },
        _ => {
            return Err(err(
                400,
                "parsing_exception",
                "[match_phrase] query must be a string",
            ))
        }
    };
    let terms = tokenize(&text)
        .into_iter()
        .map(|t| t.into_bytes())
        .collect();
    Ok(Plan::MatchPhrase {
        field: field.clone(),
        terms,
        raw: text.into_bytes(),
    })
}

/// `{"field": "val"}` or `{"field": {"value": "val"}}`; only strings
/// (a numeric prefix has no posting-key meaning here). An empty
/// prefix matches nothing (no posting key starts empty).
pub(super) fn parse_prefix(spec: &Value) -> Result<Plan, DslError> {
    let Some(obj) = spec.as_object() else {
        return Err(err(400, "parsing_exception", "[prefix] must be an object"));
    };
    let Some((field, cfg)) = obj.iter().next() else {
        return Err(err(
            400,
            "parsing_exception",
            "[prefix] requires a field name",
        ));
    };
    let value = match cfg {
        Value::String(s) => s.clone().into_bytes(),
        Value::Object(body) => match body.get("value") {
            Some(Value::String(s)) => s.clone().into_bytes(),
            _ => {
                return Err(err(
                    400,
                    "parsing_exception",
                    "[prefix] value must be a string",
                ))
            }
        },
        _ => {
            return Err(err(
                400,
                "parsing_exception",
                "[prefix] value must be a string",
            ))
        }
    };
    Ok(Plan::Prefix {
        field: field.clone(),
        prefix: value,
    })
}

/// `{"query_string": {"query": ".."}}`; other keys (default_field,
/// fields, analyzer, ...) are tolerated and ignored (v1 deviation).
/// The query text reuses the SHARED query-tree grammar (QueryString
/// dialect), so ES `query_string` and RESP `FT.SEARCH` accept the
/// same syntax over the same postings.
pub(super) fn parse_query_string(spec: &Value) -> Result<Plan, DslError> {
    let Some(obj) = spec.as_object() else {
        return Err(err(
            400,
            "parsing_exception",
            "[query_string] must be an object",
        ));
    };
    let text = match obj.get("query") {
        Some(Value::String(s)) => s.clone(),
        _ => {
            return Err(err(
                400,
                "parsing_exception",
                "[query_string] requires a 'query' string",
            ))
        }
    };
    if text.trim().is_empty() {
        return Err(err(
            400,
            "parsing_exception",
            "[query_string] query string must not be null or empty",
        ));
    }
    let node = parse_query_tree(text.as_bytes(), QueryDialect::QueryString)
        .map_err(|e| err(400, "parsing_exception", &format!("[query_string] {e}")))?;
    Ok(Plan::QueryString { node })
}

/// A bool sub-clause is one object or an array of objects.
fn clause_list(v: &Value, key: &str) -> Result<Vec<Plan>, DslError> {
    match v {
        Value::Array(items) => items.iter().map(parse_query).collect(),
        Value::Object(_) => Ok(vec![parse_query(v)?]),
        Value::Null => Ok(Vec::new()),
        _ => Err(err(
            400,
            "parsing_exception",
            &format!("[bool] {key} clause must be an object or array"),
        )),
    }
}
