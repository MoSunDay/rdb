//! Term, match, range, and bool-should clause evaluators split from `es::eval` (`16-4`).

use super::*;

pub(super) fn cached_all_docids(ctx: &EvalCtx) -> Arc<Vec<Vec<u8>>> {
    hot_cache::get_or_load_all_docids_in(&ctx.cache, || {
        let (lower, upper) = doc_range(ctx.prefix, ctx.index);
        let mut ids = Vec::new();
        let _ = ops::for_each_from(ctx.store, &lower, false, &mut |k, _| {
            if !upper.is_empty() && k >= upper.as_slice() {
                return false;
            }
            if let Some(docid) = ann::docid_of_key(k, ctx.prefix.len()) {
                ids.push(docid);
            }
            true
        });
        ids
    })
}

/// Every doc record in the index, score 1.0 (ES match_all constant).
pub(super) fn eval_match_all(ctx: &EvalCtx) -> Result<Scored, String> {
    let ids = cached_all_docids(ctx);
    let mut docs = HashMap::with_capacity(ids.len());
    for d in ids.iter() {
        docs.insert(d.clone(), 1.0);
    }
    Ok(Scored { docs })
}

/// Cached doclen via pre-fetched `IndexHotCache` (zero `Arc::clone`, zero per-doc HashMap).
#[inline]
pub(super) fn doclen_of(ctx: &EvalCtx, docid: &[u8]) -> u64 {
    hot_cache::doclen_in(&ctx.cache, docid, || {
        read_doc_raw(ctx.store, ctx.prefix, ctx.index, docid)
    })
}

type DfPosting = (u64, Arc<Vec<PostEntry>>);

pub(super) fn load_match_postings(
    ctx: &EvalCtx,
    field: &str,
    terms: &[Vec<u8>],
    op: &BoolOp,
) -> Result<Vec<DfPosting>, String> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let fb = field.as_bytes();
    let mut postings = Vec::with_capacity(terms.len());
    for t in terms {
        if ctx.meta.stopwords.contains(t) {
            continue;
        }
        let stat = hot_cache::get_or_load_termstat_in(&ctx.cache, fb, t, || {
            read_termstat_raw(ctx.store, ctx.prefix, ctx.index, fb, t)
        })?;
        let posting = hot_cache::get_or_load_posting_in(&ctx.cache, fb, t, || {
            read_posting_raw(ctx.store, ctx.prefix, ctx.index, fb, t)
        })?;
        if stat.df == 0 || posting.is_empty() {
            if *op == BoolOp::And {
                return Ok(Vec::new());
            }
            continue;
        }
        postings.push((stat.df, posting));
    }
    Ok(postings)
}

