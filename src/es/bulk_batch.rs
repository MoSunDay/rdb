//! Single-`WriteBatch` atomic batch executor for Elasticsearch `_bulk` (`13-4`).
//!
//! Coalesces contiguous same-index `index`/`create`/`delete` ops (up to `CHUNK_MAX`)
//! under ONE latch acquisition and ONE ORkv `WriteBatch` commit (1 `fdatasync` per
//! chunk). Each touched `(field, term)` posting list is loaded once, mutated in
//! memory via `BTreeMap<docid, PostEntry>`, and encoded once on commit.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::command::keys_core;
use crate::ds::latch;
use crate::search::ann;
use crate::search::ft_cmd::{doc_record_of, index_state, IndexState};
use crate::search::ft_index::{self, numeric_fields, vector_field};
use crate::search::hot_cache;
use crate::search::index_codec::{
    doc_key, encode_doc, encode_numval, encode_posting2, encode_termstat, numval_key,
    posting2_key, posting_key, termstat_key, DocRecord, IndexMeta, PostEntry, TermStat,
    NO_CENTROID,
};
use crate::state::Shared;
use crate::store::{Store, WriteBatch};

use super::bulk::{BulkOp, MAX_ID_LEN};
use super::reply;
use super::write::{self, EsErr};

pub const CHUNK_MAX: usize = 1000;

pub fn can_batch_action(action: &str) -> bool {
    matches!(action, "index" | "create" | "delete")
}

type TermKey = (Vec<u8>, Vec<u8>);
type PostingOverlay = (BTreeMap<Vec<u8>, PostEntry>, TermStat);
type DeltaMap = HashMap<TermKey, (i64, i64, u64)>;

struct ChunkState {
    meta: IndexMeta,
    docs: HashMap<Vec<u8>, Option<DocRecord>>,
    dirty_docs: HashMap<Vec<u8>, Option<DocRecord>>,
    postings: HashMap<TermKey, PostingOverlay>,
    numvals: HashMap<(Vec<u8>, Vec<u8>), Option<f64>>,
    num_fields: Vec<Vec<u8>>,
    vec_dim: Option<u64>,
    mutated: bool,
}

fn valid_doc_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && !id.starts_with('_')
        && !id.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'/')
}

fn ok_item(act: &str, idx: &str, id: &str, status: u16, res: &str) -> Value {
    reply::bulk_item(act, idx, id, status, Some(res), None)
}

fn es_err_item(act: &str, idx: &str, id: &str, e: &EsErr) -> Value {
    reply::bulk_item(act, idx, id, e.status, None, Some(json!({"type": e.es_type, "reason": e.reason})))
}

fn all_err(chunk: &[(BulkOp, Option<Vec<u8>>)], index: &str, e: &EsErr) -> Option<(Vec<Value>, bool)> {
    Some((chunk.iter().map(|(op, _)| es_err_item(&op.action, index, &op.id, e)).collect(), true))
}

fn load_doc<'a>(
    st: &'a mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    docid: &[u8],
) -> Result<&'a Option<DocRecord>, String> {
    if !st.docs.contains_key(docid) {
        st.docs.insert(docid.to_vec(), ft_index::read_doc_raw(store, prefix, ikey, docid)?);
    }
    Ok(st.docs.get(docid).expect("doc inserted"))
}

fn load_posting<'a>(
    st: &'a mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    field: &[u8],
    term: &[u8],
) -> Result<&'a mut (BTreeMap<Vec<u8>, PostEntry>, TermStat), String> {
    let key = (field.to_vec(), term.to_vec());
    if !st.postings.contains_key(&key) {
        let entries = ft_index::read_posting_raw(store, prefix, ikey, field, term)?;
        let stat = ft_index::read_termstat_raw(store, prefix, ikey, field, term)?;
        let map = entries.into_iter().map(|e| (e.docid.clone(), e)).collect();
        st.postings.insert(key.clone(), (map, stat));
    }
    Ok(st.postings.get_mut(&key).expect("posting inserted"))
}

