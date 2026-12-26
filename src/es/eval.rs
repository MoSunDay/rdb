//! Candidate-set evaluation for `_search` plans: every `dsl::Plan`
//! clause maps to a (docid -> score) set over the SAME kernel FT.*
//! uses -- postings + BM25 for TEXT, exact postings for KEYWORD,
//! columnar f64 doc-values for NUMERIC, SPANN/exact-L2 for knn.
//!
//! scoring deviations from real ES (kept local until COMPAT
//! catches up): KEYWORD `term` and NUMERIC `term`/`range` score a
//! CONSTANT 1.0 (no BM25, constant_score); unknown field names match
//! NOTHING instead of erroring "no field mapping"; `bool` honors
//! `minimum_should_match` (count / 0-100 percent, default 1 when
//! only shoulds are present; beside must/filter should stays additive
//! until an explicit msm>0 turns it into a gate); `match_phrase`/
//! `prefix`/`query_string` delegate to the SHARED `eval_tree`
//! kernel; `bool` with only must_not matches everything else, like
//! ES.

use std::sync::Arc;
use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::search::ann;
use crate::search::bm25::{idf, term_score, TopK};
use crate::search::ft_index::{
    read_doc_raw, read_posting_raw, read_termstat_raw, vector_field, FieldType, IndexMeta,
};
use crate::search::hot_cache::{self, IndexHotCache};
use crate::search::slot_table::DocSlotTable;
use crate::search::index_codec::PostEntry;
use crate::search::index_codec::doc_range;
use crate::search::tokenize::tokenize;
use crate::search::vecmath;
use crate::store::{ops, Store};

use super::dsl::{BoolOp, KnnPlan, MinShouldMatch, Plan, TermValue};
use crate::search::eval_tree::{eval_node, new_tree_ctx, scan_numvals};
use crate::search::query_tree::QueryNode;

/// (docid -> score) candidate set every clause evaluates to; bool
/// clauses combine these with set ops.
#[derive(Default)]
pub(super) struct Scored {
    pub(super) docs: HashMap<Vec<u8>, f64>,
}

/// Per-execute evaluation context: corpus stats + the doclen cache
/// `ft_search::run_query` also keeps (one read per doc max).
pub(super) struct EvalCtx<'a> {
    store: &'a Store,
    prefix: &'a [u8],
    index: &'a [u8],
    meta: &'a IndexMeta,
    n: u64,
    avgdl: f64,
    cache: Arc<IndexHotCache>,
}

pub(super) fn new_ctx<'a>(
    store: &'a Store,
    prefix: &'a [u8],
    index: &'a [u8],
    meta: &'a IndexMeta,
) -> EvalCtx<'a> {
    let n = meta.num_docs.max(1);
    let cache = hot_cache::get_index_cache(store, prefix, index);
    EvalCtx {
        store,
        prefix,
        index,
        meta,
        n,
        avgdl: meta.sum_doclen as f64 / n as f64,
        cache,
    }
}

/// Fast zero-HashMap evaluation into `Vec<(docid, score)>` for top-level
/// `MatchAll` and `Match(Or)` queries (`15-3`); falls back to `eval()` for
/// compound boolean trees.
/// Load (or borrow cached) dense `DocSlotTable` for this index.
pub(super) fn get_slot_table(ctx: &EvalCtx) -> Arc<DocSlotTable> {
    hot_cache::get_or_load_slot_table_in(&ctx.cache, || {
        let (lower, upper) = doc_range(ctx.prefix, ctx.index);
        let mut pairs = Vec::new();
        let _ = ops::for_each_from(ctx.store, &lower, false, &mut |k, v| {
            if !upper.is_empty() && k >= upper.as_slice() {
                return false;
            }
            if let Some(docid) = ann::docid_of_key(k, ctx.prefix.len()) {
                let dl = crate::search::index_codec::decode_doc(v)
                    .map_or(1, |r| r.doclen.max(1));
                pairs.push((docid, dl));
            }
            true
        });
        pairs
    })
}

#[inline]
fn bm25_fast(tf: u64, term_idf: f64, doclen: u64, avgdl: f64, k1: f64, b: f64) -> f64 {
    if tf == 0 {
        return 0.0;
    }
    let f = tf as f64;
    let dl = doclen as f64;
    let denom = f + k1 * (1.0 - b + b * (dl / avgdl.max(1e-9)));
    term_idf * (f * (k1 + 1.0)) / denom
}

#[inline]
fn advance_slot(docids: &[Vec<u8>], cur: &mut usize, target: &[u8]) -> Option<u32> {
    while *cur < docids.len() {
        match docids[*cur].as_slice().cmp(target) {
            std::cmp::Ordering::Less => *cur += 1,
            std::cmp::Ordering::Equal => {
                let s = *cur as u32;
                *cur += 1;
                return Some(s);
            }
            std::cmp::Ordering::Greater => return None,
        }
    }
    None
}

