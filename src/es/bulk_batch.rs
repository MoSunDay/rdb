//! Single-`WriteBatch` atomic batch executor for Elasticsearch `_bulk` (`13-4`/`17-4`).
//!
//! Coalesces contiguous same-index `index`/`create`/`delete` ops (up to `CHUNK_MAX`)
//! under ONE latch acquisition and ONE Aether ELR `WriteBatch` commit (`fdatasync` `RPO=0`).
//! Parallelizes pure JSON/tokenization & posting/doc encoding across worker threads for
//! chunks >= 64 and patches `hot_cache` in O(N + M) via `patch_docs_batch` up to 2048 docs.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use crate::command::keys_core;
use crate::ds::latch;
use crate::search::ann;
use crate::search::ft_cmd::{doc_record_and_value_of, index_state, DocRecordWithValue, IndexState};
use crate::search::ft_index::{self, numeric_fields, vector_field};
use crate::search::hot_cache::{self, BatchDocPatch, BatchPostingPatch, IndexHotCache};
use crate::search::index_codec::{
    doc_key, encode_doc, encode_numval, encode_posting2, encode_termstat, numval_key,
    posting2_key, posting_key, termstat_key, DocRecord, IndexMeta, PostEntry, TermStat,
    NO_CENTROID,
};
use crate::state::Shared;
use crate::store::{Store, WriteBatch};

use super::bulk::{BulkOp, MAX_ID_LEN};
use super::reply::BulkItemFast;
use super::write::{self, EsErr};

pub const CHUNK_MAX: usize = 1000;
pub const MAX_INCREMENTAL_PATCH: usize = 2048;

pub fn can_batch_action(action: &str) -> bool {
    matches!(action, "index" | "create" | "delete")
}

type TermKey = (Vec<u8>, Vec<u8>);
type DirtyDocVal = (Option<Arc<DocRecord>>, Option<Arc<Value>>);

#[derive(Default)]
struct TermDelta {
    df_delta: i64,
    tf_delta: i64,
    doc_ops: HashMap<Vec<u8>, Option<PostEntry>>,
}

struct ChunkState {
    meta: IndexMeta,
    empty_on_entry: bool,
    skip_legacy_v1_del: bool,
    cache: Option<Arc<IndexHotCache>>,
    docs: HashMap<Vec<u8>, Option<Arc<DocRecord>>>,
    dirty_docs: HashMap<Vec<u8>, DirtyDocVal>,
    term_deltas: HashMap<TermKey, TermDelta>,
    numvals: HashMap<(Vec<u8>, Vec<u8>), Option<f64>>,
    num_fields: Vec<Vec<u8>>,
    vec_dim: Option<u64>,
    touched_vec: bool,
    mutated: bool,
}

fn valid_doc_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && !id.starts_with('_')
        && !id.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'/')
}

fn ok_item(act: &str, idx: &str, id: &str, status: u16, res: &'static str) -> BulkItemFast {
    BulkItemFast {
        action: act.to_string(),
        index: idx.to_string(),
        id: id.to_string(),
        status,
        result: Some(res),
        err_type: None,
        err_reason: None,
    }
}

fn es_err_item(act: &str, idx: &str, id: &str, e: &EsErr) -> BulkItemFast {
    BulkItemFast {
        action: act.to_string(),
        index: idx.to_string(),
        id: id.to_string(),
        status: e.status,
        result: None,
        err_type: Some(e.es_type.clone()),
        err_reason: Some(e.reason.clone()),
    }
}

fn all_err(
    chunk: &[(BulkOp, Option<Vec<u8>>)],
    index: &str,
    e: &EsErr,
) -> Option<(Vec<BulkItemFast>, bool)> {
    Some((chunk.iter().map(|(op, _)| es_err_item(&op.action, index, &op.id, e)).collect(), true))
}

fn load_doc(
    st: &mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    docid: &[u8],
) -> Result<Option<Arc<DocRecord>>, String> {
    if let Some(hit) = st.docs.get(docid) {
        return Ok(hit.clone());
    }
    let loaded = if st.empty_on_entry {
        None
    } else if let Some(known) = st.cache.as_deref().and_then(|c| hot_cache::peek_doc_known(c, docid)) {
        known
    } else {
        ft_index::read_doc_raw(store, prefix, ikey, docid)?.map(Arc::new)
    };
    st.docs.insert(docid.to_vec(), loaded.clone());
    Ok(loaded)
}

