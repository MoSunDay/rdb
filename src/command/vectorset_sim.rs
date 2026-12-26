//! VSIM: brute-force similarity search over one vector set. Every elem
//! record is decoded and scored with cosine similarity -- O(n*dim), no
//! HNSW graph is maintained (documented deviation, see COMPAT.md; that
//! also makes EF/EXPLORE/FILTER unknown options). score = (cos+1)/2 in
//! [0,1], ties broken by element byte order (ascending).

use crate::command::hash_cmd::{arity, WRONGTYPE};
use crate::command::vectorset_cmd::{parse_vector, vectorset_state, VectorSetState, ERR_COUNT};
use crate::command::zset_util::eq_ignore_case;
use crate::command::Ctx;
use crate::ds::{expire, vectorset_ds};
use crate::resp::codec::{append_array, append_bulk, append_error, append_null};
use crate::search::{ann::hnsw::{self, HnswMetric}, bm25::TopK, hot_cache, vecmath, vecmath_simd};

/// Cosine similarity lives in `search::vecmath` (shared with the FT.* KNN
/// path): zero vector -> 0 (-> VSIM score 0.5), result clamped to [-1, 1].
fn cosine(a: &[f64], b: &[f64]) -> f64 {
    vecmath::cosine(a, b)
}

/// VSIM key [COUNT n] [WITHSCORES] [WITHATTRIBS] (FP16 <blob> |
/// VALUES <v...>): options parse in ANY order, the vector spec last
/// (VALUES swallows everything after it). Missing key -> error (Redis
/// answers nil; documented deviation). Reply is a flat array: elements,
/// with attr and score interleaved per element when the flags ask for
/// them (both -> element, attr, score).
pub async fn vsim(ctx: &mut Ctx<'_>) {
    if ctx.args.is_empty() {
        arity(ctx.out, "vsim");
        return;
    }
    let key = ctx.args[0].clone();
    let dim = match vectorset_state(&ctx.shared.store, &ctx.prefix_key, &key, expire::now_ms()) {
        VectorSetState::WrongType => {
            append_error(ctx.out, WRONGTYPE);
            return;
        }
        VectorSetState::Missing => {
            append_null(ctx.out);
            return;
        }
        VectorSetState::VectorSet { dim, .. } => dim,
    };
    let mut limit: Option<u64> = None;
    let (mut want_scores, mut want_attribs) = (false, false);
    let mut query: Option<Vec<f64>> = None;
    let mut i = 1;
    while i < ctx.args.len() {
        let arg = ctx.args[i].as_slice();
        if eq_ignore_case(arg, b"COUNT") {
            let Some(raw) = ctx.args.get(i + 1) else {
                arity(ctx.out, "vsim");
                return;
            };
            match std::str::from_utf8(raw)
                .ok()
                .and_then(|t| t.parse::<u64>().ok())
            {
                Some(n) => limit = Some(n),
                None => {
                    append_error(ctx.out, ERR_COUNT);
                    return;
                }
            }
            i += 2;
        } else if eq_ignore_case(arg, b"WITHSCORES") {
            want_scores = true;
            i += 1;
        } else if eq_ignore_case(arg, b"WITHATTRIBS") {
            want_attribs = true;
            i += 1;
        } else if eq_ignore_case(arg, b"FP16") {
            let Some(blob) = ctx.args.get(i + 1) else {
                arity(ctx.out, "vsim");
                return;
            };
            match parse_vector(b"FP16", std::slice::from_ref(blob), dim) {
                Ok(v) => query = Some(v),
                Err(e) => {
                    append_error(ctx.out, e);
                    return;
                }
            }
            i += 2;
        } else if eq_ignore_case(arg, b"VALUES") {
            // Consumes ALL remaining args as the vector.
            match parse_vector(b"VALUES", &ctx.args[i + 1..], dim) {
                Ok(v) => query = Some(v),
                Err(e) => {
                    append_error(ctx.out, e);
                    return;
                }
            }
            i = ctx.args.len();
        } else {
            // Unknown option: EF/EXPLORE/FILTER are unimplemented and
            // land here too (documented deviation).
            arity(ctx.out, "vsim");
            return;
        }
    }
    let Some(query) = query else {
        arity(ctx.out, "vsim");
        return;
    };
    let mat = match hot_cache::get_or_load_vectorset(
        &ctx.shared.store,
        &ctx.prefix_key,
        &key,
        dim,
        || {
            let mut rows = Vec::new();
            vectorset_ds::for_each_elem(
                &ctx.shared.store,
                &ctx.prefix_key,
                &key,
                &mut |element, value| {
                    if let Some((vector, attr)) = vectorset_ds::decode_elem_value(value, dim) {
                        rows.push((element.to_vec(), vector, attr));
                    }
                    true
                },
            )?;
            Ok(rows)
        },
    ) {
        Ok(m) => m,
        Err(_) => {
            append_error(ctx.out, "ERR: vsim failed");
            return;
        }
    };
    let n = mat.len();
    let q_f32: Vec<f32> = query.iter().map(|&x| x as f32).collect();
    let want_n = limit.map_or(n, |l| (l as usize).min(n));
    let mut hits: Vec<(Vec<u8>, f64, Option<Vec<u8>>)> = Vec::with_capacity(want_n);
    if want_n > 0 && want_n < n && n >= hnsw::HNSW_AUTO_THRESHOLD {
        let graph = hot_cache::get_or_build_hnsw_sq8(
            &ctx.shared.store,
            &ctx.prefix_key,
            &key,
            b"vset",
            &mat,
            HnswMetric::Cosine,
        );
        for (nid, _) in crate::search::ann::hnsw_sq8::hnsw_sq8_search_rerank(
            &graph,
            &q_f32,
            &mat.data_f32,
            want_n,
            None,
        ) {
            let docid = &mat.docids[nid as usize];
            if let Ok(Some((exact_vec, attr))) =
                vectorset_ds::read_elem(&ctx.shared.store, &ctx.prefix_key, &key, docid, dim)
            {
                hits.push((docid.clone(), (cosine(&query, &exact_vec) + 1.0) / 2.0, attr));
            }
        }
    } else if want_n > 0 {
        let q_inv = vecmath_simd::inv_norm_f32(&q_f32);
        let mut sims = vec![0.0f32; n];
        vecmath_simd::batch_cosine_f32(&mat.data_f32, &mat.inv_norms, mat.dim, &q_f32, q_inv, &mut sims);
        if want_n < n && n > 64 {
            let shortlist = want_n.saturating_add(16).min(n);
            let mut top = TopK::new(shortlist);
            for (idx, &cos) in sims.iter().enumerate() {
                let score = (f64::from(cos) + 1.0) / 2.0;
                top.push(&mat.docids[idx], score);
            }
            // Rerank shortlisted finalists with exact f64 cosine for bit-exact scores.
            for h in top.finish() {
                if let Ok(Some((exact_vec, attr))) =
                    vectorset_ds::read_elem(&ctx.shared.store, &ctx.prefix_key, &key, &h.docid, dim)
                {
                    hits.push((h.docid, (cosine(&query, &exact_vec) + 1.0) / 2.0, attr));
                }
            }
        } else {
            for idx in 0..n {
                let score = if want_scores && n <= 256 {
                    match vectorset_ds::read_elem(
                        &ctx.shared.store,
                        &ctx.prefix_key,
                        &key,
                        &mat.docids[idx],
                        dim,
                    ) {
                        Ok(Some((exact_vec, _))) => (cosine(&query, &exact_vec) + 1.0) / 2.0,
                        _ => (f64::from(sims[idx]) + 1.0) / 2.0,
                    }
                } else {
                    (f64::from(sims[idx]) + 1.0) / 2.0
                };
                hits.push((mat.docids[idx].clone(), score, mat.attrs[idx].clone()));
            }
        }
    }
    hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if let Some(l) = limit {
        hits.truncate(l as usize);
    }
    let per = 1 + usize::from(want_scores) + usize::from(want_attribs);
    append_array(ctx.out, hits.len() * per);
    for (element, score, attr) in &hits {
        append_bulk(ctx.out, element);
        if want_attribs {
            match attr {
                Some(a) => append_bulk(ctx.out, a),
                None => append_null(ctx.out),
            }
        }
        if want_scores {
            // Shortest-roundtrip f64: 1.0 -> "1", 0.5 -> "0.5".
            append_bulk(ctx.out, format!("{score}").as_bytes());
        }
    }
}
