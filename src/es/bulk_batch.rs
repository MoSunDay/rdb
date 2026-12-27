//! Single-`WriteBatch` atomic batch executor for Elasticsearch `_bulk` (`13-4`/`17-4`/`33-1`).
//!
//! Coalesces contiguous same-index `index`/`create`/`update`/`delete` ops (up to `CHUNK_MAX`)
//! under ONE latch acquisition, ONE cold `multi_get` preload, and ONE Aether ELR `WriteBatch`
//! commit (`fdatasync` `RPO=0`). Parallelizes pure JSON/tokenization & posting/doc encoding
//! across worker threads for chunks >= 64 and patches `hot_cache` in O(N + M) via `patch_docs_batch`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use crate::command::keys_core;
use crate::ds::latch;
use crate::search::ann;
use crate::search::ft_cmd::{doc_record_and_value_of, index_state, DocRecordWithValue, IndexState};
use crate::search::ft_index::{self, numeric_fields, vector_field};
use crate::search::hot_cache::{self, IndexHotCache};
use crate::search::index_codec::{DocRecord, IndexMeta, PostEntry, NO_CENTROID};
use crate::state::Shared;
use crate::store::Store;

use super::aliases;
use super::bulk::{BulkOp, MAX_ID_LEN};
use super::bulk_update_fast::{
    apply_update_op, parse_update_body, preload_chunk_docs, ParsedUpdateBody,
};
use super::reply::BulkItemFast;
use super::write::{self, EsErr};

pub const CHUNK_MAX: usize = 1000;
pub const MAX_INCREMENTAL_PATCH: usize = 2048;

pub fn can_batch_action(action: &str) -> bool {
    matches!(action, "index" | "create" | "delete" | "update")
}

type TermKey = (Vec<u8>, Vec<u8>);
type DirtyDocVal = (Option<Arc<DocRecord>>, Option<Arc<Value>>);

#[derive(Default)]
pub(super) struct TermDelta {
    pub(super) df_delta: i64,
    pub(super) tf_delta: i64,
    pub(super) doc_ops: HashMap<Vec<u8>, Option<PostEntry>>,
}

pub(super) struct ChunkState {
    pub(super) meta: IndexMeta,
    pub(super) empty_on_entry: bool,
    pub(super) skip_legacy_v1_del: bool,
    pub(super) cache: Option<Arc<IndexHotCache>>,
    pub(super) docs: HashMap<Vec<u8>, Option<Arc<DocRecord>>>,
    pub(super) dirty_docs: HashMap<Vec<u8>, DirtyDocVal>,
    pub(super) term_deltas: HashMap<TermKey, TermDelta>,
    pub(super) numvals: HashMap<(Vec<u8>, Vec<u8>), Option<f64>>,
    pub(super) num_fields: Vec<Vec<u8>>,
    pub(super) vec_dim: Option<u64>,
    pub(super) touched_vec: bool,
    pub(super) mutated: bool,
}

enum PreParsed {
    Doc(Result<DocRecordWithValue, &'static str>),
    Update(Result<ParsedUpdateBody, EsErr>),
}

pub(super) fn valid_doc_id(id: &str) -> bool {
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

pub(super) fn load_doc(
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

pub(super) fn apply_parsed_put(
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

fn parse_chunk_item(meta: &IndexMeta, op: &BulkOp, src: Option<&[u8]>) -> Option<PreParsed> {
    if op.action == "delete" {
        return None;
    }
    if op.action == "update" {
        if !valid_doc_id(&op.id) {
            return None;
        }
        return src.map(|b| PreParsed::Update(parse_update_body(b)));
    }
    if !op.id.is_empty() && !valid_doc_id(&op.id) {
        return None;
    }
    src.map(|b| PreParsed::Doc(doc_record_and_value_of(meta, b)))
}

#[path = "bulk_batch_apply.rs"]
mod bulk_batch_apply;
use self::bulk_batch_apply::finalize_batch;

/// Execute a contiguous same-index chunk of `index`/`create`/`update`/`delete` ops in ONE
/// latch acquisition and ONE Aether ELR `WriteBatch` commit (`fdatasync` `RPO=0`).
pub async fn exec_chunk(
    shared: &Shared,
    index: &str,
    chunk: &[(BulkOp, Option<Vec<u8>>)],
) -> Option<(Vec<BulkItemFast>, bool)> {
    let target_owned = aliases::resolve_one(shared, index);
    let target = target_owned.as_str();
    let prefix = match write::slot_check(shared, target) {
        Ok(p) => p,
        Err(e) => return all_err(chunk, index, &e),
    };
    let ikey = target.as_bytes();
    let _guard = latch::lock(&shared.latch, &keys_core::latch_key(&prefix, ikey)).await;
    let meta = match index_state(&shared.store, &prefix, ikey) {
        IndexState::Missing => return all_err(chunk, index, &EsErr::index_not_found(target)),
        IndexState::WrongType => {
            return all_err(
                chunk,
                index,
                &EsErr::new(400, "invalid_index_name_exception", format!("key [{target}] exists as a non-index type")),
            );
        }
        IndexState::Present(m) => m,
    };
    if let Some((vfield, _)) = vector_field(&meta) {
        if ann::has_centroid_table(&shared.store, &prefix, ikey, &vfield) {
            return None;
        }
    }

    // Parallel pure JSON parse + tokenization across up to 4 threads for >= 64 ops (`17-4`/`33-1`).
    let parsed_res: Result<Vec<Option<PreParsed>>, ()> = if chunk.len() >= 256 {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 4);
        let slice_len = chunk.len().div_ceil(threads);
        std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .chunks(slice_len)
                .map(|sub| {
                    s.spawn(|| {
                        sub.iter()
                            .map(|(op, src)| parse_chunk_item(&meta, op, src.as_deref()))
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
            .map(|(op, src)| parse_chunk_item(&meta, op, src.as_deref()))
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
    if let Err(e) = preload_chunk_docs(&mut st, &shared.store, &prefix, ikey, chunk) {
        return all_err(chunk, index, &EsErr::from(e));
    }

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
            "update" => {
                if !valid_doc_id(&op.id) {
                    errors = true;
                    let e = EsErr::new(400, "illegal_argument_exception", "invalid document id");
                    items.push(es_err_item(&op.action, index, &op.id, &e));
                    continue;
                }
                let Some(PreParsed::Update(parsed)) = pre_parsed[idx_i].take() else {
                    continue;
                };
                match apply_update_op(&mut st, &shared.store, &prefix, ikey, &op.id, parsed) {
                    Ok(true) => items.push(ok_item(&op.action, index, &op.id, 201, "created")),
                    Ok(false) => items.push(ok_item(&op.action, index, &op.id, 200, "updated")),
                    Err(e) => {
                        errors = true;
                        items.push(es_err_item(&op.action, index, &op.id, &e));
                    }
                }
            }
            act => {
                if !op.id.is_empty() && !valid_doc_id(&op.id) {
                    errors = true;
                    let e = EsErr::new(400, "illegal_argument_exception", "invalid document id");
                    items.push(es_err_item(&op.action, index, &op.id, &e));
                    continue;
                }
                let Some(PreParsed::Doc(parsed)) = pre_parsed[idx_i].take() else {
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
