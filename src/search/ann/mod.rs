//! SPANN-style disk ANN for FT VECTOR fields: centroids (plus SQ8
//! calibration) live in ONE memory-sized record per field, quantized
//! posting entries live on disk per partition, and a KNN query probes
//! the `nprobe` nearest partitions, ranks candidates by SQ8 distance
//! and RERANKS the finalists with the exact vectors from the doc
//! records (exact top-k semantics restored for the finalists).
//!
//! Partition membership is maintained incrementally by FT.ADD/FT.DEL
//! (`partition`); FT.BUILD retrains centroids + calibration over the
//! whole corpus (docs added later clamp into the existing
//! calibration). One vector field per index (v1). Centroid `members`
//! counts are build-time snapshots (informational; incremental adds do
//! not maintain them).

pub mod hnsw;
pub mod hnsw_persist;
mod kmeans;
mod partition;

pub use kmeans::{nearest, train};
pub use partition::{assign, docid_of_key, partition_add, partition_remove};

use crate::store::WriteBatch;

use crate::store::{ops, Store};

use super::bm25::TopK;
use super::index_codec::{
    ann_posting_key, ann_posting_range, centroid_key, decode_doc, doc_key, doc_range,
    encode_centroids, CentroidTable, IndexMeta,
};
use super::quant;
use super::vecmath;

use partition::{calibration_of, encode_partition, read_partition, read_table};

/// One quantized partition entry (SQ8 bytes under the field-global
/// calibration that rides in the centroid record).
#[derive(Debug, Clone, PartialEq)]
pub struct SqEntry {
    pub docid: Vec<u8>,
    pub q: Vec<u8>,
}

/// One indexed vector doc collected by FT.BUILD / brute-force KNN.
struct VecDoc {
    docid: Vec<u8>,
    vector: Vec<f64>,
}

/// Scan the index's doc records for vector docs (physical key order).
fn scan_vec_docs(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    dim: u64,
) -> Result<Vec<VecDoc>, String> {
    let (lower, upper) = doc_range(prefix, index);
    let prefix_len = prefix.len();
    let mut out = Vec::new();
    ops::for_each_from(store, &lower, false, &mut |k, v| {
        if !upper.is_empty() && k >= upper.as_slice() {
            return false;
        }
        if let (Some(docid), Some(rec)) = (docid_of_key(k, prefix_len), decode_doc(v)) {
            if rec.vector.len() == dim as usize {
                out.push(VecDoc {
                    docid,
                    vector: rec.vector,
                });
            }
        }
        true
    })?;
    Ok(out)
}

/// FT.BUILD: retrain centroids + calibration over every vector doc,
/// re-assign partitions and stamp each doc record's centroid id. Text
/// postings are untouched; previous partitions are range-deleted.
pub fn build_batch(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    meta: &IndexMeta,
    k: usize,
    iters: usize,
    seed: u64,
) -> Result<WriteBatch, String> {
    let Some((field, dim)) = super::ft_index::vector_field(meta) else {
        return Err("ERR index has no VECTOR field".to_string());
    };
    let docs = scan_vec_docs(store, prefix, index, dim)?;
    if docs.is_empty() {
        return Err("ERR no vector documents".to_string());
    }
    let vectors: Vec<Vec<f64>> = docs.iter().map(|d| d.vector.clone()).collect();
    let centroids_f32 = train(&vectors, dim as usize, k, iters, seed);
    let cal = quant::fit(&vectors, dim as usize);
    let centroids_f64: Vec<Vec<f64>> = centroids_f32
        .iter()
        .map(|c| c.iter().map(|&x| f64::from(x)).collect())
        .collect();
    let mut partitions: Vec<Vec<SqEntry>> = vec![Vec::new(); centroids_f64.len()];
    let mut members = vec![0u64; centroids_f64.len()];
    let mut batch = WriteBatch::default();
    for d in &docs {
        let (cid, _) = nearest(&centroids_f64, &d.vector);
        partitions[cid].push(SqEntry {
            docid: d.docid.clone(),
            q: quant::encode(&cal, &d.vector),
        });
        members[cid] += 1;
        let key = doc_key(prefix, index, &d.docid);
        if let Ok(Some(raw)) = ops::get_physical(store, &key) {
            if let Some(mut rec) = decode_doc(&raw) {
                rec.centroid = cid as u64;
                batch.put(key, super::index_codec::encode_doc(&rec));
            }
        }
    }
    let (lo, hi) = ann_posting_range(prefix, index, &field);
    batch.delete_range(lo, hi);
    for (cid, entries) in partitions.iter().enumerate() {
        if entries.is_empty() {
            continue;
        }
        batch.put(
            ann_posting_key(prefix, index, &field, cid as u64),
            encode_partition(dim, entries),
        );
    }
    batch.put(
        centroid_key(prefix, index, &field),
        encode_centroids(&CentroidTable {
            dim,
            centroids: centroids_f32,
            min: cal.min,
            scale: cal.scale,
            members,
        }),
    );
    Ok(batch)
}

