//! Index-grouped, zero-copy ES `_mget` endpoint (`32-1` hardening + `33-1` 10x+ fast path).

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use serde_json::Value;

use crate::cluster_port::legacy_guard;
use crate::search::ft_cmd::{index_state, IndexState};
use crate::search::hot_cache;
use crate::search::index_codec::{decode_doc_source_slice, doc_key, DocRecord};
use crate::state::Shared;
use crate::store;

use super::aliases;
use super::dsl::SourceFilter;
use super::reply::Reply;
use super::source;
use super::write::EsErr;

#[path = "mget_parse.rs"]
mod mget_parse;
pub use self::mget_parse::MAX_MGET_DOCS;
use self::mget_parse::{parse_requests_full, try_parse_fast};

enum MgetSlot {
    NotFound,
    Err(EsErr),
    Cached(Arc<DocRecord>),
    Raw(Bytes),
}

#[inline]
fn push_json_str(buf: &mut Vec<u8>, s: &str) {
    if !s.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
        buf.push(b'"');
        buf.extend_from_slice(s.as_bytes());
        buf.push(b'"');
    } else {
        let _ = serde_json::to_writer(buf, s);
    }
}

#[inline]
fn fast_valid_json_obj(raw: &[u8]) -> Option<&[u8]> {
    let s = std::str::from_utf8(raw).ok()?.trim();
    if s.len() >= 2 && s.starts_with('{') && s.ends_with('}') {
        Some(s.as_bytes())
    } else {
        None
    }
}

fn emit_found_doc(buf: &mut Vec<u8>, raw_doc: &[u8], sf: Option<&SourceFilter>) {
    buf.extend_from_slice(b",\"_version\":1,\"found\":true");
    if let Some(f) = sf {
        if f.disabled {
            buf.push(b'}');
            return;
        }
        if !f.includes.is_empty() || !f.excludes.is_empty() {
            let src: Value = serde_json::from_slice(raw_doc).unwrap_or(Value::Null);
            let shaped = source::filter_source(&src, f);
            buf.extend_from_slice(b",\"_source\":");
            let _ = serde_json::to_writer(&mut *buf, &shaped);
            buf.push(b'}');
            return;
        }
    }
    buf.extend_from_slice(b",\"_source\":");
    if let Some(obj_bytes) = fast_valid_json_obj(raw_doc) {
        buf.extend_from_slice(obj_bytes);
    } else {
        let v: Value = serde_json::from_slice(raw_doc).unwrap_or(Value::Null);
        let _ = serde_json::to_writer(&mut *buf, &v);
    }
    buf.push(b'}');
}

