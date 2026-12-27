//! Atomic single-`fdatasync` `_bulk` `update` wave executor & doc preloader (`33-1`).
//!
//! Coalesces contiguous `_bulk` `update` ops (and mixed `index`/`create`/`update`/`delete`
//! chains on the same index) into ONE latch acquisition, ONE `store::multi_get_physical_slices`
//! cold preload, selective field-diff re-indexing for untouched indexed fields, and ONE
//! Aether ELR `WriteBatch` commit (`SyncMode::Full`, `RPO=0`).

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::search::ft_cmd::{doc_record_for_fields, doc_record_from_value};
use crate::search::hot_cache;
use crate::search::index_codec::{decode_doc, doc_key, DocRecord, FieldType, PostEntry, NO_CENTROID};
use crate::store::{self, Store};

use super::bulk::BulkOp;
use super::bulk_batch::{apply_parsed_put, load_doc, valid_doc_id, ChunkState};
use super::ops_ext::deep_merge_json;
use super::write::EsErr;

pub(super) struct ParsedUpdateBody {
    pub doc_patch: Option<Value>,
    pub doc_as_upsert: bool,
    pub upsert: Option<Value>,
}

pub(super) fn parse_update_body(body: &[u8]) -> Result<ParsedUpdateBody, EsErr> {
    let mut val: Value = serde_json::from_slice(body)
        .map_err(|_| EsErr::new(400, "x_content_parse_exception", "malformed update JSON"))?;
    let Some(obj) = val.as_object_mut() else {
        return Err(EsErr::new(400, "x_content_parse_exception", "update body must be a JSON object"));
    };
    let doc_as_upsert = obj.get("doc_as_upsert").and_then(Value::as_bool).unwrap_or(false);
    let doc_patch = obj.remove("doc");
    let upsert = obj.remove("upsert");
    if doc_patch.is_none() && upsert.is_none() {
        return Err(EsErr::new(400, "action_request_validation_exception", "update requires [doc] or [upsert]"));
    }
    if let Some(dp) = &doc_patch {
        if !dp.is_object() {
            return Err(EsErr::new(400, "action_request_validation_exception", "[doc] must be a JSON object"));
        }
    }
    Ok(ParsedUpdateBody { doc_patch, doc_as_upsert, upsert })
}

pub(super) fn preload_chunk_docs(
    st: &mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    chunk: &[(BulkOp, Option<Vec<u8>>)],
) -> Result<(), String> {
    if st.empty_on_entry {
        return Ok(());
    }
    let mut seen: HashSet<&[u8]> = HashSet::with_capacity(chunk.len());
    let mut misses: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (op, _) in chunk {
        if op.id.is_empty() || !valid_doc_id(&op.id) {
            continue;
        }
        let id = op.id.as_bytes();
        if !seen.insert(id) || st.docs.contains_key(id) {
            continue;
        }
        if let Some(known) = st.cache.as_deref().and_then(|c| hot_cache::peek_doc_known(c, id)) {
            st.docs.insert(id.to_vec(), known);
        } else {
            misses.push((id.to_vec(), doc_key(prefix, ikey, id)));
        }
    }
    if misses.is_empty() {
        return Ok(());
    }
    let refs: Vec<&[u8]> = misses.iter().map(|(_, k)| k.as_slice()).collect();
    let vals = store::multi_get_physical_slices(store, &refs)?;
    for ((docid, _), raw_opt) in misses.into_iter().zip(vals) {
        match raw_opt {
            None => {
                st.docs.insert(docid, None);
            }
            Some(raw) => {
                let rec = decode_doc(&raw).ok_or_else(|| "corrupt doc record".to_string())?;
                st.docs.insert(docid, Some(Arc::new(rec)));
            }
        }
    }
    Ok(())
}