fn apply_put(
    st: &mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    docid: &[u8],
    body: &[u8],
    create_only: bool,
) -> Result<bool, EsErr> {
    let old = load_doc(st, store, prefix, ikey, docid).map_err(EsErr::from)?.clone();
    if create_only && old.is_some() {
        return Err(EsErr::new(
            409,
            "version_conflict_engine_exception",
            format!("[{}]: version conflict, document already exists (1)", String::from_utf8_lossy(docid)),
        ));
    }
    let (mut rec, numvals, positions) = doc_record_of(&st.meta, body)
        .map_err(|e| EsErr::new(400, "document_parsing_exception", e.trim_start_matches("ERR ")))?;
    if let Some(dim) = st.vec_dim {
        if !rec.vector.is_empty() && rec.vector.len() != dim as usize {
            return Err(EsErr::new(400, "document_parsing_exception", "vector dimension mismatch"));
        }
        rec.centroid = NO_CENTROID;
    }

    let mut deltas: DeltaMap = HashMap::new();
    for t in &rec.terms {
        let e = deltas.entry((t.field.clone(), t.term.clone())).or_insert((0, 0, 0));
        e.0 += t.tf as i64;
        e.1 += 1;
    }
    if let Some(old_doc) = &old {
        for t in &old_doc.terms {
            let e = deltas.entry((t.field.clone(), t.term.clone())).or_insert((0, 0, 0));
            e.0 -= t.tf as i64;
            e.1 -= 1;
            e.2 += t.tf;
        }
    }
    for ((field, term), (tf_delta, df_delta, old_tf)) in deltas {
        let (pmap, stat) = load_posting(st, store, prefix, ikey, &field, &term).map_err(EsErr::from)?;
        let new_tf = (old_tf as i64 + tf_delta).max(0) as u64;
        if new_tf == 0 {
            pmap.remove(docid);
        } else {
            let pos = positions
                .iter()
                .find(|(f, t, _)| f == &field && t == &term)
                .map_or_else(Vec::new, |(_, _, p)| p.clone());
            pmap.insert(docid.to_vec(), PostEntry { docid: docid.to_vec(), tf: new_tf, positions: pos });
        }
        stat.df = (stat.df as i64 + df_delta).max(0) as u64;
        stat.total_tf = (stat.total_tf as i64 + tf_delta).max(0) as u64;
    }

    for field in st.num_fields.clone() {
        let val = numvals.iter().find(|(n, _)| *n == field).map(|(_, v)| *v);
        st.numvals.insert((field, docid.to_vec()), val);
    }
    let was_new = old.is_none();
    if was_new {
        st.meta.num_docs += 1;
    }
    st.meta.sum_doclen = (st.meta.sum_doclen + rec.doclen).wrapping_sub(old.as_ref().map_or(0, |o| o.doclen));
    st.docs.insert(docid.to_vec(), Some(rec.clone()));
    st.dirty_docs.insert(docid.to_vec(), Some(rec));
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
    let Some(old) = load_doc(st, store, prefix, ikey, docid).map_err(EsErr::from)?.clone() else {
        return Ok(None);
    };
    for t in &old.terms {
        let (pmap, stat) = load_posting(st, store, prefix, ikey, &t.field, &t.term).map_err(EsErr::from)?;
        pmap.remove(docid);
        stat.df = stat.df.saturating_sub(1);
        stat.total_tf = stat.total_tf.saturating_sub(t.tf);
    }
    for field in st.num_fields.clone() {
        st.numvals.insert((field, docid.to_vec()), None);
    }
    st.meta.num_docs = st.meta.num_docs.saturating_sub(1);
    st.meta.sum_doclen = st.meta.sum_doclen.saturating_sub(old.doclen);
    st.docs.insert(docid.to_vec(), None);
    st.dirty_docs.insert(docid.to_vec(), None);
    st.mutated = true;
    Ok(Some(()))
}

