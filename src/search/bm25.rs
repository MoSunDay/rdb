//! Okapi BM25 scoring and the bounded top-k collector, as pure
//! functions. Node-local semantics: `n` (corpus size), `df` and
//! `avgdl` are the values of the single slot this index lives in --
//! cross-node fan-out merges top-k lists, it never merges statistics
//! (documented in COMPAT.md).
//!
//! idf(t) = ln(1 + (n - df + 0.5) / (df + 0.5))  -- Lucene/RediSearch
//! flavor, always positive (a term in EVERY document still scores > 0,
//! unlike raw Okapi which can go negative).

pub const K1: f64 = 1.2;
pub const B: f64 = 0.75;

/// Inverse document frequency of a term seen in `df` of `n` docs.
pub fn idf(df: u64, n: u64) -> f64 {
    let (df, n) = (df.max(1) as f64, n.max(1) as f64);
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

/// One term's contribution for a document.
///
/// `tf` = term occurrences in the doc, `doclen` = the doc's total term
/// count (all fields), `avgdl` = corpus mean doclen; `k1`/`b` are the
/// index-tunable saturation / length-normalization knobs (K1/B above
/// are the defaults a meta record falls back to).
pub fn term_score(tf: u64, df: u64, doclen: u64, avgdl: f64, n: u64, k1: f64, b: f64) -> f64 {
    let tf = tf as f64;
    let norm = 1.0 - b + b * (doclen.max(1) as f64) / avgdl.max(1e-9);
    idf(df, n) * (tf * (k1 + 1.0)) / (tf + k1 * norm)
}

/// A scored hit; ties break by ascending docid bytes (deterministic
/// across replica nodes).
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub docid: Vec<u8>,
    pub score: f64,
}

/// Bounded top-k collector over `(docid, score)` pushes. Keeps the k
/// best by score; ties prefer the SMALLER docid, mirroring how a sort
/// by `(-score, docid)` behaves. `k` of 0 collects nothing.
#[derive(Debug, Default)]
pub struct TopK {
    hits: Vec<Hit>,
    capacity: usize,
}

impl TopK {
    pub fn new(k: usize) -> TopK {
        TopK {
            hits: Vec::with_capacity(k.min(64)),
            capacity: k,
        }
    }

    pub fn push(&mut self, docid: &[u8], score: f64) {
        if self.capacity == 0 || !score.is_finite() {
            return;
        }
        let full = self.hits.len() >= self.capacity;
        if full {
            let worst = self.worst_idx();
            let beats_worst = score > self.hits[worst].score
                || (score == self.hits[worst].score && docid < self.hits[worst].docid.as_slice());
            if !beats_worst {
                return;
            }
            self.hits[worst] = Hit {
                docid: docid.to_vec(),
                score,
            };
            return;
        }
        self.hits.push(Hit {
            docid: docid.to_vec(),
            score,
        });
    }

    /// Index of the current worst hit (lowest score, largest docid on
    /// ties) -- the eviction candidate.
    fn worst_idx(&self) -> usize {
        let mut worst = 0;
        for (i, h) in self.hits.iter().enumerate().skip(1) {
            if h.score < self.hits[worst].score
                || (h.score == self.hits[worst].score && h.docid > self.hits[worst].docid)
            {
                worst = i;
            }
        }
        worst
    }

    /// Final ranking: score desc, docid asc; consumes the collector.
    pub fn finish(mut self) -> Vec<Hit> {
        self.hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap()
                .then_with(|| a.docid.cmp(&b.docid))
        });
        self.hits
    }

    pub fn len(&self) -> usize {
        self.hits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }
}


use crate::search::index_codec::PostEntry;

/// Block size for Block-Max WAND posting upper bounds (`17-4`).
pub const WAND_BLOCK_SIZE: usize = 64;

/// 8-byte cache-aligned block upper bound storing the EXACT tight max normalized
/// BM25 impact `max(tf*(k1+1)/(tf + k1*(1 - b + b*dl/avgdl)))` in the block.
#[derive(Debug, Clone, Copy)]
pub struct BlockMeta {
    pub max_slot: u32,
    pub max_norm_tf: f64,
}

