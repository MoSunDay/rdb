//! Elasticsearch NDJSON `/_msearch` & `/{index}/_msearch` zero-clone batch search (`21-3`).
//!
//! Parses `(header_json, body_json)` NDJSON pairs, resolves aliases & cluster slot checks
//! per item, caches the resolved `(index, prefix, IndexMeta)` across consecutive items
//! targeting the same index, and streams every sub-response directly into one pre-sized
//! `Vec<u8>` buffer with zero intermediate `serde_json::Value` cloning or OS thread churn.

use std::time::Instant;

use serde_json::Value;

use crate::cluster_port::legacy_guard;
use crate::search::index_codec::IndexMeta;
use crate::state::Shared;

use super::aliases;
use super::dsl;
use super::exec;
use super::reply::{self, Reply};
use super::write;

const MAX_MSEARCH_ITEMS: usize = 1024;
const MAX_INDEX_LEN: usize = 255;

struct ParsedItem<'a> {
    index: Option<String>,
    body: &'a [u8],
    header_err: Option<(u16, &'static str, String)>,
}

struct ResolvedCache {
    raw_idx: String,
    resolved: String,
    prefix: Vec<u8>,
    meta: IndexMeta,
}

fn parse_ndjson_pairs<'a>(
    body: &'a [u8],
    default_index: Option<&str>,
) -> Result<Vec<ParsedItem<'a>>, Reply> {
    let lines: Vec<&'a [u8]> = body
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.iter().all(|b| b.is_ascii_whitespace()))
        .collect();
    if lines.is_empty() {
        return Err(reply::error(
            400,
            "action_request_validation_exception",
            "Validation Failed: 1: no requests added;",
        ));
    }
    if !lines.len().is_multiple_of(2) {
        return Err(reply::error(
            400,
            "illegal_argument_exception",
            "The msearch request must be terminated by a newline and contain pairs of lines",
        ));
    }
    let count = lines.len() / 2;
    if count > MAX_MSEARCH_ITEMS {
        return Err(reply::error(
            400,
            "illegal_argument_exception",
            &format!("msearch batch size {count} exceeds limit {MAX_MSEARCH_ITEMS}"),
        ));
    }
    let mut items = Vec::with_capacity(count);
    for pair in lines.as_chunks::<2>().0 {
        let hdr_bytes = pair[0];
        let q_bytes = pair[1];
        // Fast path for the common `{}` header avoiding full JSON DOM allocation.
        let trimmed = hdr_bytes.trim_ascii();
        if trimmed == b"{}" {
            items.push(ParsedItem {
                index: default_index.map(ToString::to_string),
                body: q_bytes,
                header_err: None,
            });
            continue;
        }
        let hdr_val: Value = match serde_json::from_slice(hdr_bytes) {
            Ok(v) => v,
            Err(_) => {
                items.push(ParsedItem {
                    index: None,
                    body: q_bytes,
                    header_err: Some((
                        400,
                        "x_content_parse_exception",
                        "malformed msearch header JSON".to_string(),
                    )),
                });
                continue;
            }
        };
        let hdr_idx = hdr_val
            .as_object()
            .and_then(|m| m.get("index"))
            .and_then(|v| match v {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Array(arr) => arr.first().and_then(|x| x.as_str()).map(ToString::to_string),
                _ => None,
            });
        items.push(ParsedItem {
            index: hdr_idx.or_else(|| default_index.map(ToString::to_string)),
            body: q_bytes,
            header_err: None,
        });
    }
    Ok(items)
}

fn write_item_error(out: &mut Vec<u8>, status: u16, es_type: &str, reason: &str) {
    out.extend_from_slice(b"{\"error\":{\"root_cause\":[{\"type\":");
    let _ = serde_json::to_writer(&mut *out, es_type);
    out.extend_from_slice(b",\"reason\":");
    let _ = serde_json::to_writer(&mut *out, reason);
    out.extend_from_slice(b"}],\"type\":");
    let _ = serde_json::to_writer(&mut *out, es_type);
    out.extend_from_slice(b",\"reason\":");
    let _ = serde_json::to_writer(&mut *out, reason);
    out.extend_from_slice(b"},\"status\":");
    out.extend_from_slice(status.to_string().as_bytes());
    out.push(b'}');
}

fn execute_one_into(
    shared: &Shared,
    item: &ParsedItem<'_>,
    cache: &mut Option<ResolvedCache>,
    out: &mut Vec<u8>,
) {
    let t0 = Instant::now();
    if let Some((status, et, reason)) = &item.header_err {
        write_item_error(out, *status, et, reason);
        return;
    }
    let Some(raw_idx) = item.index.as_deref() else {
        write_item_error(
            out,
            400,
            "action_request_validation_exception",
            "index must be specified in URL or msearch header",
        );
        return;
    };
    if raw_idx.contains('/') || raw_idx.len() > MAX_INDEX_LEN {
        write_item_error(
            out,
            400,
            "invalid_index_name_exception",
            &format!("invalid index name [{raw_idx}]"),
        );
        return;
    }
    let cache_hit = cache.as_ref().is_some_and(|c| c.raw_idx == raw_idx);
    if !cache_hit {
        let resolved = aliases::resolve_one(shared, raw_idx);
        if let Err(e) = write::slot_check(shared, &resolved) {
            out.extend_from_slice(&e.reply().body);
            return;
        }
        let meta = match write::index_meta(shared, &resolved) {
            Ok(Some(m)) => m,
            Ok(None) => {
                write_item_error(
                    out,
                    404,
                    "index_not_found_exception",
                    &format!("no such index [{resolved}]"),
                );
                return;
            }
            Err(e) => {
                out.extend_from_slice(&e.reply().body);
                return;
            }
        };
        let prefix = legacy_guard::key_prefix_for(shared, resolved.as_bytes());
        *cache = Some(ResolvedCache {
            raw_idx: raw_idx.to_string(),
            resolved,
            prefix,
            meta,
        });
    }
    let Some(rc) = cache.as_ref() else { return; };
    let plan = match dsl::parse_search(item.body) {
        Ok(p) => p,
        Err(e) => {
            write_item_error(out, e.status, &e.es_type, &e.reason);
            return;
        }
    };
    match exec::execute(&shared.store, &rc.prefix, rc.resolved.as_bytes(), &rc.meta, &plan) {
        Ok(res) => reply::write_search_body_into(out, &rc.resolved, &res, t0.elapsed().as_millis(), Some(200)),
        Err(e) => write_item_error(
            out,
            500,
            "search_phase_execution_exception",
            &format!("phase[query]: {e}"),
        ),
    }
}

