//! Elasticsearch `aggs` / `aggregations` AST & parser (04-2).
//!
//! Pure evaluator lives in `aggs_eval.rs`. Supports bucket aggs (`terms`,
//! `histogram`, `date_histogram`, `range`) with 1-level nested sub-aggs and
//! metric aggs (`avg`, `sum`, `min`, `max`, `stats`, `value_count`, `cardinality`).

use serde_json::{Map, Value};

use super::dsl::{err, DslError};

#[derive(Debug, Clone)]
pub struct RangeBucketSpec {
    pub key: Option<String>,
    pub from: Option<f64>,
    pub to: Option<f64>,
}

#[derive(Debug, Clone)]
pub enum AggKind {
    Avg {
        field: String,
    },
    Sum {
        field: String,
    },
    Min {
        field: String,
    },
    Max {
        field: String,
    },
    Stats {
        field: String,
    },
    ValueCount {
        field: String,
    },
    Cardinality {
        field: String,
    },
    Terms {
        field: String,
        size: usize,
        sub: Vec<AggSpec>,
    },
    Histogram {
        field: String,
        interval: f64,
        min_doc_count: usize,
        sub: Vec<AggSpec>,
    },
    DateHistogram {
        field: String,
        interval_ms: i64,
        sub: Vec<AggSpec>,
    },
    Range {
        field: String,
        ranges: Vec<RangeBucketSpec>,
        sub: Vec<AggSpec>,
    },
}

#[derive(Debug, Clone)]
pub struct AggSpec {
    pub name: String,
    pub kind: AggKind,
}

/// Parse top-level `aggs` or `aggregations` map into ordered [`AggSpec`]s.
pub fn parse_aggs(root: &Map<String, Value>) -> Result<Vec<AggSpec>, DslError> {
    let val = root.get("aggs").or_else(|| root.get("aggregations"));
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    if v.is_null() {
        return Ok(Vec::new());
    }
    parse_agg_map(v, 0)
}

fn parse_agg_map(v: &Value, depth: usize) -> Result<Vec<AggSpec>, DslError> {
    let Some(obj) = v.as_object() else {
        return Err(err(400, "parsing_exception", "[aggs] must be an object"));
    };
    let mut out = Vec::with_capacity(obj.len());
    for (name, spec_val) in obj {
        let Some(spec) = spec_val.as_object() else {
            return Err(err(
                400,
                "parsing_exception",
                &format!("aggregation [{name}] must be an object"),
            ));
        };
        let sub_val = spec.get("aggs").or_else(|| spec.get("aggregations"));
        let sub = match sub_val {
            Some(sv) if !sv.is_null() => {
                if depth >= 1 {
                    return Err(err(
                        400,
                        "illegal_argument_exception",
                        "nested aggregations deeper than 1 level are not supported",
                    ));
                }
                parse_agg_map(sv, depth + 1)?
            }
            _ => Vec::new(),
        };
        let Some((agg_type, cfg)) = spec
            .iter()
            .find(|(k, _)| k.as_str() != "aggs" && k.as_str() != "aggregations")
        else {
            return Err(err(
                400,
                "parsing_exception",
                &format!("aggregation [{name}] is missing its type"),
            ));
        };
        let Some(cobj) = cfg.as_object() else {
            return Err(err(
                400,
                "parsing_exception",
                &format!("aggregation [{name}].[{agg_type}] must be an object"),
            ));
        };
        let kind = parse_agg_kind(name, agg_type, cobj, sub)?;
        out.push(AggSpec {
            name: name.clone(),
            kind,
        });
    }
    Ok(out)
}

fn req_field(name: &str, cobj: &Map<String, Value>) -> Result<String, DslError> {
    match cobj.get("field") {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(err(
            400,
            "parsing_exception",
            &format!("aggregation [{name}] requires a non-empty string [field]"),
        )),
    }
}

