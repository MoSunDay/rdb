//! Unit tests for pure-Rust HNSW graph index + ORkv snapshot persistence (`19-2`).

use super::*;
use crate::search::ann::hnsw_persist::{
    corpus_fingerprint, decode_hnsw, encode_hnsw, hnsw_snapshot_key, load_hnsw_from_store,
    save_hnsw_to_store,
};
use crate::state::testutil;

fn gen_clustered_pair(
    n: usize,
    nq: usize,
    dim: usize,
    clusters: usize,
    seed: u64,
) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
    let mut s = seed;
    let mut next_f = || -> f32 {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        ((z >> 40) as f32 / ((1u32 << 24) as f32)) * 2.0 - 1.0
    };
    let centroids: Vec<Vec<f32>> = (0..clusters)
        .map(|_| {
            let mut v: Vec<f32> = (0..dim).map(|_| next_f()).collect();
            let inv = vecmath_simd::inv_norm_f32(&v);
            for x in &mut v { *x *= inv; }
            v
        })
        .collect();
    let sample = |k: usize, next_f: &mut dyn FnMut() -> f32| -> Vec<Vec<f32>> {
        (0..k)
            .map(|i| {
                let c = &centroids[i % clusters];
                let mut v: Vec<f32> = c.iter().map(|&x| x + 0.12 * next_f()).collect();
                let inv = vecmath_simd::inv_norm_f32(&v);
                for x in &mut v { *x *= inv; }
                v
            })
            .collect()
    };
    let corpus = sample(n, &mut next_f);
    let queries = sample(nq, &mut next_f);
    (corpus, queries)
}

fn brute_topk(vecs: &[Vec<f32>], q: &[f32], k: usize, metric: HnswMetric, deleted: &[bool]) -> Vec<u32> {
    let q_inv = vecmath_simd::inv_norm_f32(q);
    let mut scored: Vec<(f32, u32)> = vecs
        .iter()
        .enumerate()
        .filter(|(i, _)| !deleted[*i])
        .map(|(i, v)| {
            let d = match metric {
                HnswMetric::L2Sq => vecmath_simd::l2_sq_f32(q, v),
                HnswMetric::Cosine => {
                    1.0 - vecmath_simd::cosine_with_norm_f32(q, q_inv, v, vecmath_simd::inv_norm_f32(v))
                }
                HnswMetric::Dot => -vecmath_simd::dot_f32(q, v),
            };
            (d, i as u32)
        })
        .collect();
    scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(k).map(|(_, id)| id).collect()
}

#[test]
fn hnsw_recall_at_10_exceeds_97pct_for_l2_and_cosine() {
    let (n, dim) = (2_000, 128);
    let (vecs, queries) = gen_clustered_pair(n, 30, dim, 32, 0x1902_1111);
    let deleted = vec![false; n];

    for metric in [HnswMetric::L2Sq, HnswMetric::Cosine] {
        let mut idx = hnsw_with_capacity(dim, metric, HnswParams::default(), n);
        for v in &vecs {
            hnsw_insert(&mut idx, v);
        }
        let mut hits = 0usize;
        for q in &queries {
            let truth = brute_topk(&vecs, q, 10, metric, &deleted);
            let got: Vec<u32> = hnsw_search(&idx, q, 10, None).into_iter().map(|(id, _)| id).collect();
            for id in &got {
                if truth.contains(id) {
                    hits += 1;
                }
            }
        }
        let recall = hits as f64 / (queries.len() * 10) as f64;
        assert!(recall >= 0.97, "metric={metric:?} recall@10={recall:.4} < 0.97");
    }
}

#[test]
fn hnsw_tombstone_delete_skips_dead_and_rebuilds_over_25pct() {
    let (n, dim) = (400, 64);
    let (vecs, _) = gen_clustered_pair(n, 0, dim, 16, 0x1902_3333);
    let mut idx = hnsw_with_capacity(dim, HnswMetric::L2Sq, HnswParams::default(), n);
    for v in &vecs {
        hnsw_insert(&mut idx, v);
    }
    let mut deleted = vec![false; n];
    for id in 0..120u32 {
        assert!(hnsw_delete(&mut idx, id));
        deleted[id as usize] = true;
    }
    assert!(!hnsw_delete(&mut idx, 0), "double delete returns false");
    assert!(hnsw_needs_rebuild(&idx), "120/400 = 30% > 25% must trigger rebuild");

    for q in &vecs[0..10] {
        let res = hnsw_search(&idx, q, 10, None);
        assert_eq!(res.len(), 10);
        for (id, _) in &res {
            assert!(!deleted[*id as usize], "deleted node {id} leaked into search results");
        }
    }

    let (rebuilt, old_ids) = hnsw_rebuild_live(&idx);
    assert_eq!(hnsw_len(&rebuilt), 280);
    assert_eq!(hnsw_live_len(&rebuilt), 280);
    assert!(!hnsw_needs_rebuild(&rebuilt));
    assert_eq!(old_ids.len(), 280);
    assert_eq!(old_ids[0], 120);

    let q = &vecs[150];
    let truth = brute_topk(&vecs, q, 5, HnswMetric::L2Sq, &deleted);
    let got: Vec<u32> = hnsw_search(&rebuilt, q, 5, None)
        .into_iter()
        .map(|(nid, _)| old_ids[nid as usize])
        .collect();
    assert_eq!(got[0], truth[0]);
}

