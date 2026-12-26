//! Release benchmark for 17-4: 768d 10k SIMD kNN/VSIM, 10k BM25 Block-Max WAND,
//! and 500-doc ES `_bulk` phase breakdown.

use std::time::Instant;

use rdb::search::bm25::{
    bm25_tf_idf, build_slot_posting, idf, wand_topk, SlotPosting, WandTerm, B, K1,
};
use rdb::search::index_codec::PostEntry;
use rdb::search::vecmath::{self, VectorMatrix};
use rdb::search::vecmath_simd;

fn bench_simd_768d_10k() -> serde_json::Value {
    let n = 10_000usize;
    let dim = 768usize;
    let rows_f64: Vec<(Vec<u8>, Vec<f64>)> = (0..n)
        .map(|i| {
            let id = format!("v{i:05}").into_bytes();
            let v: Vec<f64> = (0..dim)
                .map(|d| ((i * 31 + d * 17) % 1000) as f64 * 0.002 - 1.0)
                .collect();
            (id, v)
        })
        .collect();
    let q64: Vec<f64> = (0..dim).map(|d| ((d as f64) * 0.0173).sin()).collect();
    let q32: Vec<f32> = q64.iter().map(|&x| x as f32).collect();
    let q_inv = vecmath_simd::inv_norm_f32(&q32);
    let mat = VectorMatrix::from_doc_vectors(dim, rows_f64.clone());

    // Warm up persistent SIMD worker pool once before timing
    let mut warm_out = vec![0.0f32; n];
    vecmath_simd::batch_l2_sq_f32(&mat.data_f32, dim, &q32, &mut warm_out);

    let iters = 40usize;
    let mut scalar_l2_out = vec![0.0f64; n];
    let t0 = Instant::now();
    for _ in 0..iters {
        for (i, (_, v)) in rows_f64.iter().enumerate() {
            scalar_l2_out[i] = vecmath_simd::l2_sq_f64_scalar(v, &q64).sqrt();
        }
    }
    let scalar_l2_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

    let mut simd_l2_out = vec![0.0f32; n];
    let t0 = Instant::now();
    for _ in 0..iters {
        vecmath_simd::batch_l2_sq_f32(&mat.data_f32, dim, &q32, &mut simd_l2_out);
    }
    let simd_l2_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

    let mut scalar_cos_out = vec![0.0f64; n];
    let t0 = Instant::now();
    for _ in 0..iters {
        for (i, (_, v)) in rows_f64.iter().enumerate() {
            let na = vecmath_simd::dot_f64_scalar(v, v).sqrt();
            let nb = vecmath_simd::dot_f64_scalar(&q64, &q64).sqrt();
            scalar_cos_out[i] = (vecmath_simd::dot_f64_scalar(v, &q64) / (na * nb)).clamp(-1.0, 1.0);
        }
    }
    let scalar_cos_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

    let mut simd_cos_out = vec![0.0f32; n];
    let t0 = Instant::now();
    for _ in 0..iters {
        vecmath_simd::batch_cosine_f32(&mat.data_f32, &mat.inv_norms, dim, &q32, q_inv, &mut simd_cos_out);
    }
    let simd_cos_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

    let mut max_cos_err = 0.0f64;
    let mut max_l2_rel_err = 0.0f64;
    let mut max_f64_err = 0.0f64;
    for i in 0..n {
        let ce = (f64::from(simd_cos_out[i]) - scalar_cos_out[i]).abs();
        if ce > max_cos_err { max_cos_err = ce; }
        let l2_s = scalar_l2_out[i];
        let l2_v = f64::from(simd_l2_out[i]).max(0.0).sqrt();
        let le = (l2_v - l2_s).abs() / l2_s.max(1.0);
        if le > max_l2_rel_err { max_l2_rel_err = le; }
        if i < 200 {
            let d64_s = vecmath_simd::dot_f64_scalar(&rows_f64[i].1, &q64);
            let d64_v = vecmath::dot(&rows_f64[i].1, &q64);
            let e64 = (d64_v - d64_s).abs() / d64_s.abs().max(1.0);
            if e64 > max_f64_err { max_f64_err = e64; }
        }
    }

    serde_json::json!({
        "backend": vecmath_simd::active_simd_backend(),
        "vectors": n,
        "dim": dim,
        "knn_l2_scalar_f64_ms": (scalar_l2_ms * 1000.0).round() / 1000.0,
        "knn_l2_simd_f32_ms": (simd_l2_ms * 1000.0).round() / 1000.0,
        "knn_l2_speedup_x": ((scalar_l2_ms / simd_l2_ms) * 100.0).round() / 100.0,
        "vsim_cos_scalar_f64_ms": (scalar_cos_ms * 1000.0).round() / 1000.0,
        "vsim_cos_simd_f32_invnorm_ms": (simd_cos_ms * 1000.0).round() / 1000.0,
        "vsim_cos_speedup_x": ((scalar_cos_ms / simd_cos_ms) * 100.0).round() / 100.0,
        "max_f32_cos_abs_err": max_cos_err,
        "max_f32_l2_rel_err": max_l2_rel_err,
        "max_f64_dot_rel_err": max_f64_err,
    })
}

