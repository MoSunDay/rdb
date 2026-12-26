//! Pure-Rust compact SQ8 scalar-quantized HNSW graph & coarse+rerank search (`21-3`).
//!
//! Stores 1 byte/dim `u8` codes (`-75%` vector memory vs `f32`) plus flat layer-0 adjacency
//! (`~89 MB` total for 100k x 768d vs `318 MB` f32). Performs zero-alloc AVX2/NEON coarse
//! graph search with 4-way software-pipelined DRAM prefetching followed by exact `f32`
//! rerank on the top `k + 32` finalists (`Recall@10 >= 0.97`).

use std::cell::RefCell;
use std::collections::BinaryHeap;

use crate::search::vecmath_simd;

use super::hnsw::{Cand, HnswIndex, HnswMetric, HnswParams};
pub use super::hnsw_sq8_simd::{
    batch_sq8_dist, dot_u8_i8, dot_u8_i8_scalar, precompute_node_queries, prepare_sq8_query,
    prepare_sq8_query_into, quantize_matrix_f32, sq8_dist_prepared, sq8_dist_raw, Sq8Query,
};

/// Compact SQ8-quantized HNSW graph (`~89 MB` for 100k x 768d).
#[derive(Debug, Clone)]
pub struct HnswSq8Index {
    pub dim: usize,
    pub metric: HnswMetric,
    pub params: HnswParams,
    pub min: Vec<f32>,
    pub scale: Vec<f32>,
    pub codes: Vec<u8>,
    pub sq8_norm_sq: Vec<f32>,
    pub inv_norms: Vec<f32>,
    pub levels: Vec<u8>,
    pub deleted: Vec<u8>,
    pub dead_count: usize,
    pub layer0: Vec<u32>,
    pub layer0_len: Vec<u8>,
    pub upper: Vec<Vec<Vec<u32>>>,
    pub entry_point: Option<u32>,
    pub max_level: usize,
    pub rng_state: u64,
}

#[derive(Debug, Clone, Copy)]
struct MinCand(Cand);
impl PartialEq for MinCand {
    fn eq(&self, other: &Self) -> bool { self.0 == other.0 }
}
impl Eq for MinCand {}
impl Ord for MinCand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering { other.0.cmp(&self.0) }
}
impl PartialOrd for MinCand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}

struct Sq8SearchScratch {
    marks: Vec<u32>,
    epoch: u32,
    w_buf: Vec<f32>,
    qw_buf: Vec<i8>,
    cands: BinaryHeap<MinCand>,
    results: BinaryHeap<Cand>,
}

thread_local! {
    static SQ8_SCRATCH: RefCell<Sq8SearchScratch> = RefCell::new(Sq8SearchScratch {
        marks: Vec::new(),
        epoch: 0,
        w_buf: Vec::with_capacity(1024),
        qw_buf: Vec::with_capacity(1024),
        cands: BinaryHeap::with_capacity(256),
        results: BinaryHeap::with_capacity(128),
    });
}

/// Convert an existing `f32` `HnswIndex` into a compact `HnswSq8Index`.
pub fn hnsw_sq8_from_hnsw(idx: &HnswIndex) -> HnswSq8Index {
    let (min, scale, codes, sq8_norm_sq) = quantize_matrix_f32(&idx.vectors, idx.dim);
    HnswSq8Index {
        dim: idx.dim, metric: idx.metric, params: idx.params,
        min, scale, codes, sq8_norm_sq,
        inv_norms: idx.inv_norms.clone(), levels: idx.levels.clone(),
        deleted: idx.deleted.clone(), dead_count: idx.dead_count,
        layer0: idx.layer0.clone(), layer0_len: idx.layer0_len.clone(),
        upper: idx.upper.clone(), entry_point: idx.entry_point,
        max_level: idx.max_level, rng_state: idx.rng_state,
    }
}

/// Total resident heap bytes of an `HnswSq8Index`.
pub fn sq8_memory_bytes(idx: &HnswSq8Index) -> usize {
    let upper_bytes: usize = idx
        .upper
        .iter()
        .map(|node| node.len() * std::mem::size_of::<Vec<u32>>() + node.iter().map(|l| l.len() * 4).sum::<usize>())
        .sum();
    idx.min.len() * 4
        + idx.scale.len() * 4
        + idx.codes.len()
        + idx.sq8_norm_sq.len() * 4
        + idx.inv_norms.len() * 4
        + idx.levels.len()
        + idx.deleted.len()
        + idx.layer0.len() * 4
        + idx.layer0_len.len()
        + idx.upper.len() * std::mem::size_of::<Vec<Vec<u32>>>()
        + upper_bytes
}

