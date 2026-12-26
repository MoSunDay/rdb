//! Zero-clone evaluator for ES bucket & metric aggregations (`04-2` / `15-3`).
//!
//! Operates strictly on borrowed `&[&Value]` slices (zero `Value::clone()`),
//! uses single-pass streaming accumulators for numeric metrics (`avg`/`sum`/
//! `min`/`max`/`stats`), and uses a zero-copy `HashMap<&str, usize>` fast
//! path for top-level `terms` aggregations without sub-aggregations.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value};

use super::aggs::{AggKind, AggSpec, RangeBucketSpec};
use super::source::path_get;
use crate::search::slot_table::{DocSlotTable, MISSING_STR_CODE};

/// Ultra-fast columnar aggregator over dense `u32` slots (`15-3`): uses
/// cached `f64` arrays for `avg`/`sum`/`min`/`max`/`stats` and dictionary-
/// encoded `u32` arrays (`counts[code] += 1`) for `terms(sub=[])` — zero
/// `HashMap` lookups, zero `BTreeMap` JSON traversals, zero allocations.
pub fn eval_aggs_columnar<F>(
    specs: &[AggSpec],
    tbl: &DocSlotTable,
    slots: &[(u32, f64)],
    mut visit_src: F,
) -> Option<Value>
where
    F: FnMut(&[u8], &mut dyn FnMut(&Value)),
{
    for spec in specs {
        match &spec.kind {
            AggKind::Avg { .. }
            | AggKind::Sum { .. }
            | AggKind::Min { .. }
            | AggKind::Max { .. }
            | AggKind::Stats { .. } => {}
            AggKind::Terms { sub, .. } if sub.is_empty() => {}
            _ => return None,
        }
    }
    let mut out = Map::with_capacity(specs.len());
    for spec in specs {
        let val = match &spec.kind {
            AggKind::Avg { field } => {
                let col = tbl.get_or_build_num_col(field, &mut visit_src);
                let (mut c, mut sum) = (0usize, 0.0f64);
                for &(slot, _) in slots {
                    let x = col[slot as usize];
                    if !x.is_nan() {
                        c += 1;
                        sum += x;
                    }
                }
                json!({"value": (c > 0).then(|| sum / c as f64)})
            }
            AggKind::Sum { field } => {
                let col = tbl.get_or_build_num_col(field, &mut visit_src);
                let mut sum = 0.0f64;
                for &(slot, _) in slots {
                    let x = col[slot as usize];
                    if !x.is_nan() {
                        sum += x;
                    }
                }
                json!({"value": sum})
            }
            AggKind::Min { field } => {
                let col = tbl.get_or_build_num_col(field, &mut visit_src);
                let (mut c, mut min) = (0usize, f64::INFINITY);
                for &(slot, _) in slots {
                    let x = col[slot as usize];
                    if !x.is_nan() {
                        c += 1;
                        if x < min {
                            min = x;
                        }
                    }
                }
                json!({"value": (c > 0).then_some(min)})
            }
            AggKind::Max { field } => {
                let col = tbl.get_or_build_num_col(field, &mut visit_src);
                let (mut c, mut max) = (0usize, f64::NEG_INFINITY);
                for &(slot, _) in slots {
                    let x = col[slot as usize];
                    if !x.is_nan() {
                        c += 1;
                        if x > max {
                            max = x;
                        }
                    }
                }
                json!({"value": (c > 0).then_some(max)})
            }
            AggKind::Stats { field } => {
                let col = tbl.get_or_build_num_col(field, &mut visit_src);
                let (mut c, mut sum, mut min, mut max) = (0usize, 0.0f64, f64::INFINITY, f64::NEG_INFINITY);
                for &(slot, _) in slots {
                    let x = col[slot as usize];
                    if !x.is_nan() {
                        c += 1;
                        sum += x;
                        if x < min {
                            min = x;
                        }
                        if x > max {
                            max = x;
                        }
                    }
                }
                json!({
                    "count": c,
                    "min": (c > 0).then_some(min),
                    "max": (c > 0).then_some(max),
                    "avg": (c > 0).then(|| sum / c as f64),
                    "sum": sum,
                })
            }
            AggKind::Terms { field, size, .. } => {
                let sc = tbl.get_or_build_str_col(field, &mut visit_src);
                let mut counts = vec![0usize; sc.dict.len()];
                for &(slot, _) in slots {
                    let code = sc.codes[slot as usize];
                    if code != MISSING_STR_CODE {
                        counts[code as usize] += 1;
                    }
                }
                let mut pairs: Vec<(&str, usize)> = counts
                    .into_iter()
                    .enumerate()
                    .filter(|&(_, c)| c > 0)
                    .map(|(i, c)| (sc.dict[i].as_str(), c))
                    .collect();
                pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                let other_count: usize = pairs.iter().skip(*size).map(|(_, c)| *c).sum();
                let buckets: Vec<Value> = pairs
                    .into_iter()
                    .take(*size)
                    .map(|(k, c)| {
                        let mut m = Map::new();
                        m.insert("key".into(), Value::String(k.to_string()));
                        m.insert("doc_count".into(), json!(c));
                        Value::Object(m)
                    })
                    .collect();
                json!({
                    "doc_count_error_upper_bound": 0,
                    "sum_other_doc_count": other_count,
                    "buckets": buckets,
                })
            }
            _ => return None,
        };
        out.insert(spec.name.clone(), val);
    }
    Some(Value::Object(out))
}