#[test]
fn hnsw_binary_snapshot_persists_and_recovers_from_orkv() {
    let (n, dim) = (500, 64);
    let (vecs, _) = gen_clustered_pair(n, 0, dim, 16, 0x1902_4444);
    let mut idx = hnsw_with_capacity(dim, HnswMetric::Cosine, HnswParams::default(), n);
    for v in &vecs {
        hnsw_insert(&mut idx, v);
    }
    assert!(hnsw_delete(&mut idx, 7));

    let docids: Vec<Vec<u8>> = (0..n).map(|i| format!("doc_{i:04}").into_bytes()).collect();
    let fp = corpus_fingerprint(&docids, dim, &idx.vectors);
    let encoded = encode_hnsw(&idx, fp);
    let decoded = decode_hnsw(&encoded, Some(fp)).expect("decode valid snapshot");
    assert_eq!(hnsw_len(&decoded), n);
    assert_eq!(decoded.dead_count, 1);
    assert!(hnsw_is_deleted(&decoded, 7));

    // Bit-exact search parity before and after snapshot roundtrip
    let q = &vecs[42];
    assert_eq!(hnsw_search(&idx, q, 10, None), hnsw_search(&decoded, q, 10, None));

    // Corrupt byte fails CRC check cleanly
    let mut corrupt = encoded.clone();
    corrupt[20] ^= 0xff;
    assert!(decode_hnsw(&corrupt, Some(fp)).is_err());

    // Store persistence round-trip & stale fingerprint rejection
    let sh = testutil::shared_with(crate::conf::Config::default());
    let key = hnsw_snapshot_key(b"kv/", b"idx", b"emb");
    assert!(key.starts_with(crate::search::ann::hnsw_persist::HNSW_SNAPSHOT_ROOT));
    save_hnsw_to_store(&sh.store, &key, &idx, fp).unwrap();
    let loaded = load_hnsw_from_store(&sh.store, &key, fp).unwrap().expect("snapshot hit");
    assert_eq!(hnsw_search(&idx, q, 10, None), hnsw_search(&loaded, q, 10, None));
    assert!(load_hnsw_from_store(&sh.store, &key, fp ^ 1).unwrap().is_none());

    // In-place vector mutation with identical docids must invalidate snapshot (`20-1`).
    let mut mutated = idx.vectors.clone();
    mutated[0] += 1.25;
    let fp_mut = corpus_fingerprint(&docids, dim, &mutated);
    assert_ne!(fp, fp_mut);
    assert!(load_hnsw_from_store(&sh.store, &key, fp_mut).unwrap().is_none());

    // Delete by index prefix removes persisted snapshot cleanly.
    crate::search::ann::hnsw_persist::delete_hnsw_for_index(&sh.store, b"kv/", b"idx");
    assert!(load_hnsw_from_store(&sh.store, &key, fp).unwrap().is_none());
}

#[test]
fn hnsw_filtered_high_selectivity_fallback_never_under_returns() {
    let dim = 16;
    let n = 400usize;
    let (vecs, _) = gen_clustered_pair(n, 0, dim, 16, 0x2001_55aa);
    let params = HnswParams { m: 8, m0: 16, ef_construction: 40, ef_search: 24 };
    let mut idx = hnsw_with_capacity(dim, HnswMetric::L2Sq, params, n);
    for v in &vecs {
        hnsw_insert(&mut idx, v);
    }
    let query = &vecs[0];
    // Only 8 matching nodes out of 400 (2% selectivity), request k = 6.
    let pred = |id: u32| id % 50 == 7;
    let got = hnsw_search_filtered(&idx, query, 6, Some(16), pred);
    assert_eq!(got.len(), 6, "high-selectivity filtered search must return all 6 matches");
    for &(id, _) in &got {
        assert!(pred(id));
    }
    // Non-finite query safely returns empty.
    let mut bad_q = query.clone();
    bad_q[0] = f32::NAN;
    assert!(hnsw_search(&idx, &bad_q, 5, None).is_empty());
}

