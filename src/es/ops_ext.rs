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
    const DBQ_PAGE_SIZE: usize = 512;
    const DBQ_MAX_BATCHES: usize = 2_000;
    let mut plan = match dsl::parse_search(body) {
        Ok(p) => p,
        Err(e) => return reply::error(e.status, &e.es_type, &e.reason),
    };
    plan.from = 0;
    plan.size = DBQ_PAGE_SIZE;
    let prefix = legacy_guard::key_prefix_for(shared, target.as_bytes());
    let mut total = 0usize;
    let mut deleted = 0usize;
    let mut batches = 0usize;
    let mut failures = Vec::new();

    for _ in 0..DBQ_MAX_BATCHES {
        let cur_meta = match write::index_meta(shared, &target) {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => return e.reply(),
        };
        let res = match exec::execute(&shared.store, &prefix, target.as_bytes(), &cur_meta, &plan) {
            Ok(r) => r,
            Err(e) => {
                return reply::error(
                    500,
                    "search_phase_execution_exception",
                    &format!("phase[query]: {e}"),
                )
            }
        };
        if res.hits.is_empty() {
            break;
        }
        batches += 1;
        total += res.hits.len();
        let ops: Vec<(super::bulk::BulkOp, Option<Vec<u8>>)> = res
            .hits
            .iter()
            .map(|h| {
                (
                    super::bulk::BulkOp {
                        action: "delete".to_string(),
                        index: target.clone(),
                        id: String::from_utf8_lossy(&h.docid).into_owned(),
                    },
                    None,
                )
            })
            .collect();
        let page_deleted = if let Some((items, _)) =
            super::bulk_batch::exec_chunk(shared, &target, &ops).await
        {
            let mut ok_n = 0usize;
            for item in items {
                if item.action == "delete" {
                    if item.result == Some("deleted") {
                        ok_n += 1;
                    } else if let (Some(et), Some(er)) = (item.err_type, item.err_reason) {
                        failures.push(json!({
                            "id": item.id,
                            "cause": {"type": et, "reason": er},
                        }));
                    }
                }
            }
            ok_n
        } else {
            let mut ok_n = 0usize;
            for (op, _) in &ops {
                match write::del_doc(shared, &target, &op.id).await {
                    Ok(Some(())) => ok_n += 1,
                    Ok(None) => {}
                    Err(e) => failures.push(
                        json!({"id": op.id, "cause": {"type": e.es_type, "reason": e.reason}}),
                    ),
                }
            }
            ok_n
        };
        deleted += page_deleted;
        if page_deleted == 0 {
            break;
        }
    }
    let _ = meta;
    reply::json(
        200,
        json!({
            "took": took_start.elapsed().as_millis(),
            "timed_out": false,
            "total": total,
            "deleted": deleted,
            "batches": batches,
            "failures": failures,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::es::{bulk, dsl, exec};
    use crate::search::hot_cache;
    use crate::state::testutil;

    #[tokio::test]
    async fn delete_by_query_paginates_across_batches_and_bulk_same_doc_patch_matches_cold() {
        let mut conf = testutil::test_config();
        conf.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
        let sh = testutil::shared_with(conf);
        let idx = "es_r3_16_3";
        let mapping_body = br#"{"mappings":{"properties":{"cat":{"type":"keyword"},"title":{"type":"text"},"price":{"type":"float"}}}}"#;
        assert!(write::create_index(&sh, idx, mapping_body).await.is_ok());

        // 1. Seed 600 docs (> 512 single-page DBQ_PAGE_SIZE) via _bulk.
        let mut ndjson = String::new();
        for i in 0..600usize {
            let cat = if i % 2 == 0 { "even" } else { "odd" };
            let act = json!({"index": {"_id": format!("d{i}")}});
            let doc = json!({
                "cat": cat,
                "title": format!("rust engine doc {i}"),
                "price": (i % 50) as f64 + 1.0,
            });
            ndjson.push_str(&act.to_string());
            ndjson.push('\n');
            ndjson.push_str(&doc.to_string());
            ndjson.push('\n');
        }
        let rep = bulk::run_bulk(&sh, idx, ndjson.as_bytes()).await;
        assert_eq!(rep.status, 200);

        // Warm hot_cache + DocSlotTable with an aggs+highlight search.
        let prefix = legacy_guard::key_prefix_for(&sh, idx.as_bytes());
        let q_json = br#"{"query":{"match":{"title":"rust"}},"size":5,"aggs":{"cats":{"terms":{"field":"cat","size":10}},"avg_p":{"avg":{"field":"price"}}},"highlight":{"fields":{"title":{}}}}"#;
        let plan = dsl::parse_search(q_json).unwrap();
        let meta = write::index_meta(&sh, idx).ok().flatten().unwrap();
        let warm0 = exec::execute(&sh.store, &prefix, idx.as_bytes(), &meta, &plan).unwrap();
        assert_eq!(warm0.total, 600);

        // 2. Same-batch repeated overwrite + create-then-delete + update-then-delete in ONE _bulk!
        let mixed_bulk = r#"{"index":{"_id":"d0"}}
{"cat":"special","title":"rust alpha alpha","price":100.0}
{"index":{"_id":"d0"}}
{"cat":"special","title":"rust beta","price":200.0}
{"index":{"_id":"temp_new"}}
{"cat":"temp","title":"rust ephemeral","price":999.0}
{"delete":{"_id":"temp_new"}}
{"delete":{"_id":"d1"}}
"#;
        let rep2 = bulk::run_bulk(&sh, idx, mixed_bulk.as_bytes()).await;
        assert_eq!(rep2.status, 200);

        let meta2 = write::index_meta(&sh, idx).ok().flatten().unwrap();
        let warm1 = exec::execute(&sh.store, &prefix, idx.as_bytes(), &meta2, &plan).unwrap();
        hot_cache::clear_all();
        let cold1 = exec::execute(&sh.store, &prefix, idx.as_bytes(), &meta2, &plan).unwrap();
        assert_eq!(warm1.total, cold1.total);
        assert_eq!(warm1.total, 599);
        assert_eq!(
            warm1.aggregations, cold1.aggregations,
            "warm patched aggs must equal cold rebuild"
        );

        // 3. _delete_by_query matching all 599 docs must paginate across 2 atomic batches!
        let dbq = delete_by_query(&sh, idx, br#"{"query":{"match_all":{}}}"#, Instant::now()).await;
        assert_eq!(dbq.status, 200);
        let v: Value = serde_json::from_slice(&dbq.body).unwrap();
        assert_eq!(v["deleted"].as_u64(), Some(599));
        assert_eq!(v["total"].as_u64(), Some(599));
        assert_eq!(v["batches"].as_u64(), Some(2));
        assert_eq!(v["failures"].as_array().unwrap().len(), 0);

        // Verify 0 docs remain in BOTH warm cache and cold reload!
        let meta3 = write::index_meta(&sh, idx).ok().flatten().unwrap();
        let warm_empty = exec::execute(&sh.store, &prefix, idx.as_bytes(), &meta3, &plan).unwrap();
        assert_eq!(warm_empty.total, 0);
        hot_cache::clear_all();
        let cold_empty = exec::execute(&sh.store, &prefix, idx.as_bytes(), &meta3, &plan).unwrap();
        assert_eq!(cold_empty.total, 0);
    }

    #[tokio::test]
    async fn bulk_500_docs_keeps_hot_cache_warm_and_wand_matches_full_scan() {
        let sh = crate::state::testutil::shared_with(crate::conf::Config::default());
        let mapping = br#"{"mappings":{"properties":{"title":{"type":"text"},"cat":{"type":"keyword"},"score":{"type":"double"}}}}"#;
        assert!(crate::es::write::create_index(&sh, "b500", mapping).await.is_ok());
        // Warm cache first via initial 20 docs + aggs query.
        let mut init_nd = String::new();
        let vocab = ["orkv", "storage", "vector", "simd", "wand", "cache", "distributed", "raft"];
        for i in 0..20usize {
            init_nd.push_str(&format!("{{\"index\":{{\"_id\":\"d{i:04}\"}}}}\n"));
            let w1 = vocab[i % vocab.len()];
            let w2 = vocab[(i * 3 + 1) % vocab.len()];
            init_nd.push_str(&format!(
                "{{\"title\":\"{w1} {w2} doc{i}\",\"cat\":\"c{}\",\"score\":{}}}\n",
                i % 4,
                i as f64 + 1.0
            ));
        }
        let r0 = crate::es::bulk::run_bulk(&sh, "b500", init_nd.as_bytes()).await;
        assert_eq!(r0.status, 200);
        let prefix = crate::es::write::slot_check(&sh, "b500").ok().expect("slot");
        let meta = match crate::search::ft_cmd::index_state(&sh.store, &prefix, b"b500") {
            crate::search::ft_cmd::IndexState::Present(m) => m,
            _ => panic!("index missing"),
        };
        let aggs_plan = crate::es::dsl::parse_search(
            br#"{"query":{"match":{"title":"orkv"}},"aggs":{"by_cat":{"terms":{"field":"cat","size":5}},"avg_s":{"avg":{"field":"score"}}},"size":5}"#,
        )
        .unwrap();
        let res0 = crate::es::exec::execute(&sh.store, &prefix, b"b500", &meta, &aggs_plan).unwrap();
        assert!(res0.total > 0);
        let cache_before = hot_cache::try_get_cached_index(&sh.store, &prefix, b"b500").unwrap();

        // Bulk-insert 500 more docs in one request: must patch in-place (same Arc<IndexHotCache>, zero eviction).
        let mut nd = String::new();
        for i in 20..520usize {
            nd.push_str(&format!("{{\"index\":{{\"_id\":\"d{i:04}\"}}}}\n"));
            let w1 = vocab[i % vocab.len()];
            let w2 = vocab[(i * 5 + 2) % vocab.len()];
            let w3 = vocab[(i * 7 + 3) % vocab.len()];
            let boost = if i % 97 == 0 { " orkv orkv storage vector" } else { "" };
            nd.push_str(&format!(
                "{{\"title\":\"{w1} {w2} {w3}{boost}\",\"cat\":\"c{}\",\"score\":{}}}\n",
                i % 4,
                i as f64 + 1.0
            ));
        }
        let r1 = crate::es::bulk::run_bulk(&sh, "b500", nd.as_bytes()).await;
        assert_eq!(r1.status, 200);
        let cache_after = hot_cache::try_get_cached_index(&sh.store, &prefix, b"b500").unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&cache_before, &cache_after),
            "500-doc _bulk must incrementally patch hot_cache without evicting"
        );

        let meta2 = match crate::search::ft_cmd::index_state(&sh.store, &prefix, b"b500") {
            crate::search::ft_cmd::IndexState::Present(m) => m,
            _ => panic!("index missing"),
        };
        assert_eq!(meta2.num_docs, 520);

        // Verify WAND Top-10 matches exhaustive full-scan Top-10 for multi-term match and bool should.
        for body in [
            &br#"{"query":{"match":{"title":"orkv storage vector simd"}},"size":10}"#[..],
            &br#"{"query":{"bool":{"should":[{"match":{"title":"orkv"}},{"match":{"title":"storage"}},{"term":{"title":"vector"}}]}},"size":10}"#[..],
        ] {
            let plan = crate::es::dsl::parse_search(body).unwrap();
            let wand_res = crate::es::exec::execute(&sh.store, &prefix, b"b500", &meta2, &plan).unwrap();
            // Compare against full eval() sorted by (-score, docid)
            let mut full_plan = plan;
            full_plan.size = 520;
            let full_res = crate::es::exec::execute(&sh.store, &prefix, b"b500", &meta2, &full_plan).unwrap();
            assert_eq!(wand_res.hits.len(), 10);
            for (rank, (wh, fh)) in wand_res.hits.iter().zip(full_res.hits.iter()).enumerate() {
                assert_eq!(wh.docid, fh.docid, "rank {rank} docid mismatch");
                assert!(
                    (wh.score.unwrap() - fh.score.unwrap()).abs() < 1e-11,
                    "rank {rank} score mismatch"
                );
            }
        }
        hot_cache::clear_all();
    }
}
