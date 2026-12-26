//! Executor glue for parsed `_search` plans: run the query/knn
//! evaluation (`eval`), sort (default `_score` desc, docid asc
//! tiebreak), apply the from/size window, then shape `_source`.
//! Pure functions of (Store, prefix, index, meta, plan).
//!
//! Reply-shaping deviations from real ES: `_score` is null when the
//! FIRST sort key is not `_score` (field sorts); `max_score` covers
//! all matches pre-windowing and is None for scoreless sorts; `_doc`
//! sort ignores its direction (natural docid order); NUMERIC field
//! sorts read the columnar f64 doc-values (exact, mapping-driven)
//! with the `_source` JSON as fallback for unmapped fields; sources
//! that fail to parse JSON become Null instead of failing the query.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use crate::search::eval_tree::scan_numvals;
use crate::search::ft_index::{FieldType, IndexMeta};
use crate::store::Store;

use super::dsl::{Plan, SearchPlan, SortDir, SortKey};
use super::eval::{eval, eval_to_slots, eval_to_vec, eval_wand_topk, load_source_arc, new_ctx, run_knn, with_source};
use super::source::{cmp_sortval, filter_source, path_get, sortval_of, SortVal};

/// One reply hit: `_id` bytes, `_score` (None when the first sort key
/// is not `_score`) and the shaped `_source`.
pub struct ExecHit {
    pub docid: Vec<u8>,
    pub score: Option<f64>,
    /// Parsed `DocRecord.doc` source; Null when `_source` is off.
    pub source: Value,
    /// Optional ES `"highlight"` field snippets.
    pub highlight: Option<Value>,
}

pub struct ExecResult {
    /// Full match count (or lower bound when Block-Max WAND pruned non-competitive blocks).
    pub total: usize,
    /// True when `total` is exact (`relation: "eq"`), false when lower-bound (`"gte"`).
    pub total_exact: bool,
    pub max_score: Option<f64>,
    pub hits: Vec<ExecHit>,
    /// Optional ES `"aggregations"` response object.
    pub aggregations: Option<Value>,
}

/// One hit's sort inputs: the doc's extracted sort keys (aligned with
/// the plan's sort vec; Doc/Score slots carry placeholders), plus the
/// source when a field sort forced the read (reused for the reply).
struct Row {
    docid: Vec<u8>,
    score: f64,
    keys: Vec<SortVal>,
    source: Option<Arc<Value>>,
}

static DEFAULT_SORT: [SortKey; 1] = [SortKey::Score(SortDir::Desc)];