fn apply_parsed_put(
    st: &mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    docid: &[u8],
    parsed: Result<DocRecordWithValue, &'static str>,
    create_only: bool,
) -> Result<bool, EsErr> {
    let old = load_doc(st, store, prefix, ikey, docid).map_err(EsErr::from)?;
    if create_only && old.is_some() {
        return Err(EsErr::new(
            409,
            "version_conflict_engine_exception",
            format!("[{}]: version conflict, document already exists (1)", String::from_utf8_lossy(docid)),
        ));
    }
    let (mut rec, numvals, mut positions, parsed_val) = parsed
        .map_err(|e| EsErr::new(400, "document_parsing_exception", e.trim_start_matches("ERR ")))?;
    if let Some(dim) = st.vec_dim {
        if !rec.vector.is_empty() && rec.vector.len() != dim as usize {
            return Err(EsErr::new(400, "document_parsing_exception", "vector dimension mismatch"));
        }
        rec.centroid = NO_CENTROID;
    }
    if !rec.vector.is_empty() || old.as_ref().is_some_and(|o| !o.vector.is_empty()) {
        st.touched_vec = true;
    }

    if let Some(old_doc) = &old {
        for t in &old_doc.terms {
            let td = st.term_deltas.entry((t.field.clone(), t.term.clone())).or_default();
            td.df_delta -= 1;
            td.tf_delta -= t.tf as i64;
            td.doc_ops.insert(docid.to_vec(), None);
        }
    }
    for t in &rec.terms {
        let pos = positions
            .iter_mut()
            .find(|(f, term, _)| f == &t.field && term == &t.term)
            .map_or_else(Vec::new, |(_, _, p)| std::mem::take(p));
        let td = st.term_deltas.entry((t.field.clone(), t.term.clone())).or_default();
        td.df_delta += 1;
        td.tf_delta += t.tf as i64;
        td.doc_ops.insert(
            docid.to_vec(),
            Some(PostEntry { docid: docid.to_vec(), tf: t.tf, positions: pos }),
        );
    }

    let was_new = old.is_none();
    for field in &st.num_fields {
        let val = numvals.iter().find(|(n, _)| n == field).map(|(_, v)| *v);
        if !was_new || val.is_some() {
            st.numvals.insert((field.clone(), docid.to_vec()), val);
        }
    }
    if was_new {
        st.meta.num_docs += 1;
    }
    st.meta.sum_doclen = (st.meta.sum_doclen + rec.doclen)
        .wrapping_sub(old.as_ref().map_or(0, |o| o.doclen));
    let arc_rec = Arc::new(rec);
    let arc_val = Arc::new(parsed_val);
    st.docs.insert(docid.to_vec(), Some(Arc::clone(&arc_rec)));
    st.dirty_docs.insert(docid.to_vec(), (Some(arc_rec), Some(arc_val)));
    st.mutated = true;
    Ok(was_new)
}

fn apply_delete(
    st: &mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    docid: &[u8],
) -> Result<Option<()>, EsErr> {
    let Some(old) = load_doc(st, store, prefix, ikey, docid).map_err(EsErr::from)? else {
        return Ok(None);
    };
    if !old.vector.is_empty() {
        st.touched_vec = true;
    }
    for t in &old.terms {
        let td = st.term_deltas.entry((t.field.clone(), t.term.clone())).or_default();
        td.df_delta -= 1;
        td.tf_delta -= t.tf as i64;
        td.doc_ops.insert(docid.to_vec(), None);
    }
    for field in &st.num_fields {
        st.numvals.insert((field.clone(), docid.to_vec()), None);
    }
    st.meta.num_docs = st.meta.num_docs.saturating_sub(1);
    st.meta.sum_doclen = st.meta.sum_doclen.saturating_sub(old.doclen);
    st.docs.insert(docid.to_vec(), None);
    st.dirty_docs.insert(docid.to_vec(), (None, None));
    st.mutated = true;
    Ok(Some(()))
}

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