fn execute_grouped<'a>(
    shared: &Shared,
    items: &[(&'a str, &'a str, Option<&SourceFilter>)],
) -> Reply {
    let n = items.len();
    let mut alias_map: HashMap<&'a str, usize> = HashMap::with_capacity(4);
    let mut target_idx_map: HashMap<String, usize> = HashMap::with_capacity(4);
    let mut targets: Vec<String> = Vec::with_capacity(4);
    let mut groups: Vec<Vec<usize>> = Vec::with_capacity(4);
    let mut slot_target: Vec<usize> = Vec::with_capacity(n);

    for (i, (req_idx, _, _)) in items.iter().enumerate() {
        let tid = if let Some(&id) = alias_map.get(req_idx) {
            id
        } else {
            let resolved = aliases::resolve_one(shared, req_idx);
            let id = if let Some(&existing) = target_idx_map.get(&resolved) {
                existing
            } else {
                let nid = targets.len();
                target_idx_map.insert(resolved.clone(), nid);
                targets.push(resolved);
                groups.push(Vec::new());
                nid
            };
            alias_map.insert(req_idx, id);
            id
        };
        groups[tid].push(i);
        slot_target.push(tid);
    }

    let mut slots: Vec<MgetSlot> = (0..n).map(|_| MgetSlot::NotFound).collect();
    let mut key_arena: Vec<u8> = Vec::with_capacity(n * 32);
    let mut misses: Vec<(usize, usize, usize)> = Vec::new();

    for (tid, indices) in groups.into_iter().enumerate() {
        let target = &targets[tid];
        let ikey = target.as_bytes();
        let prefix = legacy_guard::key_prefix_for(shared, ikey);
        match index_state(&shared.store, &prefix, ikey) {
            IndexState::Missing => continue,
            IndexState::WrongType => {
                let reason = format!("key [{target}] exists as a non-index type");
                for idx in indices {
                    slots[idx] = MgetSlot::Err(EsErr::new(400, "invalid_index_name_exception", reason.clone()));
                }
                continue;
            }
            IndexState::Present(_) => {}
        }
        let cache = hot_cache::try_get_cached_index(&shared.store, &prefix, ikey);
        for idx in indices {
            let docid = items[idx].1.as_bytes();
            if let Some(c) = cache.as_deref() {
                if let Some(known) = hot_cache::peek_doc_known(c, docid) {
                    if let Some(rec) = known {
                        slots[idx] = MgetSlot::Cached(rec);
                    }
                    continue;
                }
            }
            let start = key_arena.len();
            let k = doc_key(&prefix, ikey, docid);
            key_arena.extend_from_slice(&k);
            misses.push((idx, start, key_arena.len()));
        }
    }

    if !misses.is_empty() {
        misses.sort_by(|a, b| key_arena[a.1..a.2].cmp(&key_arena[b.1..b.2]));
        let refs: Vec<&[u8]> = misses.iter().map(|&(_, s, e)| &key_arena[s..e]).collect();
        match store::multi_get_physical_slices(&shared.store, &refs) {
            Ok(vals) => {
                for ((idx, _, _), v_opt) in misses.into_iter().zip(vals) {
                    if let Some(raw) = v_opt {
                        slots[idx] = MgetSlot::Raw(raw);
                    }
                }
            }
            Err(e) => {
                for (idx, _, _) in misses {
                    slots[idx] = MgetSlot::Err(EsErr::from(e.clone()));
                }
            }
        }
    }

    let mut buf = Vec::with_capacity(32 + n * 160);
    buf.extend_from_slice(b"{\"docs\":[");
    for (i, ((_, id, sf), slot)) in items.iter().zip(slots).enumerate() {
        if i > 0 {
            buf.push(b',');
        }
        buf.extend_from_slice(b"{\"_index\":");
        push_json_str(&mut buf, &targets[slot_target[i]]);
        buf.extend_from_slice(b",\"_id\":");
        push_json_str(&mut buf, id);
        match slot {
            MgetSlot::NotFound => buf.extend_from_slice(b",\"found\":false}"),
            MgetSlot::Err(e) => {
                buf.extend_from_slice(b",\"error\":{\"type\":");
                push_json_str(&mut buf, &e.es_type);
                buf.extend_from_slice(b",\"reason\":");
                push_json_str(&mut buf, &e.reason);
                buf.extend_from_slice(b"}}");
            }
            MgetSlot::Cached(rec) => emit_found_doc(&mut buf, &rec.doc, *sf),
            MgetSlot::Raw(raw) => match decode_doc_source_slice(&raw) {
                Some(doc_bytes) => emit_found_doc(&mut buf, doc_bytes, *sf),
                None => buf.extend_from_slice(
                    b",\"error\":{\"type\":\"internal_server_error\",\"reason\":\"storage error: corrupt doc record\"}}",
                ),
            },
        }
    }
    buf.extend_from_slice(b"]}");
    Reply { status: 200, content_type: "application/json", body: buf }
}

/// `POST /_mget` and `POST /{index}/_mget`.
pub fn mget_endpoint(shared: &Shared, default_index: Option<&str>, body: &[u8]) -> Reply {
    if let Some(fast_res) = try_parse_fast(default_index, body) {
        let pairs = match fast_res {
            Ok(p) => p,
            Err(rep) => return rep,
        };
        let items: Vec<(&str, &str, Option<&SourceFilter>)> =
            pairs.into_iter().map(|(idx, id)| (idx, id, None)).collect();
        return execute_grouped(shared, &items);
    }
    let reqs = match parse_requests_full(default_index, body) {
        Ok(r) => r,
        Err(rep) => return rep,
    };
    let items: Vec<(&str, &str, Option<&SourceFilter>)> = reqs
        .iter()
        .map(|r| (r.index.as_str(), r.id.as_str(), Some(&r.source_filter)))
        .collect();
    execute_grouped(shared, &items)
}
