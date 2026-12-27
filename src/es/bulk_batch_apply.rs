//! Batch posting merge and `WriteBatch` + `IndexHotCache` finalization for ES `_bulk` (`32-4`).

use std::sync::Arc;

use crate::search::ft_index;
use crate::search::hot_cache::{self, BatchDocPatch, BatchPostingPatch};
use crate::search::index_codec::{
    doc_key, encode_doc, encode_numval, encode_posting2, encode_termstat, numval_key,
    posting2_key, posting_key, termstat_key, PostEntry, TermStat,
};
use crate::store::{Store, WriteBatch};

use super::{ChunkState, DirtyDocVal, TermDelta, TermKey};

fn merge_postings_linear(
    base: &[PostEntry],
    mut ops: Vec<(Vec<u8>, Option<PostEntry>)>,
) -> Vec<PostEntry> {
    ops.sort_by(|a, b| a.0.cmp(&b.0));
    if base.is_empty() {
        return ops.into_iter().filter_map(|(_, e)| e).collect();
    }
    let mut out = Vec::with_capacity(base.len() + ops.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < base.len() && j < ops.len() {
        match base[i].docid.as_slice().cmp(ops[j].0.as_slice()) {
            std::cmp::Ordering::Less => {
                out.push(base[i].clone());
                i += 1;
            }
            std::cmp::Ordering::Equal => {
                if let Some(entry) = ops[j].1.take() {
                    out.push(entry);
                }
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Greater => {
                if let Some(entry) = ops[j].1.take() {
                    out.push(entry);
                }
                j += 1;
            }
        }
    }
    out.extend_from_slice(&base[i..]);
    while j < ops.len() {
        if let Some(entry) = ops[j].1.take() {
            out.push(entry);
        }
        j += 1;
    }
    out
}

type PostingCacheVal = (Arc<Vec<PostEntry>>, TermStat);
type EncodedPostingOut = (TermKey, Option<(Vec<u8>, Vec<u8>, Option<PostingCacheVal>)>);
type TermJob = (TermKey, Option<Arc<Vec<PostEntry>>>, TermStat, TermDelta);
type EncodedDocOut = (Vec<u8>, Option<Vec<u8>>);

pub(super) fn finalize_batch(
    st: ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    keep_cache_patch: bool,
) -> Result<(WriteBatch, Vec<BatchDocPatch>, Vec<BatchPostingPatch>, bool), String> {
    let skip_v1 = st.skip_legacy_v1_del;
    let empty_on_entry = st.empty_on_entry;
    let cache_complete = st.cache.as_deref().is_some_and(hot_cache::is_postings_complete);
    let cache_ref = st.cache.as_deref();

    // Load base postings (usually 100% RAM cache hit or empty_on_entry).
    let mut term_jobs: Vec<TermJob> =
        Vec::with_capacity(st.term_deltas.len());
    for ((field, term), td) in st.term_deltas {
        let (base_arc, stat) = if empty_on_entry {
            (None, TermStat { df: 0, total_tf: 0 })
        } else if let Some((p, s)) = cache_ref.and_then(|c| hot_cache::peek_posting_and_stat(c, &field, &term)) {
            (Some(p), s)
        } else if cache_complete {
            (None, TermStat { df: 0, total_tf: 0 })
        } else {
            let p = ft_index::read_posting_raw(store, prefix, ikey, &field, &term)?;
            let s = ft_index::read_termstat_raw(store, prefix, ikey, &field, &term)?;
            (Some(Arc::new(p)), s)
        };
        term_jobs.push(((field, term), base_arc, stat, td));
    }

    let encode_term_job = |(tk, base_arc, mut stat, td): TermJob| -> EncodedPostingOut {
        let ops: Vec<(Vec<u8>, Option<PostEntry>)> = td.doc_ops.into_iter().collect();
        let merged = merge_postings_linear(base_arc.as_deref().map_or(&[], Vec::as_slice), ops);
        stat.df = (stat.df as i64 + td.df_delta).max(0) as u64;
        stat.total_tf = (stat.total_tf as i64 + td.tf_delta).max(0) as u64;
        if merged.is_empty() {
            (tk, None)
        } else {
            let pbytes = encode_posting2(&merged);
            let tbytes = encode_termstat(&stat);
            let cache_val = if keep_cache_patch { Some((Arc::new(merged), stat)) } else { None };
            (tk, Some((pbytes, tbytes, cache_val)))
        }
    };

    let mut dirty_vec: Vec<(Vec<u8>, DirtyDocVal)> = st.dirty_docs.into_iter().collect();
    let parallel = dirty_vec.len() >= 256;

    let (encoded_postings, encoded_docs): (Vec<EncodedPostingOut>, Vec<EncodedDocOut>) = if parallel {
        std::thread::scope(|s| -> Result<(Vec<EncodedPostingOut>, Vec<EncodedDocOut>), String> {
            let h_post = s.spawn(|| -> Result<Vec<EncodedPostingOut>, String> {
                let n = term_jobs.len();
                if n >= 16 {
                    let mid = n / 2;
                    let right = term_jobs.split_off(mid);
                    std::thread::scope(|s2| {
                        let hr = s2.spawn(|| right.into_iter().map(&encode_term_job).collect::<Vec<_>>());
                        let mut left_out: Vec<_> = term_jobs.into_iter().map(&encode_term_job).collect();
                        let r_out = hr.join().map_err(|_| "es bulk posting sub-worker panicked".to_string())?;
                        left_out.extend(r_out);
                        Ok(left_out)
                    })
                } else {
                    Ok(term_jobs.into_iter().map(&encode_term_job).collect())
                }
            });
            let docs_out = {
                let mid = dirty_vec.len() / 2;
                let (d_left, d_right) = dirty_vec.split_at(mid);
                std::thread::scope(|s2| -> Result<Vec<EncodedDocOut>, String> {
                    let hr = s2.spawn(|| {
                        d_right
                            .iter()
                            .map(|(id, (r, _))| (doc_key(prefix, ikey, id), r.as_ref().map(|x| encode_doc(x))))
                            .collect::<Vec<_>>()
                    });
                    let mut left_out: Vec<_> = d_left
                        .iter()
                        .map(|(id, (r, _))| (doc_key(prefix, ikey, id), r.as_ref().map(|x| encode_doc(x))))
                        .collect();
                    let r_out = hr.join().map_err(|_| "es bulk doc sub-worker panicked".to_string())?;
                    left_out.extend(r_out);
                    Ok(left_out)
                })?
            };
            let post_out = h_post
                .join()
                .map_err(|_| "es bulk posting worker panicked".to_string())??;
            Ok((post_out, docs_out))
        })?
    } else {
        let p_out = term_jobs.into_iter().map(encode_term_job).collect();
        let d_out = dirty_vec
            .iter()
            .map(|(id, (r, _))| (doc_key(prefix, ikey, id), r.as_ref().map(|x| encode_doc(x))))
            .collect();
        (p_out, d_out)
    };

    let mut batch = WriteBatch::default();
    let mut postings_patch = if keep_cache_patch { Vec::with_capacity(encoded_postings.len()) } else { Vec::new() };
    for ((field, term), res) in encoded_postings {
        let pkey2 = posting2_key(prefix, ikey, &field, &term);
        let tkey = termstat_key(prefix, ikey, &field, &term);
        match res {
            None => {
                if !skip_v1 {
                    batch.delete(posting_key(prefix, ikey, &field, &term));
                }
                batch.delete(pkey2);
                batch.delete(tkey);
                if keep_cache_patch {
                    postings_patch.push(((field, term), None));
                }
            }
            Some((pbytes, tbytes, cache_val)) => {
                if !skip_v1 {
                    batch.delete(posting_key(prefix, ikey, &field, &term));
                }
                batch.put(pkey2, pbytes);
                batch.put(tkey, tbytes);
                if let Some(cv) = cache_val {
                    postings_patch.push(((field, term), Some(cv)));
                }
            }
        }
    }

    for ((field, docid), val) in st.numvals {
        let nkey = numval_key(prefix, ikey, &field, &docid);
        match val {
            Some(v) => batch.put(nkey, encode_numval(v)),
            None => batch.delete(nkey),
        }
    }

    for (dkey, val) in encoded_docs {
        match val {
            Some(bytes) => batch.put(dkey, bytes),
            None => batch.delete(dkey),
        }
    }

    let mut docs_patch = if keep_cache_patch {
        dirty_vec.drain(..).map(|(id, (r, s))| (id, r, s)).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if keep_cache_patch {
        docs_patch.sort_by(|a, b| a.0.cmp(&b.0));
    }
    ft_index::put_meta_no_evict(&mut batch, prefix, ikey, &st.meta);
    Ok((batch, docs_patch, postings_patch, st.touched_vec))
}
