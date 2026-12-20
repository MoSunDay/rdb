//! Elasticsearch `highlight` parser and snippet builder (04-2).
//!
//! Supports top-level & per-field `pre_tags`, `post_tags`, `fragment_size`,
//! and `number_of_fragments`, wrapping matched query terms case-insensitively.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::search::query_tree::QueryNode;

use super::dsl::{err, DslError, Plan, TermValue};
use super::source::path_get;

#[derive(Debug, Clone)]
pub struct FieldHighlight {
    pub field: String,
    pub pre_tag: String,
    pub post_tag: String,
    pub fragment_size: usize,
    pub number_of_fragments: usize,
}

#[derive(Debug, Clone)]
pub struct HighlightSpec {
    pub fields: Vec<FieldHighlight>,
}

/// Parse top-level `highlight` JSON object.
pub fn parse_highlight(v: Option<&Value>) -> Result<Option<HighlightSpec>, DslError> {
    let Some(v) = v else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(obj) = v.as_object() else {
        return Err(err(
            400,
            "parsing_exception",
            "[highlight] must be an object",
        ));
    };
    let default_pre = first_tag(obj.get("pre_tags"), "<em>");
    let default_post = first_tag(obj.get("post_tags"), "</em>");
    let default_frag = obj
        .get("fragment_size")
        .and_then(Value::as_u64)
        .unwrap_or(150)
        .clamp(10, 10_000) as usize;
    let default_num = obj
        .get("number_of_fragments")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 50) as usize;

    let Some(fields_obj) = obj.get("fields").and_then(Value::as_object) else {
        return Err(err(
            400,
            "parsing_exception",
            "[highlight] requires a [fields] object",
        ));
    };
    let mut fields = Vec::with_capacity(fields_obj.len());
    for (fname, fcfg) in fields_obj {
        let fobj = fcfg.as_object();
        fields.push(FieldHighlight {
            field: fname.clone(),
            pre_tag: fobj
                .and_then(|o| o.get("pre_tags"))
                .map(|t| first_tag(Some(t), &default_pre))
                .unwrap_or_else(|| default_pre.clone()),
            post_tag: fobj
                .and_then(|o| o.get("post_tags"))
                .map(|t| first_tag(Some(t), &default_post))
                .unwrap_or_else(|| default_post.clone()),
            fragment_size: fobj
                .and_then(|o| o.get("fragment_size"))
                .and_then(Value::as_u64)
                .map(|n| n.clamp(10, 10_000) as usize)
                .unwrap_or(default_frag),
            number_of_fragments: fobj
                .and_then(|o| o.get("number_of_fragments"))
                .and_then(Value::as_u64)
                .map(|n| n.clamp(1, 50) as usize)
                .unwrap_or(default_num),
        });
    }
    Ok(Some(HighlightSpec { fields }))
}

fn first_tag(v: Option<&Value>, fallback: &str) -> String {
    match v {
        Some(Value::Array(arr)) => arr
            .first()
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => fallback.to_string(),
    }
}

/// Extract distinct lowercased terms from a parsed [`Plan`] for highlighting.
pub fn extract_query_terms(plan: &Plan) -> Vec<String> {
    let mut set = BTreeSet::new();
    collect_plan_terms(plan, &mut set);
    let mut out: Vec<String> = set.into_iter().filter(|s| !s.is_empty()).collect();
    // Match longer phrases/terms first so nested substrings don't shadow them.
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    out
}

fn collect_plan_terms(plan: &Plan, set: &mut BTreeSet<String>) {
    match plan {
        Plan::MatchAll | Plan::Range { .. } => {}
        Plan::Match { terms, .. } | Plan::MatchPhrase { terms, .. } => {
            for t in terms {
                set.insert(String::from_utf8_lossy(t).to_lowercase());
            }
        }
        Plan::Term { value, .. } => {
            if let TermValue::Bytes(b) = value {
                set.insert(String::from_utf8_lossy(b).to_lowercase());
            }
        }
        Plan::Terms { values, .. } => {
            for v in values {
                if let TermValue::Bytes(b) = v {
                    set.insert(String::from_utf8_lossy(b).to_lowercase());
                }
            }
        }
        Plan::Prefix { prefix, .. } => {
            set.insert(String::from_utf8_lossy(prefix).to_lowercase());
        }
        Plan::QueryString { node: Some(n) } => collect_qnode_terms(n, set),
        Plan::QueryString { node: None } => {}
        Plan::Bool {
            must,
            filter,
            should,
            ..
        } => {
            for p in must.iter().chain(filter.iter()).chain(should.iter()) {
                collect_plan_terms(p, set);
            }
        }
    }
}

fn collect_qnode_terms(node: &QueryNode, set: &mut BTreeSet<String>) {
    match node {
        QueryNode::Term { term, .. } => {
            set.insert(String::from_utf8_lossy(term).to_lowercase());
        }
        QueryNode::Prefix { prefix, .. } => {
            set.insert(String::from_utf8_lossy(prefix).to_lowercase());
        }
        QueryNode::Phrase { terms, .. } => {
            for t in terms {
                set.insert(String::from_utf8_lossy(t).to_lowercase());
            }
        }
        QueryNode::And(xs) | QueryNode::Or(xs) => {
            for x in xs {
                collect_qnode_terms(x, set);
            }
        }
        QueryNode::Not(_) | QueryNode::NumRange { .. } => {}
    }
}

/// Produce the ES `"highlight": { "<field>": [...] }` object for one hit.
pub fn build_hit_highlight(
    spec: &HighlightSpec,
    source: &Value,
    terms: &[String],
) -> Option<Value> {
    if terms.is_empty() {
        return None;
    }
    let mut map = Map::new();
    for f in &spec.fields {
        let Some(text) = path_get(source, &f.field).and_then(Value::as_str) else {
            continue;
        };
        let frags = highlight_text(text, terms, f);
        if !frags.is_empty() {
            map.insert(f.field.clone(), json!(frags));
        }
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

fn highlight_text(text: &str, terms: &[String], cfg: &FieldHighlight) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    while pos < lower.len() {
        let mut matched = None;
        for t in terms {
            if lower[pos..].starts_with(t.as_str()) {
                matched = Some(t.len());
                break;
            }
        }
        if let Some(len) = matched {
            spans.push((pos, pos + len));
            pos += len;
        } else {
            pos += lower[pos..].chars().next().map_or(1, char::len_utf8);
        }
    }
    if spans.is_empty() {
        return Vec::new();
    }
    // Build centered snippet window around the first match, bounded by fragment_size.
    let first_start = spans[0].0;
    let win_start = floor_char_boundary(text, first_start.saturating_sub(cfg.fragment_size / 3));
    let win_end = ceil_char_boundary(text, (win_start + cfg.fragment_size).min(text.len()));
    let mut frag = String::new();
    let mut cursor = win_start;
    for &(s, e) in &spans {
        if e <= win_start || s >= win_end {
            continue;
        }
        let s = s.max(win_start);
        let e = e.min(win_end);
        if s > cursor {
            frag.push_str(&text[cursor..s]);
        }
        frag.push_str(&cfg.pre_tag);
        frag.push_str(&text[s..e]);
        frag.push_str(&cfg.post_tag);
        cursor = e;
    }
    if cursor < win_end {
        frag.push_str(&text[cursor..win_end]);
    }
    vec![frag]
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}
