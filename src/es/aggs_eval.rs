//! Pure evaluator for ES bucket & metric aggregations (04-2).

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Map, Value};

use super::aggs::{AggKind, AggSpec, RangeBucketSpec};
use super::source::path_get;

/// Evaluate all parsed aggregations across the full matched document sources.
pub fn eval_aggs(specs: &[AggSpec], docs: &[Value]) -> Value {
    let mut out = Map::new();
    for spec in specs {
        out.insert(spec.name.clone(), eval_one(&spec.kind, docs));
    }
    Value::Object(out)
}

fn nums_of(docs: &[Value], field: &str) -> Vec<f64> {
    docs.iter()
        .filter_map(|d| path_get(d, field).and_then(Value::as_f64))
        .filter(|x| x.is_finite())
        .collect()
}

fn epoch_ms_of(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(f) = v.as_f64().filter(|x| x.is_finite()) {
        return Some(f as i64);
    }
    let s = v.as_str()?.trim();
    if let Ok(i) = s.parse::<i64>() {
        return Some(i);
    }
    let date_part = s.get(0..10)?;
    let y: i64 = date_part.get(0..4)?.parse().ok()?;
    let m: i64 = date_part.get(5..7)?.parse().ok()?;
    let d: i64 = date_part.get(8..10)?.parse().ok()?;
    let days = days_from_civil(y, m, d);
    let (hh, mm, ss) = if s.len() >= 19 {
        (
            s.get(11..13)?.parse::<i64>().ok()?,
            s.get(14..16)?.parse::<i64>().ok()?,
            s.get(17..19)?.parse::<i64>().ok()?,
        )
    } else {
        (0, 0, 0)
    };
    Some((days * 86_400 + hh * 3600 + mm * 60 + ss) * 1000)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn format_epoch_iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + i64::from(m <= 2);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.000Z")
}

fn eval_one(kind: &AggKind, docs: &[Value]) -> Value {
    match kind {
        AggKind::Avg { field } => {
            let ns = nums_of(docs, field);
            let v = (!ns.is_empty()).then(|| ns.iter().sum::<f64>() / ns.len() as f64);
            json!({"value": v})
        }
        AggKind::Sum { field } => json!({"value": nums_of(docs, field).iter().sum::<f64>()}),
        AggKind::Min { field } => {
            let v = nums_of(docs, field).into_iter().reduce(f64::min);
            json!({"value": v})
        }
        AggKind::Max { field } => {
            let v = nums_of(docs, field).into_iter().reduce(f64::max);
            json!({"value": v})
        }
        AggKind::Stats { field } => {
            let ns = nums_of(docs, field);
            let count = ns.len();
            let sum: f64 = ns.iter().sum();
            let min = ns.iter().copied().reduce(f64::min);
            let max = ns.iter().copied().reduce(f64::max);
            let avg = (count > 0).then(|| sum / count as f64);
            json!({"count": count, "min": min, "max": max, "avg": avg, "sum": sum})
        }
        AggKind::ValueCount { field } => {
            let c = docs
                .iter()
                .filter(|d| path_get(d, field).is_some_and(|v| !v.is_null()))
                .count();
            json!({"value": c})
        }
        AggKind::Cardinality { field } => {
            let set: HashSet<String> = docs
                .iter()
                .filter_map(|d| path_get(d, field))
                .filter(|v| !v.is_null())
                .map(term_key_str)
                .collect();
            json!({"value": set.len()})
        }
        AggKind::Terms { field, size, sub } => eval_terms(field, *size, sub, docs),
        AggKind::Histogram {
            field,
            interval,
            min_doc_count,
            sub,
        } => eval_histogram(field, *interval, *min_doc_count, sub, docs),
        AggKind::DateHistogram {
            field,
            interval_ms,
            sub,
        } => eval_date_histogram(field, *interval_ms, sub, docs),
        AggKind::Range { field, ranges, sub } => eval_range(field, ranges, sub, docs),
    }
}

fn term_key_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn attach_subs(bucket: &mut Map<String, Value>, sub: &[AggSpec], bdocs: &[Value]) {
    for s in sub {
        bucket.insert(s.name.clone(), eval_one(&s.kind, bdocs));
    }
}