/// Deterministic ordering: each sort key in turn, docid asc as the
/// final tiebreak. `_doc` is the natural (docid) order; its `dir` is
/// ignored (v1 deviation).
fn cmp_rows(a: &Row, b: &Row, sort: &[SortKey]) -> Ordering {
    for (i, key) in sort.iter().enumerate() {
        let o = match key {
            SortKey::Doc => a.docid.cmp(&b.docid),
            SortKey::Score(dir) => flip(a.score.total_cmp(&b.score), *dir),
            SortKey::Field { dir, .. } => cmp_sortval(&a.keys[i], &b.keys[i], *dir),
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    a.docid.cmp(&b.docid)
}

fn flip(o: Ordering, dir: SortDir) -> Ordering {
    if dir == SortDir::Desc {
        o.reverse()
    } else {
        o
    }
}

/// Evaluate, sort, window, then shape sources.
pub fn execute(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    meta: &IndexMeta,
    plan: &SearchPlan,
) -> Result<ExecResult, String> {
    let mut ctx = new_ctx(store, prefix, index, meta);
    let sort: &[SortKey] = if plan.sort.is_empty() {
        &DEFAULT_SORT
    } else {
        &plan.sort
    };
    let by_field = sort.iter().any(|s| matches!(s, SortKey::Field { .. }));
    let default_score_desc = matches!(sort, [SortKey::Score(SortDir::Desc)]);
    let window_end_early = plan.from.saturating_add(plan.size);
    if plan.knn.is_none()
        && plan.aggs.is_empty()
        && !by_field
        && default_score_desc
        && window_end_early > 0
    {
        if let Some((tbl, wand_hits, total, total_exact)) =
            eval_wand_topk(&ctx, &plan.query, window_end_early)?
        {
            let max_score = wand_hits.first().map(|&(_, s)| s);
            let hl_terms = plan
                .highlight
                .as_ref()
                .map(|_| super::highlight::extract_query_terms(&plan.query))
                .unwrap_or_default();
            let mut hits = Vec::with_capacity(plan.size.min(wand_hits.len()));
            let null_val = Value::Null;
            for (slot, score) in wand_hits.into_iter().skip(plan.from).take(plan.size) {
                let docid = tbl.docids[slot as usize].clone();
                let loaded_arc = load_source_arc(&ctx, &docid);
                let raw_source: &Value = loaded_arc.as_deref().unwrap_or(&null_val);
                let highlight = plan.highlight.as_ref().and_then(|spec| {
                    super::highlight::build_hit_highlight(spec, raw_source, &hl_terms)
                });
                let source = filter_source(raw_source, &plan.source);
                hits.push(ExecHit {
                    docid,
                    score: Some(score),
                    source,
                    highlight,
                });
            }
            return Ok(ExecResult {
                total,
                total_exact,
                max_score,
                hits,
                aggregations: None,
            });
        }
    }
    if plan.knn.is_none() && !by_field {
        if let Some((tbl, mut slots)) = eval_to_slots(&ctx, &plan.query)? {
            let total = slots.len();
            let scored_reply = matches!(sort.first(), Some(SortKey::Score(_)));
            let max_score = if scored_reply && total > 0 {
                Some(slots.iter().map(|&(_, s)| s).fold(f64::NEG_INFINITY, f64::max))
            } else {
                None
            };
            let aggregations = if plan.aggs.is_empty() {
                None
            } else if let Some(col_val) = super::aggs_eval::eval_aggs_columnar(
                &plan.aggs,
                &tbl,
                &slots,
                |docid, visit| with_source(&ctx, docid, |v| visit(v)),
            ) {
                Some(col_val)
            } else if let Some(fused) = super::aggs_eval::eval_aggs_fused(
                &plan.aggs,
                slots.iter().map(|&(s, _)| tbl.docids[s as usize].as_slice()),
                |docid, visit| with_source(&ctx, docid, |v| visit(v)),
            ) {
                Some(fused)
            } else {
                let loaded: Vec<Option<Arc<Value>>> = slots
                    .iter()
                    .map(|&(s, _)| load_source_arc(&ctx, &tbl.docids[s as usize]))
                    .collect();
                let null_val = Value::Null;
                let doc_refs: Vec<&Value> = loaded
                    .iter()
                    .map(|s| s.as_deref().unwrap_or(&null_val))
                    .collect();
                Some(super::aggs_eval::eval_aggs(&plan.aggs, &doc_refs))
            };
            let cmp_slot = |a: &(u32, f64), b: &(u32, f64)| -> Ordering {
                for key in sort {
                    let o = match key {
                        SortKey::Doc => a.0.cmp(&b.0),
                        SortKey::Score(dir) => flip(a.1.total_cmp(&b.1), *dir),
                        SortKey::Field { .. } => Ordering::Equal,
                    };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                a.0.cmp(&b.0)
            };
            let window_end = plan.from.saturating_add(plan.size);
            if window_end == 0 {
                slots.clear();
            } else if window_end < slots.len() {
                slots.select_nth_unstable_by(window_end - 1, cmp_slot);
                slots.truncate(window_end);
                slots.sort_by(cmp_slot);
            } else {
                slots.sort_by(cmp_slot);
            }
            let hl_terms = plan
                .highlight
                .as_ref()
                .map(|_| super::highlight::extract_query_terms(&plan.query))
                .unwrap_or_default();
            let mut hits = Vec::new();
            let null_val = Value::Null;
            for (slot, score) in slots.into_iter().skip(plan.from).take(plan.size) {
                let docid = tbl.docids[slot as usize].clone();
                let loaded_arc = load_source_arc(&ctx, &docid);
                let raw_source: &Value = loaded_arc.as_deref().unwrap_or(&null_val);
                let highlight = plan
                    .highlight
                    .as_ref()
                    .and_then(|spec| super::highlight::build_hit_highlight(spec, raw_source, &hl_terms));
                let source = filter_source(raw_source, &plan.source);
                hits.push(ExecHit {
                    docid,
                    score: if scored_reply { Some(score) } else { None },
                    source,
                    highlight,
                });
            }
            return Ok(ExecResult {
                total,
                total_exact: true,
                max_score,
                hits,
                aggregations,
            });
        }
    }
    let trivial_query = matches!(plan.query, Plan::MatchAll);
    // Fast Hybrid RRF (BM25 Block-Max WAND + SQ8-HNSW) and pure-kNN zero-Row path (`21-3`).
    if let Some(knn) = &plan.knn {
        if plan.aggs.is_empty() && !by_field && default_score_desc {
            let mut fused: Option<Vec<(Vec<u8>, f64)>> = None;
            if trivial_query {
                fused = Some(run_knn(&mut ctx, knn, knn.filter.as_deref())?);
            } else if let Some(rrf) = plan.rrf {
                let win = rrf.window_size.max(window_end_early).max(knn.k);
                let bm25_docs: Vec<Vec<u8>> = if let Some((tbl, hits, _, _)) = eval_wand_topk(&ctx, &plan.query, win)? {
                    hits.into_iter().map(|(slot, _)| tbl.docids[slot as usize].clone()).collect()
                } else {
                    let mut v = eval_to_vec(&mut ctx, &plan.query)?;
                    v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    v.truncate(win);
                    v.into_iter().map(|(d, _)| d).collect()
                };
                let mut knn_win = knn.clone();
                knn_win.k = knn.k.max(win);
                let knn_docs = run_knn(&mut ctx, &knn_win, knn.filter.as_deref())?;
                let rc = rrf.rank_constant as f64;
                let mut scores: HashMap<Vec<u8>, f64> = HashMap::with_capacity(bm25_docs.len() + knn_docs.len());
                for (rank, d) in bm25_docs.into_iter().enumerate() {
                    *scores.entry(d).or_insert(0.0) += 1.0 / (rc + (rank + 1) as f64);
                }
                for (rank, (d, _)) in knn_docs.into_iter().enumerate() {
                    *scores.entry(d).or_insert(0.0) += 1.0 / (rc + (rank + 1) as f64);
                }
                fused = Some(scores.into_iter().collect());
            }
            if let Some(mut list) = fused {
                let total = list.len();
                let cmp = |a: &(Vec<u8>, f64), b: &(Vec<u8>, f64)| {
                    b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
                };
                if window_end_early == 0 {
                    list.clear();
                } else if window_end_early < list.len() {
                    list.select_nth_unstable_by(window_end_early - 1, cmp);
                    list.truncate(window_end_early);
                    list.sort_by(cmp);
                } else {
                    list.sort_by(cmp);
                }
                let max_score = list.first().map(|(_, s)| *s);
                let hl_terms = plan.highlight.as_ref().map(|_| super::highlight::extract_query_terms(&plan.query)).unwrap_or_default();
                let null_val = Value::Null;
                let mut hits = Vec::with_capacity(plan.size.min(list.len()));
                for (docid, score) in list.into_iter().skip(plan.from).take(plan.size) {
                    let loaded_arc = load_source_arc(&ctx, &docid);
                    let raw_source: &Value = loaded_arc.as_deref().unwrap_or(&null_val);
                    let highlight = plan.highlight.as_ref().and_then(|spec| super::highlight::build_hit_highlight(spec, raw_source, &hl_terms));
                    let source = filter_source(raw_source, &plan.source);
                    hits.push(ExecHit { docid, score: Some(score), source, highlight });
                }
                return Ok(ExecResult { total, total_exact: true, max_score, hits, aggregations: None });
            }
        }
    }
    let scored: Vec<(Vec<u8>, f64)> = if let Some(knn) = &plan.knn {
        if trivial_query {
            run_knn(&mut ctx, knn, knn.filter.as_deref())?
        } else {
            let mut combined: HashMap<Vec<u8>, f64> = eval(&mut ctx, &plan.query)?.docs;
            for (d, kscore) in run_knn(&mut ctx, knn, knn.filter.as_deref())? {
                *combined.entry(d).or_insert(0.0) += kscore * knn.boost;
            }
            combined.into_iter().collect()
        }
    } else {
        eval_to_vec(&mut ctx, &plan.query)?
    };
    // NUMERIC sort keys use the columnar doc-values (one range scan
    // per field); other/unmapped fields fall back to `_source` JSON.
    let numcols: Vec<(String, HashMap<Vec<u8>, f64>)> = sort
        .iter()
        .filter_map(|s| match s {
            SortKey::Field { field, .. }
                if meta.fields.iter().any(|f| {
                    f.name == field.as_bytes() && matches!(f.ftype, FieldType::Numeric)
                }) =>
            {
                Some((
                    field.clone(),
                    scan_numvals(store, prefix, index, field.as_bytes(), &|_| true),
                ))
            }
            _ => None,
        })
        .collect();
    let mut rows: Vec<Row> = Vec::with_capacity(scored.len());
    for (docid, score) in scored {
        let source = if by_field {
            load_source_arc(&ctx, &docid)
        } else {
            None
        };
        let keys = if by_field {
            sort.iter()
                .map(|s| match s {
                    SortKey::Field { field, .. } => {
                        if let Some(x) = numcols
                            .iter()
                            .find(|(f, _)| f == field)
                            .and_then(|(_, m)| m.get(&docid))
                        {
                            SortVal::Num(*x)
                        } else {
                            source
                                .as_deref()
                                .and_then(|v| path_get(v, field))
                                .map(sortval_of)
                                .unwrap_or(SortVal::Missing)
                        }
                    }
                    _ => SortVal::Missing,
                })
                .collect()
        } else {
            Vec::new()
        };
        rows.push(Row {
            docid,
            score,
            keys,
            source,
        });
    }
    let total = rows.len();
    let scored_reply = matches!(sort.first(), Some(SortKey::Score(_)));
    let max_score = if scored_reply && total > 0 {
        Some(
            rows.iter()
                .map(|r| r.score)
                .fold(f64::NEG_INFINITY, f64::max),
        )
    } else {
        None
    };
    let aggregations = if plan.aggs.is_empty() {
        None
    } else if let Some(fused) = super::aggs_eval::eval_aggs_fused(
        &plan.aggs,
        rows.iter().map(|r| r.docid.as_slice()),
        |docid, visit| with_source(&ctx, docid, |v| visit(v)),
    ) {
        Some(fused)
    } else {
        let loaded: Vec<Option<Arc<Value>>> = rows
            .iter()
            .map(|r| {
                r.source
                    .as_ref()
                    .map(Arc::clone)
                    .or_else(|| load_source_arc(&ctx, &r.docid))
            })
            .collect();
        let null_val = Value::Null;
        let doc_refs: Vec<&Value> = loaded
            .iter()
            .map(|s| s.as_deref().unwrap_or(&null_val))
            .collect();
        Some(super::aggs_eval::eval_aggs(&plan.aggs, &doc_refs))
    };
    let window_end = plan.from.saturating_add(plan.size);
    if window_end == 0 {
        rows.clear();
    } else if window_end < rows.len() {
        rows.select_nth_unstable_by(window_end - 1, |a, b| cmp_rows(a, b, sort));
        rows.truncate(window_end);
        rows.sort_by(|a, b| cmp_rows(a, b, sort));
    } else {
        rows.sort_by(|a, b| cmp_rows(a, b, sort));
    }
    let hl_terms = plan
        .highlight
        .as_ref()
        .map(|_| super::highlight::extract_query_terms(&plan.query))
        .unwrap_or_default();
    let mut hits = Vec::new();
    let null_val = Value::Null;
    for row in rows.into_iter().skip(plan.from).take(plan.size) {
        let loaded_arc = row.source.or_else(|| load_source_arc(&ctx, &row.docid));
        let raw_source: &Value = loaded_arc.as_deref().unwrap_or(&null_val);
        let highlight = plan
            .highlight
            .as_ref()
            .and_then(|spec| super::highlight::build_hit_highlight(spec, raw_source, &hl_terms));
        let source = filter_source(raw_source, &plan.source);
        hits.push(ExecHit {
            docid: row.docid,
            score: if scored_reply { Some(row.score) } else { None },
            source,
            highlight,
        });
    }
    Ok(ExecResult {
        total,
        total_exact: true,
        max_score,
        hits,
        aggregations,
    })
}

/// `_count` endpoint: the query tree's match count, docs unread, knn
/// ignored (v1 deviation).
pub fn count(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    meta: &IndexMeta,
    plan: &SearchPlan,
) -> Result<usize, String> {
    let mut ctx = new_ctx(store, prefix, index, meta);
    Ok(eval(&mut ctx, &plan.query)?.docs.len())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_sort_is_score_desc() {
        let low = Row {
            docid: b"a".to_vec(),
            score: 1.0,
            keys: vec![],
            source: None,
        };
        let high = Row {
            docid: b"z".to_vec(),
            score: 2.0,
            keys: vec![],
            source: None,
        };
        assert_eq!(cmp_rows(&high, &low, &DEFAULT_SORT), Ordering::Less);
        // score ties fall through to docid asc
        let tie = Row {
            docid: b"b".to_vec(),
            score: 1.0,
            keys: vec![],
            source: None,
        };
        let tie2 = Row {
            docid: b"a".to_vec(),
            score: 1.0,
            keys: vec![],
            source: None,
        };
        assert_eq!(cmp_rows(&tie, &tie2, &DEFAULT_SORT), Ordering::Greater);
    }
}