fn parse_agg_kind(
    name: &str,
    agg_type: &str,
    cobj: &Map<String, Value>,
    sub: Vec<AggSpec>,
) -> Result<AggKind, DslError> {
    match agg_type {
        "avg" => Ok(AggKind::Avg {
            field: req_field(name, cobj)?,
        }),
        "sum" => Ok(AggKind::Sum {
            field: req_field(name, cobj)?,
        }),
        "min" => Ok(AggKind::Min {
            field: req_field(name, cobj)?,
        }),
        "max" => Ok(AggKind::Max {
            field: req_field(name, cobj)?,
        }),
        "stats" => Ok(AggKind::Stats {
            field: req_field(name, cobj)?,
        }),
        "value_count" => Ok(AggKind::ValueCount {
            field: req_field(name, cobj)?,
        }),
        "cardinality" => Ok(AggKind::Cardinality {
            field: req_field(name, cobj)?,
        }),
        "terms" => {
            let field = req_field(name, cobj)?;
            let size = cobj.get("size").and_then(Value::as_u64).unwrap_or(10) as usize;
            Ok(AggKind::Terms {
                field,
                size: size.clamp(1, 10_000),
                sub,
            })
        }
        "histogram" => {
            let field = req_field(name, cobj)?;
            let interval = cobj
                .get("interval")
                .and_then(Value::as_f64)
                .filter(|x| x.is_finite() && *x > 0.0)
                .ok_or_else(|| {
                    err(
                        400,
                        "illegal_argument_exception",
                        &format!("[{name}] histogram requires positive [interval]"),
                    )
                })?;
            let min_doc_count = cobj
                .get("min_doc_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            Ok(AggKind::Histogram {
                field,
                interval,
                min_doc_count,
                sub,
            })
        }
        "date_histogram" => {
            let field = req_field(name, cobj)?;
            let raw = cobj
                .get("calendar_interval")
                .or_else(|| cobj.get("fixed_interval"))
                .or_else(|| cobj.get("interval"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    err(
                        400,
                        "parsing_exception",
                        &format!("[{name}] date_histogram requires interval"),
                    )
                })?;
            let interval_ms = parse_interval_ms(raw).ok_or_else(|| {
                err(
                    400,
                    "illegal_argument_exception",
                    &format!("[{name}] invalid date_histogram interval [{raw}]"),
                )
            })?;
            Ok(AggKind::DateHistogram {
                field,
                interval_ms,
                sub,
            })
        }
        "range" => {
            let field = req_field(name, cobj)?;
            let Some(arr) = cobj.get("ranges").and_then(Value::as_array) else {
                return Err(err(
                    400,
                    "parsing_exception",
                    &format!("[{name}] range requires [ranges] array"),
                ));
            };
            let mut ranges = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(ro) = item.as_object() else {
                    return Err(err(
                        400,
                        "parsing_exception",
                        "[ranges] entry must be object",
                    ));
                };
                ranges.push(RangeBucketSpec {
                    key: ro.get("key").and_then(Value::as_str).map(String::from),
                    from: ro.get("from").and_then(Value::as_f64),
                    to: ro.get("to").and_then(Value::as_f64),
                });
            }
            Ok(AggKind::Range { field, ranges, sub })
        }
        other => Err(err(
            400,
            "parsing_exception",
            &format!("unknown aggregation type [{other}]"),
        )),
    }
}

fn parse_interval_ms(s: &str) -> Option<i64> {
    match s {
        "second" | "1s" => Some(1_000),
        "minute" | "1m" => Some(60_000),
        "hour" | "1h" => Some(3_600_000),
        "day" | "1d" => Some(86_400_000),
        "week" | "1w" => Some(7 * 86_400_000),
        _ => {
            let (num, unit) = s.split_at(s.len().checked_sub(1)?);
            let n: i64 = num.parse().ok().filter(|&v| v > 0)?;
            match unit {
                "s" => n.checked_mul(1_000),
                "m" => n.checked_mul(60_000),
                "h" => n.checked_mul(3_600_000),
                "d" => n.checked_mul(86_400_000),
                _ => None,
            }
        }
    }
}
