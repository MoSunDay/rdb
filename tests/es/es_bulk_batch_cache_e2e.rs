//! Elasticsearch `_bulk` single-batch atomic commit & strongly-consistent
//! search hot-cache e2e verification (`13-4`).

use serde_json::{json, Value};

use crate::es_common::{http, json_body, spawn_es_ready};

fn ids_of(v: &Value) -> Vec<String> {
    v["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn es_bulk_single_batch_and_hot_cache_strong_consistency() {
    let (_node, addr) = spawn_es_ready("es_bulk_cache_13_4").await;

    // 1. Create index with text + keyword + double + 8-dim dense_vector
    let mapping = json!({
        "mappings": {
            "properties": {
                "title": {"type": "text"},
                "cat": {"type": "keyword"},
                "score": {"type": "double"},
                "vec": {"type": "dense_vector", "dims": 8}
            }
        }
    })
    .to_string();
    let (st, body) = http(&addr, "PUT", "/idx_batch", Some(&mapping)).await;
    assert_eq!(st, 200, "create index: {body}");

    // 2. Bulk 200 docs + intra-bulk overwrite of d0 + delete d2 + delete missing
    let mut ndjson = String::new();
    for i in 0..200 {
        let ang = (i as f64) * 0.05;
        let vec: Vec<f64> = (0..8).map(|k| (ang + (k as f64) * 0.3).cos()).collect();
        ndjson.push_str(&format!(
            "{{\"index\":{{\"_index\":\"idx_batch\",\"_id\":\"d{i}\"}}}}\n"
        ));
        ndjson.push_str(&format!(
            "{{\"title\":\"orkv storage engine doc {i}\",\"cat\":\"c{}\",\"score\":{},\"vec\":{}}}\n",
            i % 5,
            (i % 50) + 1,
            serde_json::to_string(&vec).unwrap()
        ));
    }
    ndjson.push_str("{\"index\":{\"_index\":\"idx_batch\",\"_id\":\"d0\"}}\n");
    ndjson.push_str(
        "{\"title\":\"phoenix updated engine\",\"cat\":\"c9\",\"score\":999.0,\"vec\":[1,0,0,0,0,0,0,0]}\n",
    );
    ndjson.push_str("{\"delete\":{\"_index\":\"idx_batch\",\"_id\":\"d2\"}}\n");
    ndjson.push_str("{\"delete\":{\"_index\":\"idx_batch\",\"_id\":\"d9999\"}}\n");

    let (st, body) = http(&addr, "POST", "/_bulk", Some(&ndjson)).await;
    assert_eq!(st, 200, "bulk failed: {body}");
    let br = json_body(&body);
    assert_eq!(br["errors"], json!(false), "unexpected bulk errors: {br}");
    let items = br["items"].as_array().expect("items");
    assert_eq!(items.len(), 203);
    assert_eq!(items[200]["index"]["result"], json!("updated"));
    assert_eq!(items[201]["delete"]["result"], json!("deleted"));
    assert_eq!(items[202]["delete"]["result"], json!("not_found"));

    // 3. Separate bulk with `create` on existing d1 -> 409 conflict (errors: true)
    let conflict_nd = "{\"create\":{\"_index\":\"idx_batch\",\"_id\":\"d1\"}}\n{\"title\":\"dup\"}\n\
         {\"create\":{\"_index\":\"idx_batch\",\"_id\":\"d_new\"}}\n{\"title\":\"fresh alpha\"}\n";
    let (st, body) = http(&addr, "POST", "/_bulk", Some(conflict_nd)).await;
    assert_eq!(st, 200);
    let cr = json_body(&body);
    assert_eq!(cr["errors"], json!(true));
    assert_eq!(cr["items"][0]["create"]["status"], json!(409));
    assert_eq!(cr["items"][1]["create"]["status"], json!(201));

    // 4. Warm up hot cache with BM25 and KNN
    let bm25_q = json!({"query": {"match": {"title": "phoenix"}}, "size": 10}).to_string();
    let (st, body) = http(&addr, "POST", "/idx_batch/_search", Some(&bm25_q)).await;
    assert_eq!(st, 200);
    assert_eq!(ids_of(&json_body(&body)), vec!["d0".to_string()]);

    let knn_q = json!({
        "knn": {"field": "vec", "query_vector": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], "k": 5, "num_candidates": 20},
        "size": 5
    })
    .to_string();
    let (st, body) = http(&addr, "POST", "/idx_batch/_search", Some(&knn_q)).await;
    assert_eq!(st, 200);
    assert_eq!(ids_of(&json_body(&body))[0], "d0");

    // 5. Mutate d0 via single PUT -> hot cache must invalidate immediately (zero stale read!)
    let upd = json!({
        "title": "starlight replaced engine",
        "cat": "c8",
        "score": 42.0,
        "vec": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0]
    })
    .to_string();
    let (st, _) = http(&addr, "PUT", "/idx_batch/_doc/d0", Some(&upd)).await;
    assert_eq!(st, 200);

    // Old term "phoenix" must now return 0 hits (proves BM25 cache invalidation)
    let (st, body) = http(&addr, "POST", "/idx_batch/_search", Some(&bm25_q)).await;
    assert_eq!(st, 200);
    assert!(ids_of(&json_body(&body)).is_empty(), "stale BM25 cache hit!");

    // New term "starlight" must immediately hit d0
    let star_q = json!({"query": {"match": {"title": "starlight"}}, "size": 5}).to_string();
    let (st, body) = http(&addr, "POST", "/idx_batch/_search", Some(&star_q)).await;
    assert_eq!(st, 200);
    assert_eq!(ids_of(&json_body(&body)), vec!["d0".to_string()]);

    // KNN toward [0,0,0,0,0,0,0,1] must immediately return d0 first (proves vector cache invalidation)
    let knn2 = json!({
        "knn": {"field": "vec", "query_vector": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0], "k": 3, "num_candidates": 20},
        "size": 3
    })
    .to_string();
    let (st, body) = http(&addr, "POST", "/idx_batch/_search", Some(&knn2)).await;
    assert_eq!(st, 200);
    assert_eq!(ids_of(&json_body(&body))[0], "d0");

    // Delete d0 -> immediate visibility
    let (st, _) = http(&addr, "DELETE", "/idx_batch/_doc/d0", None).await;
    assert_eq!(st, 200);
    let (st, body) = http(&addr, "POST", "/idx_batch/_search", Some(&star_q)).await;
    assert_eq!(st, 200);
    assert!(ids_of(&json_body(&body)).is_empty(), "stale cache after delete!");
}