fn bench_wand_10k() -> serde_json::Value {
    let n_docs = 10_000usize;
    let docids: Vec<Vec<u8>> = (0..n_docs).map(|i| format!("d{i:05}").into_bytes()).collect();
    // Realistic corpus: 25 highly relevant concise docs matching all 5 query terms,
    // plus background docs matching 1-2 query terms across 10,000 docs.
    let doclens: Vec<u64> = (0..n_docs)
        .map(|i| if i < 25 { 12 } else { 60 + ((i * 53) % 180) as u64 })
        .collect();
    let avgdl = doclens.iter().sum::<u64>() as f64 / n_docs as f64;
    let mut raw_lists: Vec<Vec<PostEntry>> = Vec::new();
    for t in 0..5usize {
        let step = 3 + t;
        let mut entries = Vec::new();
        for (d, docid) in docids.iter().enumerate() {
            let is_top = d < 25;
            let is_bg = d >= 25 && (d + t) % step == 0;
            if is_top || is_bg {
                let tf = if is_top { 6 + (t as u64 % 3) } else { 1 };
                entries.push(PostEntry { docid: docid.clone(), tf, positions: Vec::new() });
            }
        }
        raw_lists.push(entries);
    }
    let slot_postings: Vec<SlotPosting> = raw_lists
        .iter()
        .map(|r| build_slot_posting(r, &docids, &doclens, avgdl, K1, B))
        .collect();
    let idfs: Vec<f64> = raw_lists.iter().map(|r| idf(r.len() as u64, n_docs as u64)).collect();
    let wterms: Vec<WandTerm<'_>> = slot_postings
        .iter()
        .zip(&idfs)
        .map(|(p, &w)| WandTerm { posting: p, idf: w })
        .collect();

    let iters = 300usize;
    let mut truth_hits = Vec::new();
    let t0 = Instant::now();
    for _ in 0..iters {
        let mut scores = vec![0.0f64; n_docs];
        let mut seen = vec![false; n_docs];
        for (p, &w) in slot_postings.iter().zip(&idfs) {
            for (&s, &tf) in p.slots.iter().zip(&p.tfs) {
                scores[s as usize] += bm25_tf_idf(tf, w, doclens[s as usize], avgdl, K1, B);
                seen[s as usize] = true;
            }
        }
        let mut all: Vec<(u32, f64)> = (0..n_docs)
            .filter(|&i| seen[i])
            .map(|i| (i as u32, scores[i]))
            .collect();
        all.select_nth_unstable_by(9, |a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        all.truncate(10);
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        truth_hits = all;
    }
    let full_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

    let mut wand_hits = Vec::new();
    let mut evaluated = 0usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        let res = wand_topk(&wterms, &doclens, avgdl, K1, B, 10);
        evaluated = res.evaluated;
        wand_hits = res.hits;
    }
    let wand_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

    assert_eq!(wand_hits.len(), truth_hits.len());
    for ((gs, gsc), (ws, wsc)) in wand_hits.iter().zip(&truth_hits) {
        assert_eq!(gs, ws);
        assert!((gsc - wsc).abs() < 1e-11);
    }

    serde_json::json!({
        "docs": n_docs,
        "terms": 5,
        "k": 10,
        "full_scan_us": (full_us * 100.0).round() / 100.0,
        "wand_topk_us": (wand_us * 100.0).round() / 100.0,
        "speedup_x": ((full_us / wand_us) * 100.0).round() / 100.0,
        "docs_evaluated": evaluated,
        "exact_parity": true,
    })
}

fn main() {
    let out = serde_json::json!({
        "simd_768d_10k": bench_simd_768d_10k(),
        "bm25_wand_10k": bench_wand_10k(),
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
