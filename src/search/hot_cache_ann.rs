//! Vector matrix and HNSW / SQ8 ANN cache builders for `IndexHotCache` (`32-4`).

use std::sync::Arc;

use crate::search::ann::hnsw::{self, HnswIndex, HnswMetric, HnswParams};
use crate::search::ann::hnsw_sq8::HnswSq8Index;
use crate::search::ann::{hnsw_par_build, hnsw_persist};
use crate::search::vecmath::{VectorMatrix, VectorSetRow};
use crate::store::Store;

use super::get_index_cache;

/// Lookup or load contiguous `f32`/`inv_norm` `VectorMatrix` for brute-force kNN (`17-4`).
pub fn get_or_load_vectors<F>(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    dim: u64,
    loader: F,
) -> Result<Arc<VectorMatrix>, String>
where
    F: FnOnce() -> Result<Vec<(Vec<u8>, Vec<f64>)>, String>,
{
    let idx = get_index_cache(store, prefix, index);
    if let Some((cached_dim, mat)) = idx.vectors.read().as_ref() {
        if *cached_dim == dim {
            return Ok(Arc::clone(mat));
        }
    }
    let built = Arc::new(VectorMatrix::from_doc_vectors(dim as usize, loader()?));
    *idx.vectors.write() = Some((dim, Arc::clone(&built)));
    *idx.hnsw.write() = None;
    *idx.hnsw_sq8.write() = None;
    Ok(built)
}

/// Lookup or load contiguous `f32`/`inv_norm` `VectorMatrix` for RESP `VSIM` (`17-4`).
pub fn get_or_load_vectorset<F>(
    store: &Store,
    prefix: &[u8],
    key: &[u8],
    dim: u64,
    loader: F,
) -> Result<Arc<VectorMatrix>, String>
where
    F: FnOnce() -> Result<Vec<VectorSetRow>, String>,
{
    let idx = get_index_cache(store, prefix, key);
    if let Some((cached_dim, mat)) = idx.vectors.read().as_ref() {
        if *cached_dim == dim {
            return Ok(Arc::clone(mat));
        }
    }
    let built = Arc::new(VectorMatrix::from_vectorset_rows(dim as usize, loader()?));
    *idx.vectors.write() = Some((dim, Arc::clone(&built)));
    *idx.hnsw.write() = None;
    *idx.hnsw_sq8.write() = None;
    Ok(built)
}

/// Lookup, cold-load (`RDBHNSW2`/`RDBHNSW1`), or parallel-build a compact SQ8 HNSW graph (`21-3`).
pub fn get_or_build_hnsw_sq8(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    mat: &VectorMatrix,
    metric: HnswMetric,
) -> Arc<HnswSq8Index> {
    let idx = get_index_cache(store, prefix, index);
    let dim = mat.dim as u64;
    let mcode = metric as u8;
    if let Some((cdim, cm, cached)) = idx.hnsw_sq8.read().as_ref() {
        if *cdim == dim && *cm == mcode && cached.levels.len() == mat.len() {
            return Arc::clone(cached);
        }
    }
    let fp = hnsw_persist::corpus_fingerprint(&mat.docids, mat.dim, &mat.data_f32);
    let skey = hnsw_persist::hnsw_snapshot_key(prefix, index, field);
    let ert = crate::state::lookup_extent_runtime(store);
    let (ext_ns, ext_name) = (
        format!("hnsw:{}", String::from_utf8_lossy(index)),
        String::from_utf8_lossy(field).into_owned(),
    );
    let loaded_ext = ert.as_ref().and_then(|rt| {
        crate::extent::runtime::run_extent_sync(
            rt,
            crate::extent::snapshot_store::load_snapshot(&rt.snapshot_store, &ext_ns, &ext_name, Some(fp)),
        )
        .ok()
        .flatten()
        .and_then(|(_, raw)| hnsw_persist::decode_hnsw_sq8(&raw, Some(fp)).ok())
        .filter(|g| g.metric == metric && g.levels.len() == mat.len())
    });
    let built = if let Some(loaded) = loaded_ext {
        Arc::new(loaded)
    } else {
        match hnsw_persist::load_hnsw_sq8_from_store(store, &skey, fp) {
            Ok(Some(loaded)) if loaded.metric == metric && loaded.levels.len() == mat.len() => {
                Arc::new(loaded)
            }
            _ => {
                let fresh = hnsw_par_build::hnsw_sq8_from_matrix_parallel(mat, metric, HnswParams::default());
                let saved_ext = ert.as_ref().is_some_and(|rt| {
                    let blob = hnsw_persist::encode_hnsw_sq8(&fresh, fp);
                    crate::extent::runtime::run_extent_sync(
                        rt,
                        crate::extent::snapshot_store::write_snapshot(
                            &rt.snapshot_store, &ext_ns, &ext_name, "hnsw_sq8", 1, fp, &blob,
                        ),
                    )
                    .is_ok()
                });
                if !saved_ext {
                    let _ = hnsw_persist::save_hnsw_sq8_to_store(store, &skey, &fresh, fp);
                }
                Arc::new(fresh)
            }
        }
    };
    *idx.hnsw_sq8.write() = Some((dim, mcode, Arc::clone(&built)));
    built
}

/// Lookup, cold-load from ORkv snapshot, or build an in-memory HNSW graph for `mat` (`19-2`).
pub fn get_or_build_hnsw(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    field: &[u8],
    mat: &VectorMatrix,
    metric: HnswMetric,
) -> Arc<HnswIndex> {
    let idx = get_index_cache(store, prefix, index);
    let dim = mat.dim as u64;
    let mcode = metric as u8;
    if let Some((cdim, cm, cached)) = idx.hnsw.read().as_ref() {
        if *cdim == dim && *cm == mcode && hnsw::hnsw_len(cached) == mat.len() {
            return Arc::clone(cached);
        }
    }
    let fp = hnsw_persist::corpus_fingerprint(&mat.docids, mat.dim, &mat.data_f32);
    let skey = hnsw_persist::hnsw_snapshot_key(prefix, index, field);
    let built = match hnsw_persist::load_hnsw_from_store(store, &skey, fp) {
        Ok(Some(loaded)) if loaded.metric == metric && hnsw::hnsw_len(&loaded) == mat.len() => {
            Arc::new(loaded)
        }
        _ => {
            let fresh = hnsw::hnsw_from_matrix(mat, metric, HnswParams::default());
            let _ = hnsw_persist::save_hnsw_to_store(store, &skey, &fresh, fp);
            Arc::new(fresh)
        }
    };
    *idx.hnsw.write() = Some((dim, mcode, Arc::clone(&built)));
    built
}