/// Sorted linear merge for 1-term and 2-term `Match(Or)` queries (zero `HashMap`,
/// zero hashing, single sequential pass over sorted postings).
pub(super) fn eval_match_or_vec(
    ctx: &mut EvalCtx,
    field: &str,
    terms: &[Vec<u8>],
) -> Result<Vec<(Vec<u8>, f64)>, String> {
    let postings = load_match_postings(ctx, field, terms, &BoolOp::Or)?;
    if postings.is_empty() {
        return Ok(Vec::new());
    }
    if postings.len() == 1 {
        let (df, p) = &postings[0];
        let mut out = Vec::with_capacity(p.len());
        for e in p.iter() {
            let dl = doclen_of(ctx, &e.docid);
            let sc = term_score(e.tf, *df, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b);
            out.push((e.docid.clone(), sc));
        }
        return Ok(out);
    }
    if postings.len() == 2 {
        let (df0, p0) = &postings[0];
        let (df1, p1) = &postings[1];
        let mut out = Vec::with_capacity(p0.len().max(p1.len()));
        let (mut i, mut j) = (0usize, 0usize);
        while i < p0.len() && j < p1.len() {
            match p0[i].docid.cmp(&p1[j].docid) {
                std::cmp::Ordering::Equal => {
                    let dl = doclen_of(ctx, &p0[i].docid);
                    let sc = term_score(p0[i].tf, *df0, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b)
                        + term_score(p1[j].tf, *df1, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b);
                    out.push((p0[i].docid.clone(), sc));
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => {
                    let dl = doclen_of(ctx, &p0[i].docid);
                    let sc = term_score(p0[i].tf, *df0, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b);
                    out.push((p0[i].docid.clone(), sc));
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    let dl = doclen_of(ctx, &p1[j].docid);
                    let sc = term_score(p1[j].tf, *df1, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b);
                    out.push((p1[j].docid.clone(), sc));
                    j += 1;
                }
            }
        }
        while i < p0.len() {
            let dl = doclen_of(ctx, &p0[i].docid);
            let sc = term_score(p0[i].tf, *df0, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b);
            out.push((p0[i].docid.clone(), sc));
            i += 1;
        }
        while j < p1.len() {
            let dl = doclen_of(ctx, &p1[j].docid);
            let sc = term_score(p1[j].tf, *df1, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b);
            out.push((p1[j].docid.clone(), sc));
            j += 1;
        }
        return Ok(out);
    }
    Ok(eval_match(ctx, field, terms, &BoolOp::Or)?.docs.into_iter().collect())
}

/// BM25 over one field's postings: Or unions and sums, And intersects
/// the postings and sums each term's score for the surviving docs.
pub(super) fn eval_match(
    ctx: &mut EvalCtx,
    field: &str,
    terms: &[Vec<u8>],
    op: &BoolOp,
) -> Result<Scored, String> {
    let postings = load_match_postings(ctx, field, terms, op)?;
    if postings.is_empty() {
        return Ok(Scored::default());
    }
    let mut docs = HashMap::with_capacity(postings[0].1.len());
    if *op == BoolOp::And {
        let per_term: Vec<(u64, HashMap<&[u8], u64>)> = postings
            .iter()
            .map(|(df, p)| (*df, p.iter().map(|e| (e.docid.as_slice(), e.tf)).collect()))
            .collect();
        let mut ids: HashSet<&[u8]> = per_term[0].1.keys().copied().collect();
        for (_, tfm) in &per_term[1..] {
            ids.retain(|d| tfm.contains_key(d));
        }
        for d in ids {
            let dl = doclen_of(ctx, d);
            let sc = per_term
                .iter()
                .map(|(df, tfm)| {
                    term_score(tfm[d], *df, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b)
                })
                .sum();
            docs.insert(d.to_vec(), sc);
        }
    } else {
        for (df, posting) in &postings {
            for e in posting.iter() {
                let dl = doclen_of(ctx, &e.docid);
                let sc = term_score(e.tf, *df, dl, ctx.avgdl, ctx.n, ctx.meta.k1, ctx.meta.b);
                if let Some(v) = docs.get_mut(&e.docid) {
                    *v += sc;
                } else {
                    docs.insert(e.docid.clone(), sc);
                }
            }
        }
    }
    Ok(Scored { docs })
}

/// Normalize a `term` value for a TEXT field: tokenize; a single token
/// (the tokenizer lowercases latin) is the posting key, anything else
/// falls back to the lowercased raw bytes.
pub(super) fn text_term_bytes(raw: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(raw) {
        Ok(s) => {
            let toks = tokenize(s);
            if toks.len() == 1 {
                toks.into_iter()
                    .next()
                    .map_or_else(|| s.to_lowercase().into_bytes(), String::into_bytes)
            } else {
                s.to_lowercase().into_bytes()
            }
        }
        Err(_) => raw.to_vec(),
    }
}

pub(super) fn eval_term(ctx: &mut EvalCtx, field: &str, value: &TermValue) -> Result<Scored, String> {
    let ftype = ctx
        .meta
        .fields
        .iter()
        .find(|f| f.name == field.as_bytes())
        .map(|f| &f.ftype);
    match (ftype, value) {
        // TEXT: BM25-scored posting of the normalized single term.
        (Some(FieldType::Text), TermValue::Bytes(b)) => {
            let term = text_term_bytes(b);
            if term.is_empty() {
                Ok(Scored::default())
            } else {
                eval_match(ctx, field, std::slice::from_ref(&term), &BoolOp::Or)
            }
        }
        // KEYWORD: exact bytes, constant_score 1.0 (v1 deviation).
        (Some(FieldType::Keyword), TermValue::Bytes(b)) => {
            let posting = hot_cache::get_or_load_posting_in(&ctx.cache, field.as_bytes(), b, || read_posting_raw(ctx.store, ctx.prefix, ctx.index, field.as_bytes(), b))?;
            let docs = posting.iter().map(|e| (e.docid.clone(), 1.0)).collect();
            Ok(Scored { docs })
        }
        // NUMERIC: f64 doc-value equality (exact LE roundtrip).
        (Some(FieldType::Numeric), TermValue::Number(x)) => {
            let docs = scan_numvals(ctx.store, ctx.prefix, ctx.index, field.as_bytes(), &|v| {
                v == *x
            })
            .into_keys()
            .map(|d| (d, 1.0))
            .collect();
            Ok(Scored { docs })
        }
        // Unknown field / type mismatch: empty set (ES would 404 the
        // field mapping; v1 documents this as match-nothing).
        _ => Ok(Scored::default()),
    }
}

/// Range over a NUMERIC field's doc-values; non-numeric fields (or
/// missing mappings) match nothing (v1 deviation).
pub(super) fn eval_range(
    ctx: &EvalCtx,
    field: &str,
    gte: Option<f64>,
    gt: Option<f64>,
    lte: Option<f64>,
    lt: Option<f64>,
) -> Result<Scored, String> {
    let numeric = ctx
        .meta
        .fields
        .iter()
        .any(|f| f.name == field.as_bytes() && matches!(f.ftype, FieldType::Numeric));
    if !numeric {
        return Ok(Scored::default());
    }
    // canonical scan_numvals: keep 谓词组合四个界，值 -> 1.0 进 Scored
    let docs = scan_numvals(ctx.store, ctx.prefix, ctx.index, field.as_bytes(), &|v| {
        gte.is_none_or(|b| v >= b)
            && gt.is_none_or(|b| v > b)
            && lte.is_none_or(|b| v <= b)
            && lt.is_none_or(|b| v < b)
    })
    .into_keys()
    .map(|d| (d, 1.0))
    .collect();
    Ok(Scored { docs })
}

/// How many should clauses a doc must match. Default: 1 when only
/// shoulds are present (union semantics), 0 beside must/filter
/// (additive). A percent rounds to nearest, floored at 1 (ES).
pub(super) fn required_shoulds(msm: Option<&MinShouldMatch>, n_should: usize, only_should: bool) -> usize {
    let n = n_should as u64;
    match msm {
        None => usize::from(only_should),
        Some(MinShouldMatch::Count(k)) => (*k).min(n) as usize,
        Some(MinShouldMatch::Percent(p)) => ((n * *p as u64 + 50) / 100).max(1).min(n) as usize,
    }
}

/// Per-doc matched-should count and summed score over the should
/// clause results.
pub(super) fn should_stats(should_s: &[Scored]) -> HashMap<Vec<u8>, (u32, f64)> {
    let mut stats: HashMap<Vec<u8>, (u32, f64)> = HashMap::new();
    for s in should_s {
        for (d, x) in &s.docs {
            let e = stats.entry(d.clone()).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += *x;
        }
    }
    stats
}

