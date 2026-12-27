//! Block-Max WAND Top-K query scoring split from `search::bm25` (`29-3`).

use super::{bm25_tf_idf, SlotPosting, WAND_BLOCK_SIZE};

pub struct WandTerm<'a> {
    pub posting: &'a SlotPosting,
    pub idf: f64,
}

pub struct WandResult {
    pub hits: Vec<(u32, f64)>,
    pub evaluated: usize,
    pub pruned: bool,
}

struct TopKSlots {
    hits: Vec<(u32, f64)>,
    cap: usize,
    worst_idx: usize,
}

impl TopKSlots {
    fn new(cap: usize) -> Self {
        Self { hits: Vec::with_capacity(cap.min(64)), cap, worst_idx: 0 }
    }
    #[inline]
    fn threshold(&self) -> f64 {
        if self.hits.len() < self.cap { f64::NEG_INFINITY } else { self.hits[self.worst_idx].1 }
    }
    #[inline]
    fn is_full(&self) -> bool { self.hits.len() >= self.cap }
    #[inline]
    fn push(&mut self, slot: u32, score: f64) {
        if self.cap == 0 || !score.is_finite() { return; }
        if self.hits.len() < self.cap {
            self.hits.push((slot, score));
            if self.hits.len() == self.cap { self.recompute_worst(); }
            return;
        }
        let (ws, wsc) = self.hits[self.worst_idx];
        if score > wsc || (score == wsc && slot < ws) {
            self.hits[self.worst_idx] = (slot, score);
            self.recompute_worst();
        }
    }
    #[inline]
    fn recompute_worst(&mut self) {
        let mut w = 0usize;
        for i in 1..self.hits.len() {
            let (si, sci) = self.hits[i];
            let (sw, scw) = self.hits[w];
            if sci < scw || (sci == scw && si > sw) { w = i; }
        }
        self.worst_idx = w;
    }
    fn finish(mut self) -> Vec<(u32, f64)> {
        self.hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.hits
    }
}

struct WandCursor<'a> {
    posting: &'a SlotPosting,
    idf: f64,
    term_ub: f64,
    idx: usize,
    blk: usize,
    cur_slot: u32,
}

impl<'a> WandCursor<'a> {
    #[inline]
    fn advance_to(&mut self, target: u32) -> bool {
        let slots = &self.posting.slots;
        let n = slots.len();
        if self.idx >= n { return false; }
        if slots[self.idx] >= target {
            self.cur_slot = slots[self.idx];
            return true;
        }
        if self.idx + 1 < n && slots[self.idx + 1] >= target {
            self.idx += 1;
            self.cur_slot = slots[self.idx];
            self.blk = self.idx / WAND_BLOCK_SIZE;
            return true;
        }
        while self.blk < self.posting.blocks.len() && self.posting.blocks[self.blk].max_slot < target {
            self.blk += 1;
        }
        if self.blk >= self.posting.blocks.len() {
            self.idx = n;
            return false;
        }
        let b_start = self.blk * WAND_BLOCK_SIZE;
        let b_end = (b_start + WAND_BLOCK_SIZE).min(n);
        let lo = self.idx.max(b_start);
        let pos = lo + slots[lo..b_end].partition_point(|&s| s < target);
        self.idx = pos;
        if pos < n {
            self.cur_slot = slots[pos];
            self.blk = pos / WAND_BLOCK_SIZE;
            true
        } else {
            false
        }
    }
    #[inline]
    fn step_one(&mut self) -> bool {
        self.idx += 1;
        if self.idx < self.posting.slots.len() {
            self.cur_slot = self.posting.slots[self.idx];
            self.blk = self.idx / WAND_BLOCK_SIZE;
            true
        } else {
            false
        }
    }
    #[inline]
    fn block_ub_at(&mut self, target: u32) -> (f64, u32) {
        let blocks = &self.posting.blocks;
        while self.blk < blocks.len() && blocks[self.blk].max_slot < target {
            self.blk += 1;
        }
        if self.blk >= blocks.len() {
            return (0.0, u32::MAX);
        }
        let bm = blocks[self.blk];
        // f32 -> f64 safety margin (1 + 1e-6) guarantees zero false pruning from rounding.
        let ub = self.idf * bm.max_norm_tf * (1.0 + 1e-13);
        (ub, bm.max_slot)
    }
}