/// Check whether a built ANN centroid table exists for `(index, field)`.
pub fn has_centroid_table(store: &Store, prefix: &[u8], index: &[u8], field: &[u8]) -> bool {
    read_table(store, prefix, index, field).ok().flatten().is_some()
}

#[allow(clippy::too_many_arguments)] // explicit slices beat a param struct here
/// KNN over the vector field: SPANN probe + exact rerank when the
/// centroid table exists, exact brute-force scan otherwise (small
/// corpora, or before the first FT.BUILD). Returns `(docid, l2)` pairs
/// best-first.
pub fn knn(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    dim: u64,
    query: &[f64],
    k: usize,
    nprobe: usize,
) -> Result<Vec<(Vec<u8>, f64)>, String> {
    let Some(table) = read_table(store, prefix, index, field)? else {
        return brute_force(store, prefix, index, field, dim, query, k);
    };
    let cal = calibration_of(&table);
    let centroids_f64: Vec<Vec<f64>> = table
        .centroids
        .iter()
        .map(|c| c.iter().map(|&x| f64::from(x)).collect())
        .collect();
    if centroids_f64.is_empty() {
        return brute_force(store, prefix, index, field, dim, query, k);
    }
    let nprobe = nprobe.clamp(1, centroids_f64.len());
    let mut order: Vec<(f64, usize)> = centroids_f64
        .iter()
        .enumerate()
        .map(|(i, c)| (vecmath::l2(c, query), i))
        .collect();
    // Distances come from user vectors / centroid means and can be NaN;
    // total_cmp gives NaN a deterministic order (last) instead of the
    // partial_cmp unwrap panicking mid-sort.
    order.sort_by(|a, b| a.0.total_cmp(&b.0));
    // SQ8 shortlist from the probed partitions, then exact rerank of
    // the finalists from the doc records' raw vectors.
    let shortlist = k.saturating_mul(4).max(k + 16);
    let mut stage1 = TopK::new(shortlist);
    for (_, cid) in order.iter().take(nprobe) {
        for e in read_partition(store, prefix, index, field, *cid as u64)? {
            let d = quant::l2_dequant(&cal, &e.q, query);
            stage1.push(&e.docid, -d); // TopK ranks score-desc: negate distance
        }
    }
    let mut ranked = TopK::new(k);
    for hit in stage1.finish() {
        if let Ok(Some(raw)) = ops::get_physical(store, &doc_key(prefix, index, &hit.docid)) {
            if let Some(rec) = decode_doc(&raw) {
                if rec.vector.len() == dim as usize {
                    ranked.push(&hit.docid, -vecmath::l2(&rec.vector, query));
                }
            }
        }
    }
    Ok(ranked
        .finish()
        .into_iter()
        .map(|h| (h.docid, -h.score))
        .collect())
}

