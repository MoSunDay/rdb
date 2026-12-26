//! HNSW construction, incremental insertion, heuristic pruning, tombstone delete & rebuild (`19-2`).

use super::*;
use crate::search::vecmath::VectorMatrix;

fn set_neighbors(idx: &mut HnswIndex, node: u32, level: usize, list: &[u32]) {
    let u = node as usize;
    if level == 0 {
        let cap = idx.params.m0;
        let take = list.len().min(cap);
        let base = u * cap;
        idx.layer0[base..base + take].copy_from_slice(&list[..take]);
        idx.layer0_len[u] = take as u8;
    } else {
        let slot = &mut idx.upper[u][level - 1];
        slot.clear();
        slot.extend_from_slice(list);
    }
}

fn next_rand_unit(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    ((z >> 11).max(1) as f64) / ((1u64 << 53) as f64)
}

fn sample_level(params: HnswParams, rng: &mut u64) -> usize {
    let ml = 1.0 / (params.m.max(2) as f64).ln();
    let u = next_rand_unit(rng);
    ((-u.ln()) * ml).floor().clamp(0.0, 16.0) as usize
}

pub fn hnsw_new(dim: usize, metric: HnswMetric, params: HnswParams) -> HnswIndex {
    let m = params.m.clamp(4, 64);
    let m0 = params.m0.max(m).min(255);
    let p = HnswParams {
        m,
        m0,
        ef_construction: params.ef_construction.max(m),
        ef_search: params.ef_search.max(16),
    };
    HnswIndex {
        dim,
        metric,
        params: p,
        vectors: Vec::new(),
        inv_norms: Vec::new(),
        levels: Vec::new(),
        deleted: Vec::new(),
        dead_count: 0,
        layer0: Vec::new(),
        layer0_len: Vec::new(),
        upper: Vec::new(),
        entry_point: None,
        max_level: 0,
        rng_state: 0x243f_6a88_85a3_08d3,
    }
}

pub fn hnsw_with_capacity(
    dim: usize,
    metric: HnswMetric,
    params: HnswParams,
    cap: usize,
) -> HnswIndex {
    let mut idx = hnsw_new(dim, metric, params);
    idx.vectors.reserve(cap.saturating_mul(dim));
    idx.inv_norms.reserve(cap);
    idx.levels.reserve(cap);
    idx.deleted.reserve(cap);
    idx.layer0.reserve(cap.saturating_mul(idx.params.m0));
    idx.layer0_len.reserve(cap);
    idx.upper.reserve(cap);
    idx
}

pub fn hnsw_from_matrix(mat: &VectorMatrix, metric: HnswMetric, params: HnswParams) -> HnswIndex {
    if mat.len() >= 1_024 {
        return super::super::hnsw_par_build::hnsw_from_matrix_parallel(mat, metric, params);
    }
    let n = mat.len();
    let mut idx = hnsw_with_capacity(mat.dim, metric, params, n);
    for i in 0..n {
        let off = i * mat.dim;
        hnsw_insert_with_inv(&mut idx, &mat.data_f32[off..off + mat.dim], mat.inv_norms[i]);
    }
    idx
}

/// Malkov & Yashunin (2018) Algorithm 4 heuristic neighbor selection (`keepPruned = true`).
fn select_neighbors_heuristic(idx: &HnswIndex, cands: &[Cand], max_conn: usize) -> Vec<u32> {
    if cands.len() <= max_conn {
        return cands.iter().map(|c| c.id).collect();
    }
    let mut selected: Vec<u32> = Vec::with_capacity(max_conn);
    let mut pruned: Vec<u32> = Vec::new();
    for c in cands {
        if selected.len() >= max_conn {
            break;
        }
        let mut good = true;
        for &s in &selected {
            if dist_nodes(idx, c.id, s) < c.dist {
                good = false;
                break;
            }
        }
        if good {
            selected.push(c.id);
        } else {
            pruned.push(c.id);
        }
    }
    for id in pruned {
        if selected.len() >= max_conn {
            break;
        }
        selected.push(id);
    }
    selected
}