fn apply_selective_update(
    st: &mut ChunkState,
    docid: &[u8],
    old_rec: &DocRecord,
    old_val: &Value,
    cur: Value,
    merged: Vec<u8>,
) -> Result<(), EsErr> {
    let old_map = old_val.as_object();
    let new_map = cur.as_object();
    let mut changed_mask: Vec<bool> = Vec::with_capacity(st.meta.fields.len());
    let mut any_changed = false;
    for f in &st.meta.fields {
        let name = String::from_utf8_lossy(&f.name);
        let changed = old_map.and_then(|m| m.get(name.as_ref()))
            != new_map.and_then(|m| m.get(name.as_ref()));
        changed_mask.push(changed);
        any_changed |= changed;
    }

    if !any_changed {
        let mut rec = old_rec.clone();
        rec.doc = merged;
        let arc_rec = Arc::new(rec);
        let arc_val = Arc::new(cur);
        st.docs.insert(docid.to_vec(), Some(Arc::clone(&arc_rec)));
        st.dirty_docs.insert(docid.to_vec(), (Some(arc_rec), Some(arc_val)));
        st.mutated = true;
        return Ok(());
    }

    let (mut partial_rec, numvals, mut positions, parsed_val) =
        doc_record_for_fields(&st.meta, cur, merged, |i| changed_mask[i])
            .map_err(|e| EsErr::new(400, "document_parsing_exception", e.trim_start_matches("ERR ")))?;

    let is_changed_field = |fname: &[u8]| -> bool {
        st.meta
            .fields
            .iter()
            .enumerate()
            .any(|(i, f)| changed_mask[i] && f.name.as_slice() == fname)
    };
    let is_text_field = |fname: &[u8]| -> bool {
        st.meta
            .fields
            .iter()
            .any(|f| f.name.as_slice() == fname && matches!(f.ftype, FieldType::Text))
    };

    let vec_changed = st
        .meta
        .fields
        .iter()
        .enumerate()
        .any(|(i, f)| changed_mask[i] && matches!(f.ftype, FieldType::Vector { .. }));
    if vec_changed {
        if let Some(dim) = st.vec_dim {
            if !partial_rec.vector.is_empty() && partial_rec.vector.len() != dim as usize {
                return Err(EsErr::new(400, "document_parsing_exception", "vector dimension mismatch"));
            }
            partial_rec.centroid = NO_CENTROID;
        }
        if !partial_rec.vector.is_empty() || !old_rec.vector.is_empty() {
            st.touched_vec = true;
        }
    } else {
        partial_rec.vector = old_rec.vector.clone();
        partial_rec.centroid = old_rec.centroid;
    }

    let mut kept_doclen = 0u64;
    let mut final_terms = Vec::with_capacity(old_rec.terms.len() + partial_rec.terms.len());
    for t in &old_rec.terms {
        if is_changed_field(&t.field) {
            let td = st.term_deltas.entry((t.field.clone(), t.term.clone())).or_default();
            td.df_delta -= 1;
            td.tf_delta -= t.tf as i64;
            td.doc_ops.insert(docid.to_vec(), None);
        } else {
            if is_text_field(&t.field) {
                kept_doclen += t.tf;
            }
            final_terms.push(t.clone());
        }
    }
    for t in &partial_rec.terms {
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
    final_terms.extend(partial_rec.terms);
    partial_rec.terms = final_terms;
    partial_rec.doclen += kept_doclen;

    for (i, f) in st.meta.fields.iter().enumerate() {
        if changed_mask[i] && matches!(f.ftype, FieldType::Numeric) {
            let val = numvals.iter().find(|(n, _)| n == &f.name).map(|(_, v)| *v);
            st.numvals.insert((f.name.clone(), docid.to_vec()), val);
        }
    }

    st.meta.sum_doclen = (st.meta.sum_doclen + partial_rec.doclen).wrapping_sub(old_rec.doclen);
    let arc_rec = Arc::new(partial_rec);
    let arc_val = Arc::new(parsed_val);
    st.docs.insert(docid.to_vec(), Some(Arc::clone(&arc_rec)));
    st.dirty_docs.insert(docid.to_vec(), (Some(arc_rec), Some(arc_val)));
    st.mutated = true;
    Ok(())
}

pub(super) fn apply_update_op(
    st: &mut ChunkState,
    store: &Store,
    prefix: &[u8],
    ikey: &[u8],
    docid_str: &str,
    parsed: Result<ParsedUpdateBody, EsErr>,
) -> Result<bool, EsErr> {
    let upd = parsed?;
    let docid = docid_str.as_bytes();
    let existing = load_doc(st, store, prefix, ikey, docid).map_err(EsErr::from)?;
    match existing {
        Some(old_rec) => {
            let old_val: Value = if let Some((_, Some(val_arc))) = st.dirty_docs.get(docid) {
                (**val_arc).clone()
            } else if let Some(Some(val_arc)) =
                st.cache.as_deref().and_then(|c| hot_cache::peek_source_known(c, docid))
            {
                (*val_arc).clone()
            } else {
                serde_json::from_slice(&old_rec.doc).unwrap_or_else(|_| Value::Object(Map::new()))
            };
            let mut cur = old_val.clone();
            if let Some(dp) = &upd.doc_patch {
                deep_merge_json(&mut cur, dp);
            }
            let merged = serde_json::to_vec(&cur)
                .map_err(|e| EsErr::new(500, "internal_server_error", e.to_string()))?;
            apply_selective_update(st, docid, &old_rec, &old_val, cur, merged)?;
            Ok(false)
        }
        None => {
            let seed = if upd.doc_as_upsert { upd.doc_patch } else { upd.upsert };
            let Some(seed_val) = seed else {
                return Err(EsErr::new(
                    404,
                    "document_missing_exception",
                    format!("[{docid_str}]: document missing"),
                ));
            };
            let raw = serde_json::to_vec(&seed_val)
                .map_err(|e| EsErr::new(500, "internal_server_error", e.to_string()))?;
            let parsed_doc = doc_record_from_value(&st.meta, seed_val, raw);
            let _ = apply_parsed_put(st, store, prefix, ikey, docid, parsed_doc, false)?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{aliases, bulk, dsl, exec, mget_fast, write};
    use crate::search::hot_cache;
    use crate::state::testutil;
    use serde_json::{json, Value};

    #[tokio::test]
    async fn bulk_update_wave_chained_semantics_errors_and_search_parity() {
        let shared = testutil::shared_with(crate::conf::Config::default());
        let mapping = br#"{"mappings":{"properties":{
            "title":{"type":"text"},
            "tag":{"type":"keyword"},
            "score":{"type":"long"},
            "vec":{"type":"dense_vector","dims":4}
        }}}"#;
        assert!(write::create_index(&shared, "u_idx", mapping).await.is_ok());
        assert_eq!(aliases::put_alias(&shared, "u_idx", "u_alias").status, 200);
        let seed = concat!(
            "{\"index\":{\"_id\":\"d1\"}}\n",
            "{\"title\":\"alpha old\",\"tag\":\"v1\",\"score\":10,\"meta\":{\"a\":1,\"b\":2},\"vec\":[1.0,0.0,0.0,0.0]}\n",
            "{\"index\":{\"_id\":\"d2\"}}\n",
            "{\"title\":\"beta\",\"tag\":\"v1\",\"score\":20}\n"
        );
        let r0 = bulk::run_bulk(&shared, "u_idx", seed.as_bytes()).await;
        assert_eq!(r0.status, 200);

        let prefix = crate::cluster_port::legacy_guard::key_prefix_for(&shared, b"u_idx");
        hot_cache::invalidate(&shared.store, &prefix, b"u_idx");
        let ndjson = concat!(
            "{\"update\":{\"_id\":\"d1\"}}\n",
            "{\"doc\":{\"title\":\"alpha fresh\",\"score\":99,\"meta\":{\"b\":20,\"c\":30},\"vec\":[0.0,1.0,0.0,0.0]}}\n",
            "{\"update\":{\"_id\":\"d1\"}}\n",
            "{\"doc\":{\"meta\":{\"c\":300},\"tag\":\"v2\"}}\n",
            "{\"update\":{\"_id\":\"missing_1\"}}\n",
            "{\"doc\":{\"title\":\"nope\"}}\n",
            "{\"update\":{\"_id\":\"missing_2\"}}\n",
            "{\"doc\":{\"title\":\"upserted two\",\"score\":42},\"doc_as_upsert\":true}\n",
            "{\"update\":{\"_id\":\"missing_3\"}}\n",
            "{\"doc\":{\"title\":\"ignored\"},\"upsert\":{\"title\":\"seed three\",\"score\":7}}\n",
            "{\"index\":{\"_id\":\"chain\"}}\n",
            "{\"title\":\"step1\",\"score\":1}\n",
            "{\"update\":{\"_id\":\"chain\"}}\n",
            "{\"doc\":{\"score\":2}}\n",
            "{\"delete\":{\"_id\":\"chain\"}}\n",
            "{\"update\":{\"_id\":\"chain\"}}\n",
            "{\"doc\":{\"title\":\"reborn\",\"score\":3},\"doc_as_upsert\":true}\n",
            "{\"update\":{\"_id\":\"d2\"}}\n",
            "{}\n"
        );
        let rep = bulk::run_bulk(&shared, "u_alias", ndjson.as_bytes()).await;
        assert_eq!(rep.status, 200);
        let v: Value = serde_json::from_slice(&rep.body).unwrap();
        assert_eq!(v["errors"], true);
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 10);
        assert_eq!(items[0]["update"]["status"], 200);
        assert_eq!(items[1]["update"]["status"], 200);
        assert_eq!(items[2]["update"]["status"], 404);
        assert_eq!(items[3]["update"]["status"], 201);
        assert_eq!(items[4]["update"]["status"], 201);
        assert_eq!(items[5]["index"]["status"], 201);
        assert_eq!(items[6]["update"]["status"], 200);
        assert_eq!(items[7]["delete"]["status"], 200);
        assert_eq!(items[8]["update"]["status"], 201);
        assert_eq!(items[9]["update"]["status"], 400);

        hot_cache::invalidate(&shared.store, &prefix, b"u_idx");
        let mg = mget_fast::mget_endpoint(
            &shared,
            Some("u_alias"),
            br#"{"ids":["d1","missing_2","missing_3","chain","missing_1"]}"#,
        );
        assert_eq!(mg.status, 200);
        let mv: Value = serde_json::from_slice(&mg.body).unwrap();
        let docs = mv["docs"].as_array().unwrap();
        assert_eq!(docs[0]["_index"], "u_idx");
        assert_eq!(docs[0]["_source"]["title"], "alpha fresh");
        assert_eq!(docs[0]["_source"]["tag"], "v2");
        assert_eq!(docs[0]["_source"]["score"], 99);
        assert_eq!(docs[0]["_source"]["meta"], json!({"a": 1, "b": 20, "c": 300}));
        assert_eq!(docs[1]["_source"]["title"], "upserted two");
        assert_eq!(docs[2]["_source"]["title"], "seed three");
        assert_eq!(docs[3]["_source"]["title"], "reborn");
        assert_eq!(docs[4]["found"], false);

        let meta = write::index_meta(&shared, "u_idx").ok().flatten().unwrap();
        let plan_old = dsl::parse_search(br#"{"query":{"match":{"title":"old"}}}"#).unwrap();
        let res_old = exec::execute(&shared.store, &prefix, b"u_idx", &meta, &plan_old).unwrap();
        assert_eq!(res_old.total, 0);
        let plan_new = dsl::parse_search(br#"{"query":{"match":{"title":"fresh"}}}"#).unwrap();
        let res_new = exec::execute(&shared.store, &prefix, b"u_idx", &meta, &plan_new).unwrap();
        assert_eq!(res_new.total, 1);
        assert_eq!(res_new.hits[0].docid, b"d1");
    }

    #[tokio::test]
    async fn mget_grouped_multi_index_alias_cold_and_warm_parity() {
        let shared = testutil::shared_with(crate::conf::Config::default());
        assert!(write::create_index(&shared, "mg_a", br#"{}"#).await.is_ok());
        assert!(write::create_index(&shared, "mg_b", br#"{}"#).await.is_ok());
        assert_eq!(aliases::put_alias(&shared, "mg_a", "alias_a").status, 200);
        assert!(write::put_doc(&shared, "mg_a", "1", br#"{"k":"v1","secret":"x"}"#, false).await.is_ok());
        assert!(write::put_doc(&shared, "mg_b", "2", br#"{"k":"v2","secret":"y"}"#, false).await.is_ok());
        let body = br#"{"_source_excludes":["secret"],"docs":[
            {"_index":"alias_a","_id":"1"},
            {"_index":"mg_b","_id":"2","_source":false},
            {"_index":"mg_a","_id":"1","_source":true},
            {"_index":"no_such_idx","_id":"9"},
            {"_index":"mg_b","_id":"missing"}
        ]}"#;
        let pa = crate::cluster_port::legacy_guard::key_prefix_for(&shared, b"mg_a");
        let pb = crate::cluster_port::legacy_guard::key_prefix_for(&shared, b"mg_b");
        hot_cache::invalidate(&shared.store, &pa, b"mg_a");
        hot_cache::invalidate(&shared.store, &pb, b"mg_b");
        let cold: Value = serde_json::from_slice(&mget_fast::mget_endpoint(&shared, None, body).body).unwrap();
        let _ = write::get_doc(&shared, "mg_a", "1");
        let _ = write::get_doc(&shared, "mg_b", "2");
        let warm: Value = serde_json::from_slice(&mget_fast::mget_endpoint(&shared, None, body).body).unwrap();
        assert_eq!(cold, warm);
        let docs = cold["docs"].as_array().unwrap();
        assert_eq!(docs[0]["_index"], "mg_a");
        assert_eq!(docs[0]["_source"], json!({"k": "v1"}));
        assert!(docs[1].get("_source").is_none() && docs[1]["found"] == true);
        assert_eq!(docs[2]["_source"], json!({"k": "v1", "secret": "x"}));
        assert_eq!(docs[3]["found"], false);
        assert_eq!(docs[4]["found"], false);

        let fast_body = br#"{"docs":[{"_index":"alias_a","_id":"1"},{"_index":"mg_b","_id":"2"}]}"#;
        hot_cache::invalidate(&shared.store, &pa, b"mg_a");
        hot_cache::invalidate(&shared.store, &pb, b"mg_b");
        let fc: Value = serde_json::from_slice(&mget_fast::mget_endpoint(&shared, None, fast_body).body).unwrap();
        assert_eq!(fc["docs"][0]["_source"], json!({"k": "v1", "secret": "x"}));
        assert_eq!(fc["docs"][1]["_source"], json!({"k": "v2", "secret": "y"}));
    }
}
