//! Incremental single-doc and O(N+M) batch patchers for `search::hot_cache` (`18-4` split).

use super::*;
use crate::search::index_codec::posting::{remove_posting, upsert_posting};

/// Incrementally patch an already-warm index cache after a single-document PUT/DELETE.
#[allow(clippy::too_many_arguments)]
pub fn patch_doc(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    docid: &[u8],
    old_doc: Option<&DocRecord>,
    new_doc: Option<&DocRecord>,
    new_positions: Option<&[TermPositions]>,
) {
    let key = cache_key(store, prefix, index);
    let Some(entry) = global_cache().get(&key) else {
        return;
    };
    let idx = Arc::clone(entry.value());
    drop(entry);

    if let Some(old) = old_doc {
        for tf in &old.terms {
            let k = (tf.field.clone(), tf.term.clone());
            idx.wand_postings.remove(&k);
            if let Some(mut p) = idx.postings.get_mut(&k) {
                let mut vec = (**p.value()).clone();
                let removed = remove_posting(&mut vec, docid);
                *p.value_mut() = Arc::new(vec);
                drop(p);
                if removed {
                    if let Some(mut st) = idx.termstats.get_mut(&k) {
                        st.df = st.df.saturating_sub(1);
                        st.total_tf = st.total_tf.saturating_sub(tf.tf);
                    }
                }
            } else {
                idx.termstats.remove(&k);
            }
        }
    }
    if let Some(new_rec) = new_doc {
        for tf in &new_rec.terms {
            let k = (tf.field.clone(), tf.term.clone());
            idx.wand_postings.remove(&k);
            if let Some(pos_list) = new_positions {
                if let Some(mut p) = idx.postings.get_mut(&k) {
                    let pos: &[u64] = pos_list
                        .iter()
                        .find(|(f, t, _)| f == &tf.field && t == &tf.term)
                        .map_or(&[], |(_, _, v)| v.as_slice());
                    let mut vec = (**p.value()).clone();
                    let is_new = upsert_posting(&mut vec, docid, tf.tf, pos);
                    *p.value_mut() = Arc::new(vec);
                    drop(p);
                    if let Some(mut st) = idx.termstats.get_mut(&k) {
                        if is_new {
                            st.df = st.df.saturating_add(1);
                        }
                        st.total_tf = st.total_tf.saturating_add(tf.tf);
                    }
                } else if idx.postings_complete.load(Ordering::Acquire)
                    && idx.postings.len() < MAX_POSTINGS_PER_INDEX
                {
                    let pos: Vec<u64> = pos_list
                        .iter()
                        .find(|(f, t, _)| f == &tf.field && t == &tf.term)
                        .map_or_else(Vec::new, |(_, _, v)| v.clone());
                    idx.postings.insert(
                        k.clone(),
                        Arc::new(vec![PostEntry { docid: docid.to_vec(), tf: tf.tf, positions: pos }]),
                    );
                    idx.termstats.insert(k, TermStat { df: 1, total_tf: tf.tf });
                } else {
                    idx.postings_complete.store(false, Ordering::Release);
                    idx.termstats.remove(&k);
                }
            } else {
                idx.postings_complete.store(false, Ordering::Release);
                idx.postings.remove(&k);
                idx.termstats.remove(&k);
            }
        }
        let parsed_src = serde_json::from_slice::<Value>(&new_rec.doc).ok().map(Arc::new);
        if idx.docs.len() < MAX_DOCS_PER_INDEX || idx.docs.contains_key(docid) {
            idx.docs.insert(docid.to_vec(), Some(Arc::new(new_rec.clone())));
        }
        if idx.sources.len() < MAX_DOCS_PER_INDEX || idx.sources.contains_key(docid) {
            idx.sources.insert(docid.to_vec(), parsed_src.clone());
        }
        let mut all_g = idx.all_docids.write();
        if let Some(list) = all_g.as_mut() {
            let mut vec = (**list).clone();
            if let Err(pos) = vec.binary_search_by(|d| d.as_slice().cmp(docid)) {
                vec.insert(pos, docid.to_vec());
                *list = Arc::new(vec);
            }
        }
        drop(all_g);
        let mut st_g = idx.slot_table.write();
        if let Some(tbl) = st_g.as_mut() {
            *tbl = Arc::new(tbl.patched(docid, Some(new_rec), parsed_src.as_deref()));
            idx.slot_epoch.fetch_add(1, Ordering::Release);
        }
    } else {
        idx.docs.insert(docid.to_vec(), None);
        idx.sources.insert(docid.to_vec(), None);
        let mut all_g = idx.all_docids.write();
        if let Some(list) = all_g.as_mut() {
            let mut vec = (**list).clone();
            if let Ok(pos) = vec.binary_search_by(|d| d.as_slice().cmp(docid)) {
                vec.remove(pos);
                *list = Arc::new(vec);
            }
        }
        drop(all_g);
        let mut st_g = idx.slot_table.write();
        if let Some(tbl) = st_g.as_mut() {
            *tbl = Arc::new(tbl.patched(docid, None, None));
            idx.slot_epoch.fetch_add(1, Ordering::Release);
        }
    }

    let touched_vec = old_doc.is_some_and(|o| !o.vector.is_empty())
        || new_doc.is_some_and(|n| !n.vector.is_empty());
    if touched_vec {
        *idx.vectors.write() = None;
        *idx.hnsw.write() = None;
        *idx.hnsw_sq8.write() = None;
    }
}