fn eval_terms(field: &str, size: usize, sub: &[AggSpec], docs: &[Value]) -> Value {
    let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for d in docs {
        let Some(v) = path_get(d, field).filter(|v| !v.is_null()) else {
            continue;
        };
        groups.entry(term_key_str(v)).or_default().push(d.clone());
    }
    let mut pairs: Vec<(String, Vec<Value>)> = groups.into_iter().collect();
    pairs.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    let other_count: usize = pairs.iter().skip(size).map(|(_, v)| v.len()).sum();
    let buckets: Vec<Value> = pairs
        .into_iter()
        .take(size)
        .map(|(k, bdocs)| {
            let mut m = Map::new();
            m.insert("key".into(), json!(k));
            m.insert("doc_count".into(), json!(bdocs.len()));
            attach_subs(&mut m, sub, &bdocs);
            Value::Object(m)
        })
        .collect();
    json!({
        "doc_count_error_upper_bound": 0,
        "sum_other_doc_count": other_count,
        "buckets": buckets,
    })
}

fn eval_histogram(
    field: &str,
    interval: f64,
    min_doc_count: usize,
    sub: &[AggSpec],
    docs: &[Value],
) -> Value {
    let mut groups: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    for d in docs {
        let Some(x) = path_get(d, field)
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite())
        else {
            continue;
        };
        let slot = (x / interval).floor() as i64;
        groups.entry(slot).or_default().push(d.clone());
    }
    let mut buckets = Vec::new();
    if let (Some(&lo), Some(&hi)) = (groups.keys().next(), groups.keys().next_back()) {
        for slot in lo..=hi {
            let bdocs = groups.remove(&slot).unwrap_or_default();
            if bdocs.len() < min_doc_count {
                continue;
            }
            let mut m = Map::new();
            m.insert("key".into(), json!((slot as f64) * interval));
            m.insert("doc_count".into(), json!(bdocs.len()));
            attach_subs(&mut m, sub, &bdocs);
            buckets.push(Value::Object(m));
        }
    }
    json!({"buckets": buckets})
}

fn eval_date_histogram(field: &str, interval_ms: i64, sub: &[AggSpec], docs: &[Value]) -> Value {
    let mut groups: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    for d in docs {
        let Some(ms) = path_get(d, field).and_then(epoch_ms_of) else {
            continue;
        };
        let key = ms.div_euclid(interval_ms) * interval_ms;
        groups.entry(key).or_default().push(d.clone());
    }
    let buckets: Vec<Value> = groups
        .into_iter()
        .map(|(k, bdocs)| {
            let mut m = Map::new();
            m.insert("key_as_string".into(), json!(format_epoch_iso(k)));
            m.insert("key".into(), json!(k));
            m.insert("doc_count".into(), json!(bdocs.len()));
            attach_subs(&mut m, sub, &bdocs);
            Value::Object(m)
        })
        .collect();
    json!({"buckets": buckets})
}

fn eval_range(field: &str, ranges: &[RangeBucketSpec], sub: &[AggSpec], docs: &[Value]) -> Value {
    let buckets: Vec<Value> = ranges
        .iter()
        .map(|r| {
            let bdocs: Vec<Value> = docs
                .iter()
                .filter(|d| {
                    let Some(x) = path_get(d, field).and_then(Value::as_f64) else {
                        return false;
                    };
                    r.from.is_none_or(|f| x >= f) && r.to.is_none_or(|t| x < t)
                })
                .cloned()
                .collect();
            let key = r.key.clone().unwrap_or_else(|| {
                format!(
                    "{}-{}",
                    r.from.map_or("*".into(), |v| v.to_string()),
                    r.to.map_or("*".into(), |v| v.to_string())
                )
            });
            let mut m = Map::new();
            m.insert("key".into(), json!(key));
            if let Some(f) = r.from {
                m.insert("from".into(), json!(f));
            }
            if let Some(t) = r.to {
                m.insert("to".into(), json!(t));
            }
            m.insert("doc_count".into(), json!(bdocs.len()));
            attach_subs(&mut m, sub, &bdocs);
            Value::Object(m)
        })
        .collect();
    json!({"buckets": buckets})
}