/// `POST|GET /_msearch` and `POST|GET /{index}/_msearch`.
pub fn msearch_endpoint(shared: &Shared, default_index: Option<&str>, body: &[u8]) -> Reply {
    let t0 = Instant::now();
    let items = match parse_ndjson_pairs(body, default_index) {
        Ok(v) => v,
        Err(rep) => return rep,
    };
    let mut buf = Vec::with_capacity(64 + items.len() * 512);
    buf.extend_from_slice(b"{\"took\":");
    let took_pos = buf.len();
    buf.extend_from_slice(b"0,\"responses\":[");
    let mut cache: Option<ResolvedCache> = None;
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            buf.push(b',');
        }
        execute_one_into(shared, it, &mut cache, &mut buf);
    }
    buf.extend_from_slice(b"]}");
    let took = t0.elapsed().as_millis();
    if took > 0 {
        let mut final_buf = Vec::with_capacity(buf.len() + 16);
        final_buf.extend_from_slice(&buf[..took_pos]);
        final_buf.extend_from_slice(took.to_string().as_bytes());
        final_buf.extend_from_slice(&buf[took_pos + 1..]);
        buf = final_buf;
    }
    Reply {
        status: 200,
        content_type: "application/json",
        body: buf,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::es::{http::Request, router};
    use crate::state::testutil;

    fn mk_req(method: &str, path: &[&str], body: &str) -> Request {
        Request {
            method: method.to_string(),
            raw_path: format!("/{}", path.join("/")),
            path: path.iter().map(|s| s.to_string()).collect(),
            query: String::new(),
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    #[tokio::test]
    async fn msearch_ndjson_batch_isolation_and_hybrid_rrf() {
        let sh = testutil::shared_with(crate::conf::Config::default());
        let mapping = r#"{"mappings":{"properties":{"body":{"type":"text"},"emb":{"type":"dense_vector","dims":4}}}}"#;
        let r = router::route(&sh, &mk_req("PUT", &["ms_idx"], mapping)).await;
        assert_eq!(r.status, 200);
        for (id, body, v) in [
            ("d1", "rust hnsw fast", "[1.0, 0.0, 0.0, 0.0]"),
            ("d2", "rust vector search", "[0.8, 0.2, 0.0, 0.0]"),
            ("d3", "python slow graph", "[0.0, 0.0, 1.0, 0.0]"),
        ] {
            let doc = format!(r#"{{"body":"{body}","emb":{v}}}"#);
            let wr = router::route(&sh, &mk_req("PUT", &["ms_idx", "_doc", id], &doc)).await;
            assert!(wr.status == 200 || wr.status == 201);
        }

        let ndjson = concat!(
            "{}\n{\"query\":{\"match\":{\"body\":\"rust\"}}}\n",
            "{\"index\":\"missing_idx\"}\n{\"query\":{\"match_all\":{}}}\n",
            "{\"index\":\"ms_idx\"}\n{\"query\":{\"match\":{\"body\":\"hnsw\"}}}\n",
            "{}\n{\"size\":2,\"query\":{\"match\":{\"body\":\"rust\"}},\"knn\":{\"field\":\"emb\",\"query_vector\":[1.0,0.0,0.0,0.0],\"k\":2,\"num_candidates\":4},\"rank\":{\"rrf\":{\"window_size\":10,\"rank_constant\":60}}}\n",
            "{}\n{\"query\":{\"match\":{\"body\":\"python\"}}}\n"
        );
        let resp = router::route(&sh, &mk_req("POST", &["ms_idx", "_msearch"], ndjson)).await;
        assert_eq!(resp.status, 200);
        let val: Value = serde_json::from_slice(&resp.body).expect("valid msearch json");
        let arr = val["responses"].as_array().expect("responses array");
        assert_eq!(arr.len(), 5);
        assert_eq!(arr[0]["status"], 200);
        assert_eq!(arr[0]["hits"]["total"]["value"], 2);
        assert_eq!(arr[1]["status"], 404);
        assert_eq!(arr[2]["hits"]["hits"][0]["_id"], "d1");
        assert_eq!(arr[3]["status"], 200);
        assert_eq!(arr[3]["hits"]["hits"][0]["_id"], "d1");
        assert_eq!(arr[4]["hits"]["hits"][0]["_id"], "d3");

        let bad = router::route(&sh, &mk_req("POST", &["_msearch"], "{}\n")).await;
        assert_eq!(bad.status, 400);
    }
}