/// Ultra-fast zero-allocation dense-slot evaluator (`15-3`) for `MatchAll` and
/// 1/2-term `Match(Or)` queries: merges sorted postings against `DocSlotTable`
/// in a single sequential scan (zero `HashMap`, zero `Vec<u8>` clones,
/// precomputed IDF). Returns `None` to fall back to `eval_to_vec`.
pub(super) type SlotEvalResult = (Arc<DocSlotTable>, Vec<(u32, f64)>);
pub(super) fn eval_to_slots(
    ctx: &EvalCtx,
    plan: &Plan,
) -> Result<Option<SlotEvalResult>, String> {
    match plan {
        Plan::MatchAll => {
            let tbl = get_slot_table(ctx);
            let out = (0..tbl.docids.len() as u32).map(|s| (s, 1.0)).collect();
            Ok(Some((tbl, out)))
        }
        Plan::Match {
            field,
            terms,
            operator: BoolOp::Or,
        } => {
            let postings = load_match_postings(ctx, field, terms, &BoolOp::Or)?;
            if postings.is_empty() {
                let tbl = get_slot_table(ctx);
                return Ok(Some((tbl, Vec::new())));
            }
            if postings.len() > 2 {
                return Ok(None);
            }
            let tbl = get_slot_table(ctx);
            let k1 = ctx.meta.k1;
            let b = ctx.meta.b;
            let avgdl = ctx.avgdl;
            let n = ctx.n;
            let mut cur = 0usize;
            if postings.len() == 1 {
                let (df0, p0) = &postings[0];
                let idf0 = idf(*df0, n);
                let mut out = Vec::with_capacity(p0.len());
                for e in p0.iter() {
                    if let Some(slot) = advance_slot(&tbl.docids, &mut cur, &e.docid) {
                        let dl = tbl.doclens[slot as usize];
                        out.push((slot, bm25_fast(e.tf, idf0, dl, avgdl, k1, b)));
                    }
                }
                return Ok(Some((tbl, out)));
            }
            let (df0, p0) = &postings[0];
            let (df1, p1) = &postings[1];
            let idf0 = idf(*df0, n);
            let idf1 = idf(*df1, n);
            let mut out = Vec::with_capacity(p0.len().max(p1.len()));
            let (mut i, mut j) = (0usize, 0usize);
            while i < p0.len() && j < p1.len() {
                match p0[i].docid.cmp(&p1[j].docid) {
                    std::cmp::Ordering::Equal => {
                        if let Some(slot) = advance_slot(&tbl.docids, &mut cur, &p0[i].docid) {
                            let dl = tbl.doclens[slot as usize];
                            let sc = bm25_fast(p0[i].tf, idf0, dl, avgdl, k1, b)
                                + bm25_fast(p1[j].tf, idf1, dl, avgdl, k1, b);
                            out.push((slot, sc));
                        }
                        i += 1;
                        j += 1;
                    }
                    std::cmp::Ordering::Less => {
                        if let Some(slot) = advance_slot(&tbl.docids, &mut cur, &p0[i].docid) {
                            let dl = tbl.doclens[slot as usize];
                            out.push((slot, bm25_fast(p0[i].tf, idf0, dl, avgdl, k1, b)));
                        }
                        i += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        if let Some(slot) = advance_slot(&tbl.docids, &mut cur, &p1[j].docid) {
                            let dl = tbl.doclens[slot as usize];
                            out.push((slot, bm25_fast(p1[j].tf, idf1, dl, avgdl, k1, b)));
                        }
                        j += 1;
                    }
                }
            }
            while i < p0.len() {
                if let Some(slot) = advance_slot(&tbl.docids, &mut cur, &p0[i].docid) {
                    let dl = tbl.doclens[slot as usize];
                    out.push((slot, bm25_fast(p0[i].tf, idf0, dl, avgdl, k1, b)));
                }
                i += 1;
            }
            while j < p1.len() {
                if let Some(slot) = advance_slot(&tbl.docids, &mut cur, &p1[j].docid) {
                    let dl = tbl.doclens[slot as usize];
                    out.push((slot, bm25_fast(p1[j].tf, idf1, dl, avgdl, k1, b)));
                }
                j += 1;
            }
            Ok(Some((tbl, out)))
        }
        _ => Ok(None),
    }
}

pub(super) fn eval_to_vec(ctx: &mut EvalCtx, plan: &Plan) -> Result<Vec<(Vec<u8>, f64)>, String> {
    match plan {
        Plan::MatchAll => {
            let ids = cached_all_docids(ctx);
            Ok(ids.iter().map(|d| (d.clone(), 1.0)).collect())
        }
        Plan::Match {
            field,
            terms,
            operator: BoolOp::Or,
        } => eval_match_or_vec(ctx, field, terms),
        _ => Ok(eval(ctx, plan)?.docs.into_iter().collect()),
    }
}