enum FusedAcc<'a> {
    Avg { field: &'a str, count: usize, sum: f64 },
    Sum { field: &'a str, sum: f64 },
    Min { field: &'a str, count: usize, min: f64 },
    Max { field: &'a str, count: usize, max: f64 },
    Stats { field: &'a str, count: usize, sum: f64, min: f64, max: f64 },
    ValueCount { field: &'a str, count: usize },
    Terms { field: &'a str, size: usize, counts: HashMap<String, usize> },
}

/// Single-pass zero-`Arc::clone` fused aggregator (`15-3`): evaluates any
/// combination of top-level `Avg`/`Sum`/`Min`/`Max`/`Stats`/`ValueCount`/
/// `Terms(sub=[])` by visiting each matched document `_source` ONCE in place.
/// Returns `None` if any spec requires multi-pass sub-aggs or histograms.
pub fn eval_aggs_fused<'a, I, F>(specs: &[AggSpec], docids: I, mut visit_source: F) -> Option<Value>
where
    I: IntoIterator<Item = &'a [u8]>,
    F: FnMut(&[u8], &mut dyn FnMut(&Value)),
{
    let mut accs: Vec<(&str, FusedAcc<'_>)> = Vec::with_capacity(specs.len());
    for spec in specs {
        let acc = match &spec.kind {
            AggKind::Avg { field } => FusedAcc::Avg { field, count: 0, sum: 0.0 },
            AggKind::Sum { field } => FusedAcc::Sum { field, sum: 0.0 },
            AggKind::Min { field } => FusedAcc::Min { field, count: 0, min: f64::INFINITY },
            AggKind::Max { field } => FusedAcc::Max { field, count: 0, max: f64::NEG_INFINITY },
            AggKind::Stats { field } => FusedAcc::Stats {
                field,
                count: 0,
                sum: 0.0,
                min: f64::INFINITY,
                max: f64::NEG_INFINITY,
            },
            AggKind::ValueCount { field } => FusedAcc::ValueCount { field, count: 0 },
            AggKind::Terms { field, size, sub } if sub.is_empty() => FusedAcc::Terms {
                field,
                size: *size,
                counts: HashMap::new(),
            },
            _ => return None,
        };
        accs.push((spec.name.as_str(), acc));
    }

    for docid in docids {
        visit_source(docid, &mut |doc: &Value| {
            for (_, acc) in &mut accs {
                match acc {
                    FusedAcc::Avg { field, count, sum } => {
                        if let Some(x) = path_get(doc, field).and_then(Value::as_f64) {
                            if x.is_finite() {
                                *count += 1;
                                *sum += x;
                            }
                        }
                    }
                    FusedAcc::Sum { field, sum } => {
                        if let Some(x) = path_get(doc, field).and_then(Value::as_f64) {
                            if x.is_finite() {
                                *sum += x;
                            }
                        }
                    }
                    FusedAcc::Min { field, count, min } => {
                        if let Some(x) = path_get(doc, field).and_then(Value::as_f64) {
                            if x.is_finite() {
                                *count += 1;
                                if x < *min {
                                    *min = x;
                                }
                            }
                        }
                    }
                    FusedAcc::Max { field, count, max } => {
                        if let Some(x) = path_get(doc, field).and_then(Value::as_f64) {
                            if x.is_finite() {
                                *count += 1;
                                if x > *max {
                                    *max = x;
                                }
                            }
                        }
                    }
                    FusedAcc::Stats { field, count, sum, min, max } => {
                        if let Some(x) = path_get(doc, field).and_then(Value::as_f64) {
                            if x.is_finite() {
                                *count += 1;
                                *sum += x;
                                if x < *min {
                                    *min = x;
                                }
                                if x > *max {
                                    *max = x;
                                }
                            }
                        }
                    }
                    FusedAcc::ValueCount { field, count } => {
                        if path_get(doc, field).is_some_and(|v| !v.is_null()) {
                            *count += 1;
                        }
                    }
                    FusedAcc::Terms { field, counts, .. } => {
                        if let Some(v) = path_get(doc, field).filter(|v| !v.is_null()) {
                            if let Some(sv) = v.as_str() {
                                if let Some(c) = counts.get_mut(sv) {
                                    *c += 1;
                                } else {
                                    counts.insert(sv.to_string(), 1);
                                }
                            } else {
                                let k = v.to_string();
                                *counts.entry(k).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        });
    }

    let mut out = Map::with_capacity(accs.len());
    for (name, acc) in accs {
        let val = match acc {
            FusedAcc::Avg { count, sum, .. } => {
                json!({"value": (count > 0).then(|| sum / count as f64)})
            }
            FusedAcc::Sum { sum, .. } => json!({"value": sum}),
            FusedAcc::Min { count, min, .. } => json!({"value": (count > 0).then_some(min)}),
            FusedAcc::Max { count, max, .. } => json!({"value": (count > 0).then_some(max)}),
            FusedAcc::Stats { count, sum, min, max, .. } => json!({
                "count": count,
                "min": (count > 0).then_some(min),
                "max": (count > 0).then_some(max),
                "avg": (count > 0).then(|| sum / count as f64),
                "sum": sum,
            }),
            FusedAcc::ValueCount { count, .. } => json!({"value": count}),
            FusedAcc::Terms { size, counts, .. } => {
                let mut pairs: Vec<(String, usize)> = counts.into_iter().collect();
                pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let other_count: usize = pairs.iter().skip(size).map(|(_, c)| *c).sum();
                let buckets: Vec<Value> = pairs
                    .into_iter()
                    .take(size)
                    .map(|(k, c)| {
                        let mut m = Map::new();
                        m.insert("key".into(), Value::String(k));
                        m.insert("doc_count".into(), json!(c));
                        Value::Object(m)
                    })
                    .collect();
                json!({
                    "doc_count_error_upper_bound": 0,
                    "sum_other_doc_count": other_count,
                    "buckets": buckets,
                })
            }
        };
        out.insert(name.to_string(), val);
    }
    Some(Value::Object(out))
}

/// Evaluate all parsed aggregations across borrowed matched document sources.
pub fn eval_aggs(specs: &[AggSpec], docs: &[&Value]) -> Value {
    let mut out = Map::new();
    for spec in specs {
        out.insert(spec.name.clone(), eval_one(&spec.kind, docs));
    }
    Value::Object(out)
}

#[inline]
fn stream_stats(docs: &[&Value], field: &str) -> (usize, f64, f64, f64) {
    let mut count = 0usize;
    let mut sum = 0.0f64;
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for d in docs {
        if let Some(x) = path_get(d, field).and_then(Value::as_f64) {
            if x.is_finite() {
                count += 1;
                sum += x;
                if x < min {
                    min = x;
                }
                if x > max {
                    max = x;
                }
            }
        }
    }
    (count, sum, min, max)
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

fn eval_one(kind: &AggKind, docs: &[&Value]) -> Value {
    match kind {
        AggKind::Avg { field } => {
            let (c, sum, _, _) = stream_stats(docs, field);
            let v = (c > 0).then(|| sum / c as f64);
            json!({"value": v})
        }
        AggKind::Sum { field } => {
            let (_, sum, _, _) = stream_stats(docs, field);
            json!({"value": sum})
        }
        AggKind::Min { field } => {
            let (c, _, min, _) = stream_stats(docs, field);
            json!({"value": (c > 0).then_some(min)})
        }
        AggKind::Max { field } => {
            let (c, _, _, max) = stream_stats(docs, field);
            json!({"value": (c > 0).then_some(max)})
        }
        AggKind::Stats { field } => {
            let (count, sum, min, max) = stream_stats(docs, field);
            let min_v = (count > 0).then_some(min);
            let max_v = (count > 0).then_some(max);
            let avg = (count > 0).then(|| sum / count as f64);
            json!({"count": count, "min": min_v, "max": max_v, "avg": avg, "sum": sum})
        }
        AggKind::ValueCount { field } => {
            let c = docs
                .iter()
                .filter(|d| path_get(d, field).is_some_and(|v| !v.is_null()))
                .count();
            json!({"value": c})
        }
        AggKind::Cardinality { field } => {
            let mut set: HashSet<Cow<'_, str>> = HashSet::new();
            for d in docs {
                if let Some(v) = path_get(d, field).filter(|v| !v.is_null()) {
                    set.insert(term_key_cow(v));
                }
            }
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

#[inline]
fn term_key_cow(v: &Value) -> Cow<'_, str> {
    match v {
        Value::String(s) => Cow::Borrowed(s.as_str()),
        other => Cow::Owned(other.to_string()),
    }
}

fn attach_subs(bucket: &mut Map<String, Value>, sub: &[AggSpec], bdocs: &[&Value]) {
    for s in sub {
        bucket.insert(s.name.clone(), eval_one(&s.kind, bdocs));
    }
}

fn eval_terms<'a>(field: &str, size: usize, sub: &[AggSpec], docs: &[&'a Value]) -> Value {
    if sub.is_empty() {
        let mut counts: HashMap<Cow<'a, str>, usize> = HashMap::new();
        for &d in docs {
            let Some(v) = path_get(d, field).filter(|v| !v.is_null()) else {
                continue;
            };
            let key = term_key_cow(v);
            if let Some(c) = counts.get_mut(&key) {
                *c += 1;
            } else {
                counts.insert(key, 1);
            }
        }
        let mut pairs: Vec<(Cow<'a, str>, usize)> = counts.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let other_count: usize = pairs.iter().skip(size).map(|(_, c)| *c).sum();
        let buckets: Vec<Value> = pairs
            .into_iter()
            .take(size)
            .map(|(k, c)| {
                let mut m = Map::new();
                m.insert("key".into(), Value::String(k.into_owned()));
                m.insert("doc_count".into(), json!(c));
                Value::Object(m)
            })
            .collect();
        return json!({
            "doc_count_error_upper_bound": 0,
            "sum_other_doc_count": other_count,
            "buckets": buckets,
        });
    }

    let mut groups: HashMap<Cow<'a, str>, Vec<&'a Value>> = HashMap::new();
    for &d in docs {
        let Some(v) = path_get(d, field).filter(|v| !v.is_null()) else {
            continue;
        };
        let key = term_key_cow(v);
        if let Some(bucket) = groups.get_mut(&key) {
            bucket.push(d);
        } else {
            groups.insert(key, vec![d]);
        }
    }
    let mut pairs: Vec<(Cow<'a, str>, Vec<&'a Value>)> = groups.into_iter().collect();
    pairs.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    let other_count: usize = pairs.iter().skip(size).map(|(_, v)| v.len()).sum();
    let buckets: Vec<Value> = pairs
        .into_iter()
        .take(size)
        .map(|(k, bdocs)| {
            let mut m = Map::new();
            m.insert("key".into(), Value::String(k.into_owned()));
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

fn eval_histogram<'a>(
    field: &str,
    interval: f64,
    min_doc_count: usize,
    sub: &[AggSpec],
    docs: &[&'a Value],
) -> Value {
    let mut groups: BTreeMap<i64, Vec<&'a Value>> = BTreeMap::new();
    for &d in docs {
        let Some(x) = path_get(d, field)
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite())
        else {
            continue;
        };
        let slot = (x / interval).floor() as i64;
        groups.entry(slot).or_default().push(d);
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

fn eval_date_histogram<'a>(
    field: &str,
    interval_ms: i64,
    sub: &[AggSpec],
    docs: &[&'a Value],
) -> Value {
    let mut groups: BTreeMap<i64, Vec<&'a Value>> = BTreeMap::new();
    for &d in docs {
        let Some(ms) = path_get(d, field).and_then(epoch_ms_of) else {
            continue;
        };
        let key = ms.div_euclid(interval_ms) * interval_ms;
        groups.entry(key).or_default().push(d);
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

fn eval_range<'a>(
    field: &str,
    ranges: &[RangeBucketSpec],
    sub: &[AggSpec],
    docs: &[&'a Value],
) -> Value {
    let buckets: Vec<Value> = ranges
        .iter()
        .map(|r| {
            let bdocs: Vec<&'a Value> = docs
                .iter()
                .copied()
                .filter(|d| {
                    let Some(x) = path_get(d, field).and_then(Value::as_f64) else {
                        return false;
                    };
                    r.from.is_none_or(|f| x >= f) && r.to.is_none_or(|t| x < t)
                })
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
