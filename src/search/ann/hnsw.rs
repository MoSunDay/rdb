//! Pure-Rust HNSW multilayer navigable small-world graph (`19-2`).
//!
//! Plain data structs + free functions (`M=16, M0=32, ef_construction=100, ef_search=64`),
//! flat fixed-stride layer-0 adjacency buffer, thread-local epoch visited tracker
//! (zero HashSet allocation per query), logical tombstone deletes (`> 25%` rebuild),
//! and SIMD AVX2+FMA / SSE2 / NEON distance kernels via `crate::search::vecmath_simd`.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::search::vecmath_simd;

#[path = "hnsw_build.rs"]
mod hnsw_build;
pub use self::hnsw_build::{
    hnsw_delete, hnsw_from_matrix, hnsw_insert, hnsw_insert_with_inv, hnsw_new,
    hnsw_rebuild_live, hnsw_with_capacity,
};

/// Auto-enable HNSW for ES kNN / RESP `VSIM` when corpus size reaches this threshold.
pub const HNSW_AUTO_THRESHOLD: usize = 4_096;
/// Trigger compact live-only rebuild when tombstones exceed this fraction of allocated slots.
pub const HNSW_TOMBSTONE_REBUILD_RATIO: f64 = 0.25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HnswMetric {
    L2Sq = 0,
    Cosine = 1,
    Dot = 2,
}

impl HnswMetric {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::L2Sq),
            1 => Some(Self::Cosine),
            2 => Some(Self::Dot),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HnswParams {
    pub m: usize,
    pub m0: usize,
    pub ef_construction: usize,
    pub ef_search: usize,
}

impl Default for HnswParams {
    fn default() -> Self {
        Self { m: 16, m0: 32, ef_construction: 100, ef_search: 112 }
    }
}

#[derive(Debug, Clone)]
pub struct HnswIndex {
    pub dim: usize,
    pub metric: HnswMetric,
    pub params: HnswParams,
    pub vectors: Vec<f32>,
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
pub(crate) struct Cand {
    pub dist: f32,
    pub id: u32,
}

impl PartialEq for Cand {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for Cand {}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist.total_cmp(&other.dist).then_with(|| self.id.cmp(&other.id))
    }
}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

#[derive(Debug, Clone, Copy)]
struct MinCand(Cand);
impl PartialEq for MinCand {
    fn eq(&self, other: &Self) -> bool { self.0 == other.0 }
}
impl Eq for MinCand {}
impl Ord for MinCand {
    fn cmp(&self, other: &Self) -> Ordering { other.0.cmp(&self.0) }
}
impl PartialOrd for MinCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

struct VisitedBuf {
    marks: Vec<u32>,
    epoch: u32,
}

thread_local! {
    static VISITED: RefCell<VisitedBuf> = const { RefCell::new(VisitedBuf { marks: Vec::new(), epoch: 0 }) };
}

fn with_visited<R>(n: usize, f: impl FnOnce(&mut [u32], u32) -> R) -> R {
    VISITED.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.marks.len() < n {
            buf.marks.resize(n, 0);
        }
        buf.epoch = buf.epoch.wrapping_add(1);
        if buf.epoch == 0 {
            buf.marks.fill(0);
            buf.epoch = 1;
        }
        let ep = buf.epoch;
        f(&mut buf.marks, ep)
    })
}

#[inline]
pub fn hnsw_len(idx: &HnswIndex) -> usize { idx.levels.len() }

#[inline]
pub fn hnsw_live_len(idx: &HnswIndex) -> usize { idx.levels.len().saturating_sub(idx.dead_count) }

#[inline]
pub fn hnsw_is_deleted(idx: &HnswIndex, id: u32) -> bool {
    idx.deleted.get(id as usize).copied().unwrap_or(1) != 0
}

#[inline]
pub fn hnsw_needs_rebuild(idx: &HnswIndex) -> bool {
    idx.dead_count > 0
        && (idx.dead_count as f64) > (idx.levels.len() as f64) * HNSW_TOMBSTONE_REBUILD_RATIO
}

#[inline]
pub(super) fn vec_slice(idx: &HnswIndex, id: u32) -> &[f32] {
    let off = (id as usize) * idx.dim;
    &idx.vectors[off..off + idx.dim]
}