/// Exact scan over every vector doc using contiguous `f32` `VectorMatrix` +
/// runtime-dispatched SIMD AVX2+FMA / NEON squared-L2 (`17-4`).
fn brute_force(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    dim: u64,
    query: &[f64],
    k: usize,
) -> Result<Vec<(Vec<u8>, f64)>, String> {
    if query.iter().any(|x| !x.is_finite()) {
        return Ok(Vec::new());
    }
    let mat = super::hot_cache::get_or_load_vectors(store, prefix, index, dim, || {
        Ok(scan_vec_docs(store, prefix, index, dim)?
            .into_iter()
            .map(|d| (d.docid, d.vector))
            .collect())
    })?;
    if mat.is_empty() || k == 0 {
        return Ok(Vec::new());
    }
    let q_f32: Vec<f32> = query.iter().map(|&x| x as f32).collect();
    if mat.len() >= hnsw::HNSW_AUTO_THRESHOLD && k < mat.len() {
        let graph = super::hot_cache::get_or_build_hnsw(
            store, prefix, index, field, &mat, hnsw::HnswMetric::L2Sq,
        );
        let shortlist = k.saturating_add(32).min(mat.len());
        let cands = hnsw::hnsw_search(&graph, &q_f32, shortlist, None);
        let cache = super::hot_cache::get_index_cache(store, prefix, index);
        let mut top = TopK::new(k);
        for (nid, d2_f32) in cands {
            let docid = &mat.docids[nid as usize];
            let l2 = match super::hot_cache::get_or_load_doc_in(&cache, docid, || {
                Ok(ops::get_physical(store, &doc_key(prefix, index, docid))?
                    .and_then(|raw| decode_doc(&raw)))
            }) {
                Ok(Some(rec)) if rec.vector.len() == dim as usize => vecmath::l2(&rec.vector, query),
                _ => f64::from(d2_f32).max(0.0).sqrt(),
            };
            if l2.is_finite() {
                top.push(docid, -l2);
            }
        }
        return Ok(top.finish().into_iter().map(|h| (h.docid, -h.score)).collect());
    }
    let mut dists = vec![0.0f32; mat.len()];
    super::vecmath_simd::batch_l2_sq_f32(&mat.data_f32, mat.dim, &q_f32, &mut dists);
    let mut top = TopK::new(k);
    for (idx, &d2) in dists.iter().enumerate() {
        if d2.is_finite() {
            top.push(&mat.docids[idx], -(d2 as f64));
        }
    }
    Ok(top
        .finish()
        .into_iter()
        .map(|h| (h.docid, (-h.score).max(0.0).sqrt()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::state::testutil;

    /// A NaN centroid (or NaN query component) must not panic the KNN
    /// partition probe: the NaN centroid sorts last (total_cmp), the
    /// finite partition is probed and reranked normally, and an all-NaN
    /// ordering yields no hits instead of an unwrap panic.
    #[test]
    fn knn_sorts_nan_distances_without_panicking() {
        let sh = testutil::shared_with(crate::conf::Config::default());
        let store: &Store = &sh.store;
        let prefix = &b"42/"[..];
        let index = &b"idx"[..];
        let field = &b"v"[..];
        let dim = 2u64;
        let cal = quant::Calibration {
            min: vec![0.0, 0.0],
            scale: vec![1.0, 1.0],
        };

        // Partition 0 hosts a doc at the query point; centroid 1 is NaN.
        let table = CentroidTable {
            dim,
            centroids: vec![vec![0.0, 0.0], vec![f32::NAN, 0.0]],
            min: cal.min.clone(),
            scale: cal.scale.clone(),
            members: vec![1, 0],
        };
        crate::store::set(
            &sh.store,
            b"",
            &centroid_key(prefix, index, field),
            &encode_centroids(&table),
        )
        .unwrap();
        let entry = SqEntry {
            docid: b"d1".to_vec(),
            q: quant::encode(&cal, &[0.0, 0.0]),
        };
        crate::store::set(
            &sh.store,
            b"",
            &ann_posting_key(prefix, index, field, 0),
            &encode_partition(dim, &[entry]),
        )
        .unwrap();
        let rec = crate::search::index_codec::DocRecord {
            doclen: 1,
            terms: Vec::new(),
            centroid: 0,
            vector: vec![0.0, 0.0],
            doc: Vec::new(),
        };
        crate::store::set(
            &sh.store,
            b"",
            &doc_key(prefix, index, b"d1"),
            &crate::search::index_codec::encode_doc(&rec),
        )
        .unwrap();

        let hits = knn(store, prefix, index, field, dim, &[0.0, 0.0], 1, 1).unwrap();
        assert_eq!(hits, vec![(b"d1".to_vec(), 0.0)]);

        // every distance NaN: deterministic total order, no panic, and
        // the non-finite shortlist scores are dropped.
        let hits = knn(store, prefix, index, field, dim, &[f64::NAN, 0.0], 1, 1).unwrap();
        assert!(hits.is_empty());
    }
}