pub fn hnsw_insert(idx: &mut HnswIndex, vec: &[f32]) -> u32 {
    let inv = if idx.metric == HnswMetric::Cosine { vecmath_simd::inv_norm_f32(vec) } else { 0.0 };
    hnsw_insert_with_inv(idx, vec, inv)
}

pub fn hnsw_insert_with_inv(idx: &mut HnswIndex, vec: &[f32], inv_norm: f32) -> u32 {
    debug_assert_eq!(vec.len(), idx.dim);
    let id = idx.levels.len() as u32;
    let level = sample_level(idx.params, &mut idx.rng_state);
    idx.vectors.extend_from_slice(vec);
    idx.inv_norms.push(inv_norm);
    idx.levels.push(level as u8);
    idx.deleted.push(0);
    let old_l0 = idx.layer0.len();
    idx.layer0.resize(old_l0 + idx.params.m0, 0);
    idx.layer0_len.push(0);
    idx.upper.push(if level > 0 { vec![Vec::new(); level] } else { Vec::new() });

    let Some(mut ep) = idx.entry_point else {
        idx.entry_point = Some(id);
        idx.max_level = level;
        return id;
    };
    let top = idx.max_level;
    for lc in (level + 1..=top).rev() {
        let (next_ep, _) = greedy_search_upper(idx, vec, inv_norm, ep, lc);
        ep = next_ep;
    }
    let ef_c = idx.params.ef_construction;
    for lc in (0..=level.min(top)).rev() {
        let found = search_layer(idx, vec, inv_norm, ep, ef_c, lc);
        if let Some(best) = found.first() {
            ep = best.id;
        }
        let max_conn = if lc == 0 { idx.params.m0 } else { idx.params.m };
        let chosen = select_neighbors_heuristic(idx, &found, idx.params.m);
        set_neighbors(idx, id, lc, &chosen);
        for nb in chosen {
            let mut cur_nbs = neighbors_of(idx, nb, lc).to_vec();
            if cur_nbs.contains(&id) {
                continue;
            }
            cur_nbs.push(id);
            if cur_nbs.len() <= max_conn {
                set_neighbors(idx, nb, lc, &cur_nbs);
            } else {
                let mut scored: Vec<Cand> = cur_nbs
                    .into_iter()
                    .map(|other| Cand { dist: dist_nodes(idx, nb, other), id: other })
                    .collect();
                scored.sort();
                let pruned = select_neighbors_heuristic(idx, &scored, max_conn);
                set_neighbors(idx, nb, lc, &pruned);
            }
        }
    }
    if level > idx.max_level {
        idx.entry_point = Some(id);
        idx.max_level = level;
    }
    id
}

pub fn hnsw_delete(idx: &mut HnswIndex, id: u32) -> bool {
    let Some(slot) = idx.deleted.get_mut(id as usize) else { return false; };
    if *slot != 0 {
        return false;
    }
    *slot = 1;
    idx.dead_count += 1;
    true
}

/// Rebuild a compact tombstone-free graph containing only live nodes.
/// Returns `(new_index, live_old_ids)` where `live_old_ids[new_id] == old_id`.
pub fn hnsw_rebuild_live(idx: &HnswIndex) -> (HnswIndex, Vec<u32>) {
    let live = hnsw_live_len(idx);
    let mut fresh = hnsw_with_capacity(idx.dim, idx.metric, idx.params, live);
    let mut old_ids = Vec::with_capacity(live);
    for old_id in 0..idx.levels.len() {
        if idx.deleted[old_id] == 0 {
            let off = old_id * idx.dim;
            hnsw_insert_with_inv(&mut fresh, &idx.vectors[off..off + idx.dim], idx.inv_norms[old_id]);
            old_ids.push(old_id as u32);
        }
    }
    (fresh, old_ids)
}