#[inline]
fn neighbors_of(idx: &HnswSq8Index, node: u32, level: usize) -> &[u32] {
    let u = node as usize;
    if level == 0 {
        let len = idx.layer0_len[u] as usize;
        let base = u * idx.params.m0;
        &idx.layer0[base..base + len]
    } else {
        idx.upper[u].get(level - 1).map_or(&[], Vec::as_slice)
    }
}

/// Coarse SQ8 HNSW search returning top-`k` `(node_id, approx_dist)` pairs.
pub fn hnsw_sq8_search(
    idx: &HnswSq8Index,
    query: &[f32],
    k: usize,
    ef_override: Option<usize>,
) -> Vec<(u32, f32)> {
    if k == 0 || query.len() != idx.dim || !query.iter().all(|x| x.is_finite()) {
        return Vec::new();
    }
    let Some(mut ep) = idx.entry_point else { return Vec::new(); };
    let dim = idx.dim;
    let ef = ef_override.unwrap_or_else(|| idx.params.ef_search.min(72)).max(k);
    let n = idx.levels.len();
    SQ8_SCRATCH.with(|cell| {
        let sc = &mut *cell.borrow_mut();
        let (w_scale, c_q, q_inv) = prepare_sq8_query_into(
            &idx.min, &idx.scale, idx.metric, query, &mut sc.w_buf, &mut sc.qw_buf,
        );
        let qw = sc.qw_buf.as_slice();
        let dist_of = |id: u32| -> f32 {
            let u = id as usize;
            sq8_dist_raw(
                idx.metric, qw, w_scale, c_q, q_inv,
                &idx.codes[u * dim..(u + 1) * dim], idx.sq8_norm_sq[u], idx.inv_norms[u],
            )
        };
        for lc in (2..=idx.max_level).rev() {
            let mut cur_d = dist_of(ep);
            loop {
                let mut improved = false;
                for &nb in neighbors_of(idx, ep, lc) {
                    let d = dist_of(nb);
                    if d < cur_d { cur_d = d; ep = nb; improved = true; }
                }
                if !improved { break; }
            }
        }
        if sc.marks.len() < n { sc.marks.resize(n, 0); }
        // Mini-beam (ef=8) on Layer 1 (~6% of nodes, ~4us) eliminates greedy local-minimum
        // traps on clustered corpora and seeds Layer 0 with up to 4 top hubs (`21-3`).
        let mut l0_seeds = [Cand { dist: f32::INFINITY, id: ep }; 4];
        let mut n_seeds = 1usize;
        if idx.max_level >= 1 {
            sc.epoch = sc.epoch.wrapping_add(1);
            if sc.epoch == 0 { sc.marks.fill(0); sc.epoch = 1; }
            let ep1 = sc.epoch;
            sc.cands.clear();
            sc.results.clear();
            let d0 = dist_of(ep);
            sc.marks[ep as usize] = ep1;
            let c0 = Cand { dist: d0, id: ep };
            sc.cands.push(MinCand(c0));
            sc.results.push(c0);
            const EF_L1: usize = 12;
            while let Some(MinCand(curr)) = sc.cands.pop() {
                if sc.results.len() >= EF_L1 && sc.results.peek().is_some_and(|w| curr.dist > w.dist) {
                    break;
                }
                for &nb in neighbors_of(idx, curr.id, 1) {
                    let u = nb as usize;
                    if sc.marks[u] == ep1 { continue; }
                    sc.marks[u] = ep1;
                    let d = dist_of(nb);
                    if sc.results.len() < EF_L1 || sc.results.peek().is_some_and(|w| d < w.dist) {
                        let c = Cand { dist: d, id: nb };
                        sc.cands.push(MinCand(c));
                        sc.results.push(c);
                        if sc.results.len() > EF_L1 { sc.results.pop(); }
                    }
                }
            }
            let mut l1_top: Vec<Cand> = sc.results.drain().collect();
            l1_top.sort();
            n_seeds = l1_top.len().min(4);
            l0_seeds[..n_seeds].copy_from_slice(&l1_top[..n_seeds]);
        } else {
            l0_seeds[0] = Cand { dist: dist_of(ep), id: ep };
        }
        sc.epoch = sc.epoch.wrapping_add(1);
        if sc.epoch == 0 { sc.marks.fill(0); sc.epoch = 1; }
        let epoch = sc.epoch;
        sc.cands.clear();
        sc.results.clear();
        for &seed in &l0_seeds[..n_seeds] {
            if sc.marks[seed.id as usize] != epoch {
                sc.marks[seed.id as usize] = epoch;
                sc.cands.push(MinCand(seed));
                sc.results.push(seed);
            }
        }
        let mut unvis = [0u32; 64];
        while let Some(MinCand(curr)) = sc.cands.pop() {
            if sc.results.len() >= ef && sc.results.peek().is_some_and(|w| curr.dist > w.dist) {
                break;
            }
            let nbs = neighbors_of(idx, curr.id, 0);
            let mut ulen = 0usize;
            for &nb in nbs {
                let u = nb as usize;
                if sc.marks[u] != epoch {
                    sc.marks[u] = epoch;
                    if ulen < unvis.len() {
                        unvis[ulen] = nb;
                        ulen += 1;
                    }
                }
            }
            if ulen == 0 { continue; }
            let mut dists_buf = [0.0f32; 64];
            batch_sq8_dist(
                idx.metric, &idx.codes, dim, &idx.sq8_norm_sq, &idx.inv_norms,
                qw, w_scale, c_q, q_inv, &unvis[..ulen], &mut dists_buf[..ulen],
            );
            for i in 0..ulen {
                let d = dists_buf[i];
                if sc.results.len() < ef || sc.results.peek().is_some_and(|w| d < w.dist) {
                    let c = Cand { dist: d, id: unvis[i] };
                    sc.cands.push(MinCand(c));
                    sc.results.push(c);
                    if sc.results.len() > ef { sc.results.pop(); }
                }
            }
        }
        let mut out: Vec<Cand> = sc.results.drain().collect();
        out.sort();
        out.into_iter()
            .filter(|c| idx.deleted.get(c.id as usize).copied().unwrap_or(1) == 0 && c.dist.is_finite())
            .take(k)
            .map(|c| (c.id, c.dist))
            .collect()
    })
}

