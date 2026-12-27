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
            b.score.total_cmp(&a.score).then_with(|| a.docid.cmp(&b.docid))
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
    if let Some(&max_slot) = slots.last().filter(|_| !slots.len().is_multiple_of(WAND_BLOCK_SIZE)) {
        blocks.push(BlockMeta { max_slot, max_norm_tf: b_max });
    }
    SlotPosting { slots, tfs, blocks, global_max_norm_tf: global_max }
}

#[path = "bm25_query.rs"]
mod bm25_query;
pub use self::bm25_query::{wand_topk, WandResult, WandTerm};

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