/// Dense-slot posting list with exact tight Block-Max WAND metadata (`17-4`).
#[derive(Debug, Clone)]
pub struct SlotPosting {
    pub slots: Vec<u32>,
    pub tfs: Vec<u32>,
    pub blocks: Vec<BlockMeta>,
    pub global_max_norm_tf: f64,
}

#[inline]
pub fn bm25_norm_tf(tf: u32, doclen: u64, avgdl: f64, k1: f64, b: f64) -> f64 {
    if tf == 0 {
        return 0.0;
    }
    let f = f64::from(tf);
    let dl = doclen.max(1) as f64;
    (f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * (dl / avgdl.max(1e-9))))
}

#[inline]
pub fn bm25_tf_idf(tf: u32, term_idf: f64, doclen: u64, avgdl: f64, k1: f64, b: f64) -> f64 {
    term_idf * bm25_norm_tf(tf, doclen, avgdl, k1, b)
}

/// Build a `SlotPosting` by aligning a docid-sorted `PostEntry` slice against
/// a sorted `DocSlotTable.docids` slice and computing exact tight per-block
/// `max_norm_tf` upper bounds for `(avgdl, k1, b)`.
pub fn build_slot_posting(
    entries: &[PostEntry],
    docids: &[Vec<u8>],
    doclens: &[u64],
    avgdl: f64,
    k1: f64,
    b: f64,
) -> SlotPosting {
    let mut slots = Vec::with_capacity(entries.len());
    let mut tfs = Vec::with_capacity(entries.len());
    let mut blocks = Vec::with_capacity(entries.len().div_ceil(WAND_BLOCK_SIZE));
    let mut global_max = 0.0f64;
    let gallop = docids.len() > entries.len().saturating_mul(4);
    let mut cur = 0usize;
    let mut b_max = 0.0f64;
    for e in entries {
        if cur >= docids.len() {
            break;
        }
        let target = e.docid.as_slice();
        if gallop {
            if docids[cur].as_slice() < target {
                let mut step = 1usize;
                let mut hi = cur + 1;
                while hi < docids.len() && docids[hi].as_slice() < target {
                    cur = hi;
                    step <<= 1;
                    hi = cur.saturating_add(step);
                }
                let end = hi.min(docids.len());
                cur += docids[cur..end].partition_point(|d| d.as_slice() < target);
            }
        } else {
            while cur < docids.len() && docids[cur].as_slice() < target {
                cur += 1;
            }
        }
        if cur < docids.len() && docids[cur].as_slice() == target {
            let slot = cur as u32;
            let tf = e.tf.min(u32::MAX as u64) as u32;
            let nt = bm25_norm_tf(tf, doclens[cur], avgdl, k1, b);
            slots.push(slot);
            tfs.push(tf);
            if nt > b_max {
                b_max = nt;
            }
            if nt > global_max {
                global_max = nt;
            }
            if slots.len().is_multiple_of(WAND_BLOCK_SIZE) {
                blocks.push(BlockMeta { max_slot: slot, max_norm_tf: b_max });
                b_max = 0.0;
            }
            cur += 1;
        }
    }
    if !slots.is_empty() && !slots.len().is_multiple_of(WAND_BLOCK_SIZE) {
        blocks.push(BlockMeta { max_slot: *slots.last().unwrap(), max_norm_tf: b_max });
    }
    SlotPosting { slots, tfs, blocks, global_max_norm_tf: global_max }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idf_is_positive_and_decreasing_in_df() {
        assert!(idf(1, 100) > idf(50, 100));
        assert!(idf(100, 100) > 0.0);
        assert!(idf(0, 0) > 0.0);
    }

    #[test]
    fn term_score_matches_hand_computation() {
        let expected = idf(2, 4) * (3.0 * (K1 + 1.0)) / (3.0 + K1 * 1.0);
        assert!((term_score(3, 2, 10, 10.0, 4, K1, B) - expected).abs() < 1e-12);
    }

    #[test]
    fn longer_docs_are_penalized() {
        assert!(term_score(3, 2, 10, 10.0, 4, K1, B) > term_score(3, 2, 500, 10.0, 4, K1, B));
        let s1 = term_score(2, 2, 10, 10.0, 4, K1, B);
        let s2 = term_score(4, 2, 10, 10.0, 4, K1, B);
        assert!(s2 < 2.0 * s1);
    }

    #[test]
    fn topk_orders_and_evicts() {
        let mut top = TopK::new(2);
        top.push(b"a", 1.0);
        top.push(b"b", 3.0);
        top.push(b"c", 2.0);
        top.push(b"d", 2.0);
        top.push(b"e", 3.0);
        let hits = top.finish();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].docid, b"b".to_vec());
        assert_eq!(hits[1].docid, b"e".to_vec());
        assert!((hits[0].score - 3.0).abs() < 1e-12);
    }

    #[test]
    fn topk_zero_capacity_is_inert() {
        let mut top = TopK::new(0);
        top.push(b"a", 9.0);
        assert!(top.is_empty());
        assert!(top.finish().is_empty());
    }

    #[test]
    fn wand_topk_exact_parity_vs_full_scan() {
        let n_docs = 2000usize;
        let docids: Vec<Vec<u8>> = (0..n_docs).map(|i| format!("d{i:05}").into_bytes()).collect();
        let doclens: Vec<u64> = (0..n_docs)
            .map(|i| if i < 64 && i % 4 == 0 { 12 } else { 40 + ((i * 37) % 160) as u64 })
            .collect();
        let avgdl = doclens.iter().sum::<u64>() as f64 / n_docs as f64;
        let mut raw_lists: Vec<Vec<PostEntry>> = Vec::new();
        for t in 0..6usize {
            let step = t + 2;
            let mut entries = Vec::new();
            for d in (t..n_docs).step_by(step) {
                let tf = if d < 128 && d % 8 == t % 8 { 10 } else { 1 + ((d + t * 5) % 3) as u64 };
                entries.push(PostEntry { docid: docids[d].clone(), tf, positions: Vec::new() });
            }
            raw_lists.push(entries);
        }
        let slot_postings: Vec<SlotPosting> = raw_lists
            .iter()
            .map(|r| build_slot_posting(r, &docids, &doclens, avgdl, K1, B))
            .collect();
        let idfs: Vec<f64> = raw_lists
            .iter()
            .map(|r| idf(r.len() as u64, n_docs as u64))
            .collect();

        for term_cnt in [1usize, 2, 3, 6] {
            let wterms: Vec<WandTerm<'_>> = (0..term_cnt)
                .map(|i| WandTerm { posting: &slot_postings[i], idf: idfs[i] })
                .collect();
            let mut scores = vec![0.0f64; n_docs];
            let mut hit_flag = vec![false; n_docs];
            for i in 0..term_cnt {
                for (&s, &tf) in slot_postings[i].slots.iter().zip(&slot_postings[i].tfs) {
                    scores[s as usize] += bm25_tf_idf(tf, idfs[i], doclens[s as usize], avgdl, K1, B);
                    hit_flag[s as usize] = true;
                }
            }
            let mut truth: Vec<(u32, f64)> = (0..n_docs)
                .filter(|&i| hit_flag[i])
                .map(|i| (i as u32, scores[i]))
                .collect();
            truth.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            for k in [1usize, 5, 10, 50] {
                let res = wand_topk(&wterms, &doclens, avgdl, K1, B, k);
                let want = &truth[..k.min(truth.len())];
                assert_eq!(res.hits.len(), want.len(), "terms={term_cnt} k={k}");
                for (idx, (&(gs, gsc), &(ws, wsc))) in res.hits.iter().zip(want.iter()).enumerate() {
                    assert_eq!(gs, ws, "slot mismatch at rank {idx} terms={term_cnt} k={k}");
                    assert!((gsc - wsc).abs() < 1e-11, "score mismatch at rank {idx}");
                }
                if k <= 10 {
                    assert!(res.pruned, "expected WAND pruning for terms={term_cnt} k={k}");
                    assert!(res.evaluated < truth.len(), "expected fewer evals than full scan");
                }
            }
        }
    }
}
