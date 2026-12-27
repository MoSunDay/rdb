//! Bucket aggregation evaluators (terms/histogram/date_histogram/range) split from `es::aggs_eval` (`26-4`).

use super::*;

#[inline]
pub(super) fn term_key_cow(v: &Value) -> Cow<'_, str> {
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

pub(super) fn eval_terms<'a>(field: &str, size: usize, sub: &[AggSpec], docs: &[&'a Value]) -> Value {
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

pub(super) fn eval_histogram<'a>(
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

pub(super) fn eval_date_histogram<'a>(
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

pub(super) fn eval_range<'a>(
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