fn finalize_batch(st: ChunkState, prefix: &[u8], ikey: &[u8]) -> WriteBatch {
    let mut batch = WriteBatch::default();
    for ((field, term), (pmap, stat)) in st.postings {
        let pkey = posting_key(prefix, ikey, &field, &term);
        let pkey2 = posting2_key(prefix, ikey, &field, &term);
        let tkey = termstat_key(prefix, ikey, &field, &term);
        if pmap.is_empty() {
            batch.delete(pkey);
            batch.delete(pkey2);
            batch.delete(tkey);
        } else {
            let entries: Vec<PostEntry> = pmap.into_values().collect();
            batch.delete(pkey);
            batch.put(pkey2, encode_posting2(&entries));
            batch.put(tkey, encode_termstat(&stat));
        }
    }
    for ((field, docid), val) in st.numvals {
        let nkey = numval_key(prefix, ikey, &field, &docid);
        match val {
            Some(v) => batch.put(nkey, encode_numval(v)),
            None => batch.delete(nkey),
        }
    }
    for (docid, rec) in st.dirty_docs {
        let dkey = doc_key(prefix, ikey, &docid);
        match rec {
            Some(r) => batch.put(dkey, encode_doc(&r)),
            None => batch.delete(dkey),
        }
    }
    ft_index::put_meta_no_evict(&mut batch, prefix, ikey, &st.meta);
    batch
}

/// Execute a contiguous same-index chunk of `index`/`create`/`delete` ops in ONE
/// latch acquisition and ONE ORkv `WriteBatch` fsync. Returns `None` only when
/// the index already has a built ANN centroid table (caller falls back per-op).
pub async fn exec_chunk(
    shared: &Shared,
    index: &str,
    chunk: &[(BulkOp, Option<Vec<u8>>)],
) -> Option<(Vec<Value>, bool)> {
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

    let mut st = ChunkState {
        num_fields: numeric_fields(&meta),
        vec_dim: vector_field(&meta).map(|(_, d)| d),
        meta,
        docs: HashMap::with_capacity(chunk.len()),
        dirty_docs: HashMap::with_capacity(chunk.len()),
        postings: HashMap::new(),
        numvals: HashMap::new(),
        mutated: false,
    };
    let mut items = Vec::with_capacity(chunk.len());
    let mut errors = false;

    for (op, source) in chunk {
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
                let Some(src) = source.as_deref() else {
                    continue;
                };
                if !op.id.is_empty() && !valid_doc_id(&op.id) {
                    errors = true;
                    let e = EsErr::new(400, "illegal_argument_exception", "invalid document id");
                    items.push(es_err_item(&op.action, index, &op.id, &e));
                    continue;
                }
                let (id, create_only) = if op.id.is_empty() {
                    (write::auto_id(), false)
                } else {
                    (op.id.clone(), act == "create")
                };
                match apply_put(&mut st, &shared.store, &prefix, ikey, id.as_bytes(), src, create_only) {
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
        let small_patch = st.dirty_docs.len() <= 128;
        let patch_items: Vec<(Vec<u8>, Option<crate::search::index_codec::DocRecord>)> =
            if small_patch {
                st.dirty_docs
                    .iter()
                    .map(|(id, rec)| (id.clone(), rec.clone()))
                    .collect()
            } else {
                Vec::new()
            };
        let old_docs_map: HashMap<Vec<u8>, crate::search::index_codec::DocRecord> = if small_patch {
            patch_items
                .iter()
                .filter_map(|(id, _)| {
                    ft_index::read_doc_raw(&shared.store, &prefix, ikey, id)
                        .ok()
                        .flatten()
                        .map(|r| (id.clone(), r))
                })
                .collect()
        } else {
            HashMap::new()
        };
        let batch = finalize_batch(st, &prefix, ikey);
        if let Err(e) =
            crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), batch)
                .await
        {
            return all_err(chunk, index, &EsErr::from(e));
        }
        if small_patch {
            for (id, new_rec) in &patch_items {
                hot_cache::patch_doc(
                    &shared.store,
                    &prefix,
                    ikey,
                    id,
                    old_docs_map.get(id),
                    new_rec.as_ref(),
                    None,
                );
            }
        } else {
            hot_cache::invalidate(&shared.store, &prefix, ikey);
        }
    }
    Some((items, errors))
}