#[test]
fn sq8_simd_dot_parity_and_parallel_build_recall_and_v2_compat() {
    use crate::search::ann::hnsw_par_build::hnsw_sq8_from_matrix_parallel;
    use crate::search::ann::hnsw_persist::{decode_hnsw_sq8, encode_hnsw_sq8};
    use crate::search::ann::hnsw_sq8::{
        dot_u8_i8, dot_u8_i8_scalar, hnsw_sq8_search_rerank, sq8_memory_bytes,
    };

    // 1. Exact AVX2/NEON vs scalar parity across arbitrary dims including edge values (0,255)x(-64,64).
    for dim in [1usize, 7, 15, 16, 31, 32, 63, 64, 129, 768, 773] {
        let a: Vec<u8> = (0..dim).map(|i| if i % 5 == 0 { 255 } else { ((i * 37) % 256) as u8 }).collect();
        let b: Vec<i8> = (0..dim).map(|i| if i % 4 == 0 { -64 } else if i % 4 == 1 { 64 } else { (((i * 19) % 129) as i32 - 64) as i8 }).collect();
        assert_eq!(dot_u8_i8(&a, &b), dot_u8_i8_scalar(&a, &b), "dot parity dim={dim}");
    }

    // 2. Parallel SQ8 HNSW build achieves Recall@10 >= 0.97 on L2Sq and Cosine + RDBHNSW2 & RDBHNSW1 compat.
    let (corpus, queries) = gen_clustered_pair(2_000, 20, 64, 16, 0x213c_0de1);
    let mat = crate::search::vecmath::VectorMatrix {
        dim: 64,
        docids: (0..corpus.len()).map(|i| format!("d{i}").into_bytes()).collect(),
        data_f32: corpus.iter().flatten().copied().collect(),
        inv_norms: corpus.iter().map(|v| vecmath_simd::inv_norm_f32(v)).collect(),
        attrs: vec![None; corpus.len()],
    };
    let deleted = vec![false; corpus.len()];
    let params = HnswParams { m: 16, m0: 32, ef_construction: 100, ef_search: 96 };
    for metric in [HnswMetric::L2Sq, HnswMetric::Cosine] {
        let sq8 = hnsw_sq8_from_matrix_parallel(&mat, metric, params);
        assert!(sq8_memory_bytes(&sq8) < mat.data_f32.len() * 4);
        let mut hits = 0usize;
        for q in &queries {
            let gt = brute_topk(&corpus, q, 10, metric, &deleted);
            let got: Vec<u32> = hnsw_sq8_search_rerank(&sq8, q, &mat.data_f32, 10, None)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            hits += got.iter().filter(|id| gt.contains(id)).count();
        }
        let recall = hits as f64 / (queries.len() * 10) as f64;
        assert!(recall >= 0.97, "parallel SQ8 recall={recall:.4} for {metric:?}");

        // RDBHNSW2 roundtrip + corruption detection.
        let fp = corpus_fingerprint(&mat.docids, mat.dim, &mat.data_f32);
        let snap_v2 = encode_hnsw_sq8(&sq8, fp);
        assert_eq!(&snap_v2[..8], b"RDBHNSW2");
        let dec_v2 = decode_hnsw_sq8(&snap_v2, Some(fp)).expect("decode RDBHNSW2");
        assert_eq!(
            hnsw_sq8_search_rerank(&sq8, &queries[0], &mat.data_f32, 10, None),
            hnsw_sq8_search_rerank(&dec_v2, &queries[0], &mat.data_f32, 10, None)
        );
        let mut bad = snap_v2.clone();
        bad[40] ^= 0xff;
        assert!(decode_hnsw_sq8(&bad, Some(fp)).is_err());

        // Legacy RDBHNSW1 snapshot seamlessly loads into HnswSq8Index.
        let f32_idx = hnsw_from_matrix(&mat, metric, params);
        let snap_v1 = encode_hnsw(&f32_idx, fp);
        let from_v1 = decode_hnsw_sq8(&snap_v1, Some(fp)).expect("decode legacy RDBHNSW1 into SQ8");
        assert_eq!(from_v1.levels.len(), mat.len());
    }
}