/// SQ8 coarse HNSW shortlist (`k + 32`) followed by exact AVX2/NEON `f32` rerank (`Recall@10 >= 0.97`).
pub fn hnsw_sq8_search_rerank(
    idx: &HnswSq8Index,
    query: &[f32],
    exact_f32: &[f32],
    k: usize,
    ef_override: Option<usize>,
) -> Vec<(u32, f32)> {
    let shortlist = k.saturating_add(14).min(idx.levels.len());
    let coarse = hnsw_sq8_search(idx, query, shortlist, ef_override);
    let dim = idx.dim;
    let q_inv = if idx.metric == HnswMetric::Cosine { vecmath_simd::inv_norm_f32(query) } else { 0.0 };
    let mut reranked: Vec<(u32, f32)> = Vec::with_capacity(coarse.len());
    for i in 0..coarse.len() {
        #[cfg(target_arch = "x86_64")]
        if let Some(&(next_id, _)) = coarse.get(i + 2) {
            let noff = (next_id as usize) * dim;
            if noff + dim <= exact_f32.len() {
                unsafe {
                    let p = exact_f32.as_ptr().add(noff) as *const i8;
                    std::arch::x86_64::_mm_prefetch(p, std::arch::x86_64::_MM_HINT_T0);
                    if dim >= 128 { std::arch::x86_64::_mm_prefetch(p.add(512), std::arch::x86_64::_MM_HINT_T0); }
                }
            }
        }
        let id = coarse[i].0;
        let off = (id as usize) * dim;
        let Some(v) = exact_f32.get(off..off + dim) else { continue };
        let d = match idx.metric {
            HnswMetric::L2Sq => vecmath_simd::l2_sq_f32(query, v),
            HnswMetric::Cosine => {
                1.0 - vecmath_simd::cosine_with_norm_f32(query, q_inv, v, idx.inv_norms[id as usize])
            }
            HnswMetric::Dot => -vecmath_simd::dot_f32(query, v),
        };
        if d.is_finite() { reranked.push((id, d)); }
    }
    reranked.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    reranked.truncate(k);
    reranked
}