/// O(N + M) batch cache patch for `_bulk` chunks up to 2048 docs (`17-4`):
/// applies already-merged postings/termstats directly and updates `all_docids`
/// & `slot_table` under a single write lock with zero cold eviction.
pub fn patch_docs_batch(
    store: &Store,
    prefix: &[u8],
    index: &[u8],
    docs_patch: &[BatchDocPatch],
    postings_patch: Vec<BatchPostingPatch>,
    touched_vec: bool,
) {
    let key = cache_key(store, prefix, index);
    let Some(entry) = global_cache().get(&key) else {
        return;
    };
    let idx = Arc::clone(entry.value());
    drop(entry);

    for (tk, val) in postings_patch {
        idx.wand_postings.remove(&tk);
        match val {
            Some((plist, stat)) => {
                if idx.postings.len() < MAX_POSTINGS_PER_INDEX || idx.postings.contains_key(&tk) {
                    idx.postings.insert(tk.clone(), plist);
                } else {
                    idx.postings_complete.store(false, Ordering::Release);
                }
                if idx.termstats.len() < MAX_POSTINGS_PER_INDEX || idx.termstats.contains_key(&tk) {
                    idx.termstats.insert(tk, stat);
                } else {
                    idx.postings_complete.store(false, Ordering::Release);
                }
            }
            None => {
                idx.postings.remove(&tk);
                idx.termstats.remove(&tk);
            }
        }
    }

    // Normalize docs_patch: guarantee strictly ascending unique docids (last-write-wins, `18-3`).
    let normalized_storage: Vec<&BatchDocPatch>;
    let docs_norm: Vec<&BatchDocPatch> = if docs_patch.windows(2).all(|w| w[0].0 < w[1].0) {
        docs_patch.iter().collect()
    } else {
        let mut indexed: Vec<(usize, &BatchDocPatch)> = docs_patch.iter().enumerate().collect();
        indexed.sort_by(|a, b| a.1 .0.cmp(&b.1 .0).then(a.0.cmp(&b.0)));
        let mut dedup: Vec<&BatchDocPatch> = Vec::with_capacity(indexed.len());
        for (_, item) in indexed {
            if dedup.last().is_some_and(|prev| prev.0 == item.0) {
                if let Some(last) = dedup.last_mut() {
                    *last = item;
                }
            } else {
                dedup.push(item);
            }
        }
        normalized_storage = dedup;
        normalized_storage
    };

    let mut invalidate_vec = touched_vec;
    for (docid, rec_opt, src_opt) in &docs_norm {
        match rec_opt {
            Some(rec) => {
                if !rec.vector.is_empty() {
                    invalidate_vec = true;
                }
                if idx.docs.len() < MAX_DOCS_PER_INDEX || idx.docs.contains_key(docid) {
                    idx.docs.insert(docid.clone(), Some(Arc::clone(rec)));
                }
                if idx.sources.len() < MAX_DOCS_PER_INDEX || idx.sources.contains_key(docid) {
                    idx.sources.insert(docid.clone(), src_opt.clone());
                }
            }
            None => {
                invalidate_vec = true;
                if idx.docs.len() < MAX_DOCS_PER_INDEX || idx.docs.contains_key(docid) {
                    idx.docs.insert(docid.clone(), None);
                } else {
                    idx.docs.remove(docid);
                }
                if idx.sources.len() < MAX_DOCS_PER_INDEX || idx.sources.contains_key(docid) {
                    idx.sources.insert(docid.clone(), None);
                } else {
                    idx.sources.remove(docid);
                }
            }
        }
    }

    // O(N + M) sorted merge for all_docids under a single write lock.
    {
        let mut all_g = idx.all_docids.write();
        if let Some(list) = all_g.as_mut() {
            let mut merged = Vec::with_capacity(list.len() + docs_norm.len());
            let (mut i, mut j) = (0usize, 0usize);
            while i < list.len() && j < docs_norm.len() {
                match list[i].as_slice().cmp(docs_norm[j].0.as_slice()) {
                    std::cmp::Ordering::Less => {
                        merged.push(list[i].clone());
                        i += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        if docs_norm[j].1.is_some() {
                            merged.push(list[i].clone());
                        }
                        i += 1;
                        j += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        if docs_norm[j].1.is_some() {
                            merged.push(docs_norm[j].0.clone());
                        }
                        j += 1;
                    }
                }
            }
            while i < list.len() {
                merged.push(list[i].clone());
                i += 1;
            }
            while j < docs_norm.len() {
                if docs_norm[j].1.is_some() {
                    merged.push(docs_norm[j].0.clone());
                }
                j += 1;
            }
            *list = Arc::new(merged);
        }
    }

    // O(N + M) sorted merge for DocSlotTable + columnar agg caches under a single write lock.
    {
        let mut st_g = idx.slot_table.write();
        if let Some(tbl) = st_g.as_mut() {
            let refs: Vec<(&[u8], Option<&DocRecord>, Option<&Value>)> = docs_norm
                .iter()
                .map(|(id, r, s)| (id.as_slice(), r.as_deref(), s.as_deref()))
                .collect();
            *tbl = Arc::new(tbl.patched_batch(&refs));
            idx.slot_epoch.fetch_add(1, Ordering::Release);
        }
    }

    if invalidate_vec {
        *idx.vectors.write() = None;
        *idx.hnsw.write() = None;
        *idx.hnsw_sq8.write() = None;
    }
}