fn finalize_batch(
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
    let parallel = dirty_vec.len() >= 64;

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

/// Execute a contiguous same-index chunk of `index`/`create`/`delete` ops in ONE
/// latch acquisition and ONE Aether ELR `WriteBatch` commit (`fdatasync` `RPO=0`).
pub async fn exec_chunk(
    shared: &Shared,
    index: &str,
    chunk: &[(BulkOp, Option<Vec<u8>>)],
) -> Option<(Vec<BulkItemFast>, bool)> {
    let prefix = match write::slot_check(shared, index) {
        Ok(p) => p,
        Err(e) => return all_err(chunk, index, &e),
    };
    let ikey = index.as_bytes();
    let _guard = latch::lock(&shared.latch, &keys_core::latch_key(&prefix, ikey)).await;
    let meta = match index_state(&shared.store, &prefix, ikey) {
        IndexState::Missing => return all_err(chunk, index, &EsErr::index_not_found(index)),
        IndexState::WrongType => {
            return all_err(
                chunk,
                index,
                &EsErr::new(400, "invalid_index_name_exception", format!("key [{index}] exists as a non-index type")),
            );
        }
        IndexState::Present(m) => m,
    };
    if let Some((vfield, _)) = vector_field(&meta) {
        if ann::has_centroid_table(&shared.store, &prefix, ikey, &vfield) {
            return None;
        }
    }

    // Parallel pure JSON parse + tokenization across up to 4 threads for >= 64 ops (`17-4`).
    let parsed_res: Result<Vec<Option<Result<DocRecordWithValue, &'static str>>>, ()> = if chunk.len() >= 64 {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 4);
        let slice_len = chunk.len().div_ceil(threads);
        std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .chunks(slice_len)
                .map(|sub| {
                    s.spawn(|| {
                        sub.iter()
                            .map(|(op, src)| {
                                if op.action == "delete" || (!op.id.is_empty() && !valid_doc_id(&op.id)) {
                                    None
                                } else {
                                    src.as_deref().map(|b| doc_record_and_value_of(&meta, b))
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut all = Vec::with_capacity(chunk.len());
            for h in handles {
                match h.join() {
                    Ok(part) => all.extend(part),
                    Err(_) => return Err(()),
                }
            }
            Ok(all)
        })
    } else {
        Ok(chunk
            .iter()
            .map(|(op, src)| {
                if op.action == "delete" || (!op.id.is_empty() && !valid_doc_id(&op.id)) {
                    None
                } else {
                    src.as_deref().map(|b| doc_record_and_value_of(&meta, b))
                }
            })
            .collect())
    };
    let mut pre_parsed = match parsed_res {
        Ok(v) => v,
        Err(()) => {
            return all_err(
                chunk,
                index,
                &EsErr::new(500, "internal_error", "es bulk parse worker panicked"),
            );
        }
    };

    let empty_on_entry = meta.num_docs == 0;
    let cache = if empty_on_entry && chunk.len() <= MAX_INCREMENTAL_PATCH {
        Some(hot_cache::init_empty_cache(&shared.store, &prefix, ikey))
    } else {
        hot_cache::try_get_cached_index(&shared.store, &prefix, ikey)
    };
    let skip_legacy_v1_del =
        empty_on_entry || cache.as_deref().is_some_and(hot_cache::is_postings_complete);
    let mut st = ChunkState {
        num_fields: numeric_fields(&meta),
        vec_dim: vector_field(&meta).map(|(_, d)| d),
        meta,
        empty_on_entry,
        skip_legacy_v1_del,
        cache,
        docs: HashMap::with_capacity(chunk.len()),
        dirty_docs: HashMap::with_capacity(chunk.len()),
        term_deltas: HashMap::new(),
        numvals: HashMap::new(),
        touched_vec: false,
        mutated: false,
    };
    let mut items = Vec::with_capacity(chunk.len());
    let mut errors = false;

    for (idx_i, (op, _)) in chunk.iter().enumerate() {
        match op.action.as_str() {
            "delete" => match apply_delete(&mut st, &shared.store, &prefix, ikey, op.id.as_bytes()) {
                Ok(Some(())) => items.push(ok_item(&op.action, index, &op.id, 200, "deleted")),
                Ok(None) => items.push(ok_item(&op.action, index, &op.id, 404, "not_found")),
                Err(e) => {
                    errors = true;
                    items.push(es_err_item(&op.action, index, &op.id, &e));
                }
            },
            act => {
                if !op.id.is_empty() && !valid_doc_id(&op.id) {
                    errors = true;
                    let e = EsErr::new(400, "illegal_argument_exception", "invalid document id");
                    items.push(es_err_item(&op.action, index, &op.id, &e));
                    continue;
                }
                let Some(parsed) = pre_parsed[idx_i].take() else {
                    continue;
                };
                let (id, create_only) = if op.id.is_empty() {
                    (write::auto_id(), false)
                } else {
                    (op.id.clone(), act == "create")
                };
                match apply_parsed_put(&mut st, &shared.store, &prefix, ikey, id.as_bytes(), parsed, create_only) {
                    Ok(true) => items.push(ok_item(&op.action, index, &id, 201, "created")),
                    Ok(false) => items.push(ok_item(&op.action, index, &id, 200, "updated")),
                    Err(e) => {
                        errors = true;
                        items.push(es_err_item(&op.action, index, &id, &e));
                    }
                }
            }
        }
    }

    if st.mutated {
        let do_batch_patch = st.dirty_docs.len() <= MAX_INCREMENTAL_PATCH && st.cache.is_some();
        let (batch, docs_patch, postings_patch, touched_vec) =
            match finalize_batch(st, &shared.store, &prefix, ikey, do_batch_patch) {
                Ok(res) => res,
                Err(e) => return all_err(chunk, index, &EsErr::from(e)),
            };
        if let Err(e) =
            crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), batch)
                .await
        {
            return all_err(chunk, index, &EsErr::from(e));
        }
        if do_batch_patch {
            hot_cache::patch_docs_batch(
                &shared.store,
                &prefix,
                ikey,
                &docs_patch,
                postings_patch,
                touched_vec,
            );
        } else {
            hot_cache::invalidate(&shared.store, &prefix, ikey);
        }
    }
    Some((items, errors))
}