#[inline]
fn prefetch_vec(idx: &HnswIndex, id: u32) {
    #[cfg(target_arch = "x86_64")]
    {
        let off = (id as usize) * idx.dim;
        if off < idx.vectors.len() {
            unsafe {
                let p = idx.vectors.as_ptr().add(off) as *const i8;
                std::arch::x86_64::_mm_prefetch(p, std::arch::x86_64::_MM_HINT_T0);
                if idx.dim >= 64 {
                    std::arch::x86_64::_mm_prefetch(p.add(256), std::arch::x86_64::_MM_HINT_T0);
                }
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (idx, id);
}

#[inline]
pub(super) fn dist_query_node(idx: &HnswIndex, query: &[f32], q_inv: f32, id: u32) -> f32 {
    let v = vec_slice(idx, id);
    match idx.metric {
        HnswMetric::L2Sq => vecmath_simd::l2_sq_f32(query, v),
        HnswMetric::Cosine => {
            1.0 - vecmath_simd::cosine_with_norm_f32(query, q_inv, v, idx.inv_norms[id as usize])
        }
        HnswMetric::Dot => -vecmath_simd::dot_f32(query, v),
    }
}

#[inline]
pub(super) fn dist_nodes(idx: &HnswIndex, a: u32, b: u32) -> f32 {
    dist_query_node(idx, vec_slice(idx, a), idx.inv_norms[a as usize], b)
}

#[inline]
pub(super) fn neighbors_of(idx: &HnswIndex, node: u32, level: usize) -> &[u32] {
    let u = node as usize;
    if level == 0 {
        let len = idx.layer0_len[u] as usize;
        let base = u * idx.params.m0;
        &idx.layer0[base..base + len]
    } else {
        idx.upper[u].get(level - 1).map_or(&[], Vec::as_slice)
    }
}

pub(super) fn greedy_search_upper(
    idx: &HnswIndex,
    query: &[f32],
    q_inv: f32,
    mut cur: u32,
    level: usize,
) -> (u32, f32) {
    let mut cur_d = dist_query_node(idx, query, q_inv, cur);
    loop {
        let mut improved = false;
        for &nb in neighbors_of(idx, cur, level) {
            let d = dist_query_node(idx, query, q_inv, nb);
            if d < cur_d {
                cur_d = d;
                cur = nb;
                improved = true;
            }
        }
        if !improved {
            return (cur, cur_d);
        }
    }
}

pub(super) fn search_layer(
    idx: &HnswIndex,
    query: &[f32],
    q_inv: f32,
    entry: u32,
    ef: usize,
    level: usize,
) -> Vec<Cand> {
    let n = idx.levels.len();
    with_visited(n, |marks, ep| {
        let mut candidates: BinaryHeap<MinCand> = BinaryHeap::with_capacity(ef * 2);
        let mut results: BinaryHeap<Cand> = BinaryHeap::with_capacity(ef + 1);
        let d0 = dist_query_node(idx, query, q_inv, entry);
        marks[entry as usize] = ep;
        let c0 = Cand { dist: d0, id: entry };
        candidates.push(MinCand(c0));
        results.push(c0);

        while let Some(MinCand(curr)) = candidates.pop() {
            if results.len() >= ef && results.peek().is_some_and(|w| curr.dist > w.dist) {
                break;
            }
            let nbs = neighbors_of(idx, curr.id, level);
            for (pos, &nb) in nbs.iter().enumerate() {
                let u = nb as usize;
                if marks[u] == ep {
                    continue;
                }
                marks[u] = ep;
                if let Some(&next_nb) = nbs.get(pos + 1) {
                    prefetch_vec(idx, next_nb);
                }
                let d = dist_query_node(idx, query, q_inv, nb);
                if results.len() < ef || results.peek().is_none_or(|w| d < w.dist) {
                    let c = Cand { dist: d, id: nb };
                    candidates.push(MinCand(c));
                    results.push(c);
                    if results.len() > ef {
                        results.pop();
                    }
                }
            }
        }
        let mut out = results.into_vec();
        out.sort();
        out
    })
}

pub fn hnsw_search(
    idx: &HnswIndex,
    query: &[f32],
    k: usize,
    ef_override: Option<usize>,
) -> Vec<(u32, f32)> {
    hnsw_search_filtered(idx, query, k, ef_override, |_| true)
}

pub fn hnsw_search_filtered(
    idx: &HnswIndex,
    query: &[f32],
    k: usize,
    ef_override: Option<usize>,
    pred: impl Fn(u32) -> bool,
) -> Vec<(u32, f32)> {
    if k == 0
        || query.len() != idx.dim
        || hnsw_live_len(idx) == 0
        || query.iter().any(|x| !x.is_finite())
    {
        return Vec::new();
    }
    let Some(mut ep) = idx.entry_point else { return Vec::new(); };
    let q_inv = if idx.metric == HnswMetric::Cosine { vecmath_simd::inv_norm_f32(query) } else { 0.0 };
    for lc in (1..=idx.max_level).rev() {
        let (next_ep, _) = greedy_search_upper(idx, query, q_inv, ep, lc);
        ep = next_ep;
    }
    let ef = ef_override.unwrap_or(idx.params.ef_search).max(k + 16);
    let found = search_layer(idx, query, q_inv, ep, ef, 0);
    let mut out = Vec::with_capacity(k);
    for c in found {
        if idx.deleted[c.id as usize] == 0 && pred(c.id) {
            out.push((c.id, c.dist));
            if out.len() >= k {
                return out;
            }
        }
    }
    // High-selectivity exact SIMD fallback (`20-1`): when graph neighborhood
    // yields fewer than `k` predicate-passing nodes, scan all live nodes so
    // selective filters never under-return.
    let mut heap: BinaryHeap<Cand> = BinaryHeap::with_capacity(k + 1);
    let n = idx.levels.len();
    for id in 0..n {
        if idx.deleted[id] != 0 || !pred(id as u32) {
            continue;
        }
        let d = dist_query_node(idx, query, q_inv, id as u32);
        if !d.is_finite() {
            continue;
        }
        if heap.len() < k || heap.peek().is_none_or(|w| d < w.dist) {
            heap.push(Cand { dist: d, id: id as u32 });
            if heap.len() > k {
                heap.pop();
            }
        }
    }
    let mut exact = heap.into_vec();
    exact.sort();
    exact.into_iter().map(|c| (c.id, c.dist)).collect()
}

#[cfg(test)]
#[path = "hnsw_tests.rs"]
mod tests;
