//! Extended ES document endpoints (04-2): `_update` (partial merge +
//! `doc_as_upsert` / `upsert`), `_mget`, and `_delete_by_query`.

use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::cluster_port::legacy_guard;
use crate::state::Shared;

use super::aliases;
use super::dsl;
use super::exec;
use super::reply::{self, Reply};
use super::write::{self, EsErr};

/// Deep-merge `patch` into `target` following ES `_update` partial-doc rules.
pub fn deep_merge_json(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(tmap), Value::Object(pmap)) => {
            for (k, v) in pmap {
                match tmap.get_mut(k) {
                    Some(existing) => deep_merge_json(existing, v),
                    None => {
                        tmap.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (slot, v) => *slot = v.clone(),
    }
}

/// Partial document update used by `POST /{idx}/_update/{id}` and `_bulk`
/// `update`. Returns `Ok(true)` if upserted (201), `Ok(false)` if updated (200).
pub async fn update_doc(
    shared: &Shared,
    index: &str,
    docid: &str,
    body: &[u8],
) -> Result<bool, EsErr> {
    let target = aliases::resolve_one(shared, index);
    let val: Value = serde_json::from_slice(body)
        .map_err(|_| EsErr::new(400, "x_content_parse_exception", "malformed update JSON"))?;
    let Some(obj) = val.as_object() else {
        return Err(EsErr::new(
            400,
            "x_content_parse_exception",
            "update body must be a JSON object",
        ));
    };
    let doc_patch = obj.get("doc");
    let doc_as_upsert = obj
        .get("doc_as_upsert")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let upsert = obj.get("upsert");
    if doc_patch.is_none() && upsert.is_none() {
        return Err(EsErr::new(
            400,
            "action_request_validation_exception",
            "update requires [doc] or [upsert]",
        ));
    }
    if let Some(dp) = doc_patch {
        if !dp.is_object() {
            return Err(EsErr::new(
                400,
                "action_request_validation_exception",
                "[doc] must be a JSON object",
            ));
        }
    }

    let _ = write::slot_check(shared, &target)?;
    if write::index_meta(shared, &target)?.is_none() {
        return Err(EsErr::index_not_found(&target));
    }

    match write::get_doc(shared, &target, docid)? {
        Some((_, rec)) => {
            let mut cur: Value =
                serde_json::from_slice(&rec.doc).unwrap_or_else(|_| Value::Object(Map::new()));
            if let Some(dp) = doc_patch {
                deep_merge_json(&mut cur, dp);
            }
            let merged = serde_json::to_vec(&cur)
                .map_err(|e| EsErr::new(500, "internal_server_error", e.to_string()))?;
            let _ = write::put_doc(shared, &target, docid, &merged, false).await?;
            Ok(false)
        }
        None => {
            let seed = if doc_as_upsert { doc_patch } else { upsert };
            let Some(seed_val) = seed else {
                return Err(EsErr::new(
                    404,
                    "document_missing_exception",
                    format!("[{docid}]: document missing"),
                ));
            };
            let raw = serde_json::to_vec(seed_val)
                .map_err(|e| EsErr::new(500, "internal_server_error", e.to_string()))?;
            let _ = write::put_doc(shared, &target, docid, &raw, false).await?;
            Ok(true)
        }
    }
}

/// `POST /_mget` and `POST /{index}/_mget`.
pub fn mget_endpoint(shared: &Shared, default_index: Option<&str>, body: &[u8]) -> Reply {
    let val: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return reply::error(400, "x_content_parse_exception", "malformed JSON body"),
    };
    let mut requests: Vec<(String, String)> = Vec::new();
    if let Some(docs) = val.get("docs").and_then(Value::as_array) {
        for item in docs {
            let Some(o) = item.as_object() else {
                return reply::error(400, "parsing_exception", "[docs] entry must be an object");
            };
            let idx = o
                .get("_index")
                .and_then(Value::as_str)
                .or(default_index)
                .unwrap_or("");
            let Some(id) = o.get("_id").and_then(Value::as_str) else {
                return reply::error(400, "action_request_validation_exception", "missing [_id]");
            };
            if idx.is_empty() {
                return reply::error(
                    400,
                    "action_request_validation_exception",
                    "missing [_index]",
                );
            }
            requests.push((idx.to_string(), id.to_string()));
        }
    } else if let Some(ids) = val.get("ids").and_then(Value::as_array) {
        let Some(idx) = default_index else {
            return reply::error(
                400,
                "action_request_validation_exception",
                "[_mget] with [ids] requires an index in the URL",
            );
        };
        for id in ids {
            let Some(s) = id.as_str() else {
                return reply::error(400, "parsing_exception", "[ids] entries must be strings");
            };
            requests.push((idx.to_string(), s.to_string()));
        }
    } else {
        return reply::error(
            400,
            "action_request_validation_exception",
            "[_mget] requires [docs] or [ids]",
        );
    }

    let mut out = Vec::with_capacity(requests.len());
    for (req_idx, id) in requests {
        let target = aliases::resolve_one(shared, &req_idx);
        match write::get_doc(shared, &target, &id) {
            Ok(Some((_, rec))) => {
                let src: Value = serde_json::from_slice(&rec.doc).unwrap_or(Value::Null);
                out.push(json!({
                    "_index": target,
                    "_id": id,
                    "_version": 1,
                    "found": true,
                    "_source": src,
                }));
            }
            Ok(None) => out.push(json!({"_index": target, "_id": id, "found": false})),
            Err(e) => out.push(json!({
                "_index": target,
                "_id": id,
                "error": {"type": e.es_type, "reason": e.reason},
            })),
        }
    }
    reply::json(200, json!({"docs": out}))
}

/// `POST /{index}/_delete_by_query`.
pub async fn delete_by_query(
    shared: &Shared,
    index: &str,
    body: &[u8],
    took_start: Instant,
) -> Reply {
    let target = aliases::resolve_one(shared, index);
    let meta = match write::index_meta(shared, &target) {
        Ok(Some(m)) => m,
        Ok(None) => {
            return reply::error(
                404,
                "index_not_found_exception",
                &format!("no such index [{target}]"),
            )
        }
        Err(e) => return e.reply(),
    };
    let mut plan = match dsl::parse_search(body) {
        Ok(p) => p,
        Err(e) => return reply::error(e.status, &e.es_type, &e.reason),
    };
    plan.from = 0;
    plan.size = 10_000;
    let prefix = legacy_guard::key_prefix_for(shared, target.as_bytes());
    let res = match exec::execute(&shared.store, &prefix, target.as_bytes(), &meta, &plan) {
        Ok(r) => r,
        Err(e) => {
            return reply::error(
                500,
                "search_phase_execution_exception",
                &format!("phase[query]: {e}"),
            )
        }
    };
    let mut deleted = 0usize;
    let mut failures = Vec::new();
    for h in &res.hits {
        let id = String::from_utf8_lossy(&h.docid).into_owned();
        match write::del_doc(shared, &target, &id).await {
            Ok(Some(())) => deleted += 1,
            Ok(None) => {}
            Err(e) => {
                failures.push(json!({"id": id, "cause": {"type": e.es_type, "reason": e.reason}}))
            }
        }
    }
    reply::json(
        200,
        json!({
            "took": took_start.elapsed().as_millis(),
            "timed_out": false,
            "total": res.hits.len(),
            "deleted": deleted,
            "batches": 1,
            "failures": failures,
        }),
    )
}