/// b += a's scores (union with sum).
fn union_sum(a: &HashMap<Vec<u8>, f64>, b: &mut HashMap<Vec<u8>, f64>) {
    for (d, s) in a {
        *b.entry(d.clone()).or_insert(0.0) += s;
    }
}

/// Keep only keys present in both (a mutated in place).
fn retain_common(a: &mut HashMap<Vec<u8>, f64>, b: &HashMap<Vec<u8>, f64>) {
    a.retain(|d, _| b.contains_key(d));
}

pub(super) fn eval(ctx: &mut EvalCtx, plan: &Plan) -> Result<Scored, String> {
    match plan {
        Plan::MatchAll => eval_match_all(ctx),
        Plan::Match {
            field,
            terms,
            operator,
        } => eval_match(ctx, field, terms, operator),
        Plan::Term { field, value } => eval_term(ctx, field, value),
        Plan::Terms { field, values } => {
            let mut docs = HashMap::new();
            for v in values {
                union_sum(&eval_term(ctx, field, v)?.docs, &mut docs);
            }
            Ok(Scored { docs })
        }
        Plan::Range {
            field,
            gte,
            gt,
            lte,
            lt,
        } => eval_range(ctx, field, *gte, *gt, *lte, *lt),
        Plan::MatchPhrase { field, terms, raw } => eval_tree_node(
            ctx,
            &QueryNode::Phrase {
                field: Some(field.as_bytes().to_vec()),
                terms: terms.clone(),
                raw: raw.clone(),
            },
        ),
        Plan::Prefix { field, prefix } => eval_tree_node(
            ctx,
            &QueryNode::Prefix {
                field: Some(field.as_bytes().to_vec()),
                prefix: prefix.clone(),
                raw: prefix.clone(),
            },
        ),
        Plan::QueryString { node } => match node {
            // bare `*` parses to None: match-all (ES alignment)
            None => eval_match_all(ctx),
            Some(n) => eval_tree_node(ctx, n),
        },
        Plan::Bool {
            must,
            filter,
            should,
            must_not,
            msm,
        } => eval_bool(ctx, must, filter, should, must_not, msm.as_ref()),
    }
}

/// Shared-kernel bridge: the tree clauses (phrase/prefix/query_string)
/// evaluate over the SAME records via `search::eval_tree`, in their
/// own stats/doclen context (identical inputs).
fn eval_tree_node(ctx: &mut EvalCtx, node: &QueryNode) -> Result<Scored, String> {
    let mut tctx = new_tree_ctx(ctx.store, ctx.prefix, ctx.index, ctx.meta);
    Ok(Scored {
        docs: eval_node(&mut tctx, node)?,
    })
}

#[path = "eval_terms.rs"]
mod terms;
pub(super) use self::terms::eval_wand_topk;
use self::terms::{
    cached_all_docids, eval_match, eval_match_all, eval_match_or_vec, eval_range,
    eval_term, load_match_postings, required_shoulds, should_stats,
};

fn eval_bool(
    ctx: &mut EvalCtx,
    must: &[Plan],
    filter: &[Plan],
    should: &[Plan],
    must_not: &[Plan],
    msm: Option<&MinShouldMatch>,
) -> Result<Scored, String> {
    let must_s = eval_all(ctx, must)?;
    let filter_s = eval_all(ctx, filter)?;
    let should_s = eval_all(ctx, should)?;
    let not_s = eval_all(ctx, must_not)?;
    let mut docs: HashMap<Vec<u8>, f64> = HashMap::new();
    if must.is_empty() && filter.is_empty() {
        if should.is_empty() {
            // bool{must_not} / bool{}: everything minus must_not
            docs = eval(ctx, &Plan::MatchAll)?.docs;
        } else {
            // should-only: match >= required shoulds (default 1: the
            // ES union); score = sum of the MATCHED shoulds
            let required = required_shoulds(msm, should.len(), true);
            docs = should_stats(&should_s)
                .into_iter()
                .filter(|(_, (c, _))| *c as usize >= required)
                .map(|(d, (_, sc))| (d, sc))
                .collect();
        }
    } else {
        // membership = must INTERSECT filter (docs-only from filter)
        let mut member: Option<HashMap<Vec<u8>, f64>> = None;
        for s in must_s.iter().chain(&filter_s) {
            match member.as_mut() {
                None => member = Some(s.docs.clone()),
                Some(m) => retain_common(m, &s.docs),
            }
        }
        // explicit msm>0 beside must/filter turns should into a gate
        let gate = required_shoulds(msm, should.len(), false);
        let stats = if gate > 0 {
            Some(should_stats(&should_s))
        } else {
            None
        };
        for d in member.unwrap_or_default().into_keys() {
            match stats.as_ref().and_then(|m| m.get(&d)) {
                Some(req) if (req.0 as usize) >= gate => {}
                // zero matched shoulds also fails an explicit gate
                _ if gate == 0 => {}
                _ => continue,
            }
            // must scores sum; filter-only matches keep constant 1.0
            let parts: Vec<f64> = must_s
                .iter()
                .filter_map(|s| s.docs.get(&d))
                .copied()
                .collect();
            let sc = if parts.is_empty() {
                1.0
            } else {
                parts.iter().sum()
            };
            docs.insert(d, sc);
        }
        // should beside must/filter only adds score (default msm 0)
        for s in &should_s {
            for (d, x) in &s.docs {
                if let Some(e) = docs.get_mut(d) {
                    *e += x;
                }
            }
        }
    }
    for s in &not_s {
        for d in s.docs.keys() {
            docs.remove(d);
        }
    }
    Ok(Scored { docs })
}