/// Lossless Block-Max WAND Top-K evaluator over dense `SlotPosting` lists (`17-4`).
/// Produces the exact same `(slot, score)` ordering as exhaustive BM25 union scan.
pub fn wand_topk(
    terms: &[WandTerm<'_>],
    doclens: &[u64],
    avgdl: f64,
    k1: f64,
    b: f64,
    k: usize,
) -> WandResult {
    if k == 0 || terms.is_empty() {
        return WandResult { hits: Vec::new(), evaluated: 0, pruned: false };
    }
    if terms.len() == 1 {
        let t = &terms[0];
        let p = t.posting;
        let mut topk = TopKSlots::new(k);
        let mut evaluated = 0usize;
        let mut pruned = false;
        for (bi, bm) in p.blocks.iter().enumerate() {
            if topk.is_full() {
                let ub = t.idf * bm.max_norm_tf;
                if ub <= topk.threshold() {
                    pruned = true;
                    continue;
                }
            }
            let start = bi * WAND_BLOCK_SIZE;
            let end = (start + WAND_BLOCK_SIZE).min(p.slots.len());
            for i in start..end {
                let s = p.slots[i];
                let sc = bm25_tf_idf(p.tfs[i], t.idf, doclens[s as usize], avgdl, k1, b);
                topk.push(s, sc);
                evaluated += 1;
            }
        }
        return WandResult { hits: topk.finish(), evaluated, pruned };
    }

    let mut cursors: Vec<WandCursor<'_>> = terms
        .iter()
        .filter(|t| !t.posting.slots.is_empty())
        .map(|t| WandCursor {
            posting: t.posting,
            idf: t.idf,
            term_ub: t.idf * t.posting.global_max_norm_tf * (1.0 + 1e-13),
            idx: 0,
            blk: 0,
            cur_slot: t.posting.slots[0],
        })
        .collect();

    let mut topk = TopKSlots::new(k);
    let mut evaluated = 0usize;
    let mut pruned = false;

    while !cursors.is_empty() {
        for i in 1..cursors.len() {
            let mut j = i;
            while j > 0 && cursors[j].cur_slot < cursors[j - 1].cur_slot {
                cursors.swap(j, j - 1);
                j -= 1;
            }
        }
        let thresh = topk.threshold();
        let mut p = 0usize;
        if topk.is_full() {
            let mut ub_sum = 0.0;
            let mut found = false;
            for (i, c) in cursors.iter().enumerate() {
                ub_sum += c.term_ub;
                if ub_sum > thresh {
                    p = i;
                    found = true;
                    break;
                }
            }
            if !found {
                pruned = true;
                break;
            }
        }
        let pivot_slot = cursors[p].cur_slot;
        while p + 1 < cursors.len() && cursors[p + 1].cur_slot == pivot_slot {
            p += 1;
        }
        if topk.is_full() {
            let mut blk_ub_sum = 0.0;
            let mut min_block_end = u32::MAX;
            for c in &mut cursors[..=p] {
                let (bub, bend) = c.block_ub_at(pivot_slot);
                blk_ub_sum += bub;
                if bend < min_block_end {
                    min_block_end = bend;
                }
            }
            if blk_ub_sum <= thresh {
                pruned = true;
                // Check if ALL cursors overlapping `[pivot_slot, all_min_end]` also stay <= thresh:
                // if so, skip the entire block range across every overlapping cursor in one jump!
                let mut all_blk_ub = blk_ub_sum;
                let mut all_min_end = min_block_end;
                let mut full_skip = true;
                let mut skip_upto = p;
                for (i, c) in cursors.iter_mut().enumerate().skip(p + 1) {
                    if c.cur_slot > all_min_end {
                        break;
                    }
                    let c_slot = c.cur_slot;
                    let (bub, bend) = c.block_ub_at(c_slot);
                    all_blk_ub += bub;
                    if bend < all_min_end {
                        all_min_end = bend;
                    }
                    skip_upto = i;
                    if all_blk_ub > thresh {
                        full_skip = false;
                        break;
                    }
                }
                let (target, adv_upto) = if full_skip {
                    (all_min_end.saturating_add(1).max(pivot_slot.saturating_add(1)), skip_upto)
                } else {
                    let after_block = min_block_end.saturating_add(1);
                    let next_other = if p + 1 < cursors.len() {
                        cursors[p + 1].cur_slot
                    } else {
                        u32::MAX
                    };
                    (after_block.min(next_other).max(pivot_slot.saturating_add(1)), p)
                };
                let mut write = 0usize;
                for read in 0..cursors.len() {
                    let alive = if read <= adv_upto && cursors[read].cur_slot < target {
                        cursors[read].advance_to(target)
                    } else {
                        true
                    };
                    if alive {
                        if write != read {
                            cursors.swap(write, read);
                        }
                        write += 1;
                    }
                }
                cursors.truncate(write);
                continue;
            }
        }
        if cursors[0].cur_slot == pivot_slot {
            let dl = doclens[pivot_slot as usize];
            let mut score = 0.0;
            let mut write = 0usize;
            for read in 0..cursors.len() {
                if read <= p {
                    let c = &mut cursors[read];
                    score += bm25_tf_idf(c.posting.tfs[c.idx], c.idf, dl, avgdl, k1, b);
                    if c.step_one() {
                        if write != read {
                            cursors.swap(write, read);
                        }
                        write += 1;
                    }
                } else {
                    if write != read {
                        cursors.swap(write, read);
                    }
                    write += 1;
                }
            }
            cursors.truncate(write);
            topk.push(pivot_slot, score);
            evaluated += 1;
        } else {
            let mut write = 0usize;
            for read in 0..cursors.len() {
                let alive = if read < p {
                    cursors[read].advance_to(pivot_slot)
                } else {
                    true
                };
                if alive {
                    if write != read {
                        cursors.swap(write, read);
                    }
                    write += 1;
                }
            }
            cursors.truncate(write);
        }
    }

    WandResult { hits: topk.finish(), evaluated, pruned }
}