#[tokio::test]
async fn es_hot_cache_respects_passive_ttl_expiry() {
    let (node, addr) = spawn_es_ready("es_ttl_cache_14_1").await;
    let mapping = json!({"mappings": {"properties": {"title": {"type": "text"}}}}).to_string();
    let (st, body) = http(&addr, "PUT", "/idx_ttl", Some(&mapping)).await;
    assert_eq!(st, 200, "create: {body}");

    let nd = "{\"index\":{\"_index\":\"idx_ttl\",\"_id\":\"d0\"}}\n{\"title\":\"ephemeral orkv doc\"}\n\
              {\"index\":{\"_index\":\"idx_ttl\",\"_id\":\"d1\"}}\n{\"title\":\"ephemeral second\"}\n";
    let (st, body) = http(&addr, "POST", "/_bulk", Some(nd)).await;
    assert_eq!(st, 200, "bulk: {body}");

    // Warm up hot_cache
    let q = json!({"query": {"match": {"title": "ephemeral"}}, "size": 5}).to_string();
    let (st, body) = http(&addr, "POST", "/idx_ttl/_search", Some(&q)).await;
    assert_eq!(st, 200);
    assert_eq!(ids_of(&json_body(&body)).len(), 2);

    // Apply short TTL via RESP PEXPIRE and wait past expiry
    let rep = crate::common::cmd_one_shot(
        &node.resp,
        crate::common::TOKEN,
        &[b"PEXPIRE", b"idx_ttl", b"150"],
    )
    .await;
    assert_eq!(String::from_utf8_lossy(&rep).trim(), ":1");
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    // Must return 404 index_not_found_exception (zero stale hot_cache read)
    let (st, body) = http(&addr, "POST", "/idx_ttl/_search", Some(&q)).await;
    assert_eq!(st, 404, "expired index must not serve stale cache: {body}");
}