fn eval_all(ctx: &mut EvalCtx, plans: &[Plan]) -> Result<Vec<Scored>, String> {
    plans.iter().map(|p| eval(ctx, p)).collect()
}

/// nprobe mapping for unfiltered knn (v1: num_candidates/16 clamped
/// to SPANN's useful probe range).
fn nprobe_of(num_candidates: usize) -> usize {
    (num_candidates / 16).clamp(1, 64)
}

/// knn: exact L2 over the filtered candidate set, or `ann::knn` when
/// unfiltered. Scores are 1/(1+L2) so higher sorts nearer.
pub(super) fn run_knn(
    ctx: &mut EvalCtx,
    knn: &KnnPlan,
    filter: Option<&Plan>,
) -> Result<Vec<(Vec<u8>, f64)>, String> {
    let Some((vfield, dim)) = vector_field(ctx.meta) else {
        return Err(format!("knn: index has no VECTOR field '{}'", knn.field));
    };
    if knn.field.as_bytes() != vfield {
        return Err(format!("knn: index has no VECTOR field '{}'", knn.field));
    }
    if knn.vector.len() != dim as usize {
        return Err(format!(
            "knn: query_vector dim {} does not match index dim {}",
            knn.vector.len(),
            dim
        ));
    }
    match filter {
        None => Ok(ann::knn(
            ctx.store,
            ctx.prefix,
            ctx.index,
            &vfield,
            dim,
            &knn.vector,
            knn.k,
            nprobe_of(knn.num_candidates),
        )?
        .into_iter()
        .map(|(docid, l2)| (docid, 1.0 / (1.0 + l2)))
        .collect()),
        Some(p) => {
            let candidates = eval(ctx, p)?.docs;
            let mut top = TopK::new(knn.k);
            for docid in candidates.keys() {
                if let Ok(Some(rec)) = hot_cache::get_or_load_doc_in(&ctx.cache, docid, || read_doc_raw(ctx.store, ctx.prefix, ctx.index, docid)) {
                    if rec.vector.len() == dim as usize {
                        let l2 = vecmath::l2(&rec.vector, &knn.vector);
                        top.push(docid, 1.0 / (1.0 + l2));
                    }
                }
            }
            Ok(top
                .finish()
                .into_iter()
                .map(|h| (h.docid, h.score))
                .collect())
        }
    }
}

/// Parsed source of a doc record as `Arc<Value>` via pre-fetched `IndexHotCache` (`15-3`).
pub(super) fn load_source_arc(ctx: &EvalCtx, docid: &[u8]) -> Option<Arc<Value>> {
    hot_cache::get_or_load_source_in(&ctx.cache, docid, || {
        let rec = hot_cache::get_or_load_doc_in(&ctx.cache, docid, || {
            read_doc_raw(ctx.store, ctx.prefix, ctx.index, docid)
        })
        .ok()
        .flatten()?;
        serde_json::from_slice(&rec.doc).ok()
    })
}

/// Zero-`Arc::clone` source visitor via pre-fetched `IndexHotCache` (`15-3`).
#[inline]
pub(super) fn with_source<R>(ctx: &EvalCtx, docid: &[u8], f: impl FnOnce(&Value) -> R) -> R {
    hot_cache::with_source_in(
        &ctx.cache,
        docid,
        || {
            let rec = hot_cache::get_or_load_doc_in(&ctx.cache, docid, || {
                read_doc_raw(ctx.store, ctx.prefix, ctx.index, docid)
            })
            .ok()
            .flatten()?;
            serde_json::from_slice(&rec.doc).ok()
        },
        f,
    )
}

#[cfg(test)]
#[path = "eval_tests.rs"]
mod eval_tests;
