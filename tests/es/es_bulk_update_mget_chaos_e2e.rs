//! Deep-water ES E2E & SIGKILL chaos suite (`34-1`):
//! 1. 200-op mixed `_bulk` (`index`/`create`/`update` deep-merge/`doc_as_upsert`/`upsert`/same-doc chain/`404` isolation) + hot-cache + `SIGKILL`;
//! 2. 500-doc cross-index & alias `_mget` with `_source` filters (`false`/includes/excludes), missing docs, invalid `_index`/`_id`, and `MAX_MGET_DOCS`;
//! 3. 256x32d `dense_vector` HNSW SQ8 `_bulk` `update` + `_delete_by_query` + Hybrid RRF recall across `SIGKILL` cold restart;
//! 4. 8-task concurrent `_bulk` `update` + `_msearch` contention verifying 0 errors, 0 deadlocks, and exact convergence.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;

struct StandaloneEs {
    child: Child,
    dir: PathBuf,
    port: u16,
}

impl StandaloneEs {
    fn es_addr(&self) -> String { format!("127.0.0.1:{}", self.port + 9) }
    fn token(&self) -> String {
        std::fs::read_to_string(self.dir.join("standalone_token")).unwrap_or_default().trim().to_string()
    }
    fn kill_now(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for StandaloneEs {
    fn drop(&mut self) { self.kill_now(); }
}

fn spawn_es_standalone(dir: &Path, port: u16) -> StandaloneEs {
    std::fs::create_dir_all(dir).expect("mkdir");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("stderr.log")).expect("stderr");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args(["standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft"])
        .arg("--dir").arg(dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RUST_LOG"] { cmd.env_remove(k); }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn");
    StandaloneEs { child, dir: dir.to_path_buf(), port }
}

async fn http_es(addr: &str, tok: &str, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let body = body.unwrap_or("");
    let auth = if tok.is_empty() { String::new() } else { format!("Authorization: Bearer {tok}\r\n") };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: e2e\r\n{auth}Content-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let Ok(mut sock) = TcpStream::connect(addr).await else { return (0, String::new()); };
    if sock.write_all(req.as_bytes()).await.is_err() { return (0, String::new()); }
    let mut buf = Vec::with_capacity(4096);
    if tokio::time::timeout(Duration::from_secs(20), sock.read_to_end(&mut buf)).await.map_or(true, |r| r.is_err()) {
        return (0, String::new());
    }
    let raw = String::from_utf8_lossy(&buf).into_owned();
    let status = raw.split(' ').nth(1).and_then(|t| t.parse().ok()).unwrap_or(0);
    (status, raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}

async fn wait_es_ready(s: &mut StandaloneEs) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    let addr = s.es_addr();
    loop {
        if let Ok(Some(st)) = s.child.try_wait() {
            let log = std::fs::read_to_string(s.dir.join("stderr.log")).unwrap_or_default();
            panic!("rdb standalone exited early ({st}): {log}");
        }
        let tok = s.token();
        if !tok.is_empty() && http_es(&addr, &tok, "GET", "/", None).await.0 == 200 {
            return tok;
        }
        assert!(Instant::now() < deadline, "ES port {addr} never became ready");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

fn j(s: &str) -> Value { serde_json::from_str(s).unwrap_or_else(|e| panic!("bad json: {e}: {s}")) }

fn fresh_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rdb-34-1-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[tokio::test]
async fn es_bulk_200_mixed_update_upsert_chain_and_sigkill_e2e() {
    let dir = fresh_dir("mixed-sigkill");
    let port = common::reserve_port_block(14);
    let mut node = spawn_es_standalone(&dir, port);
    let tok = wait_es_ready(&mut node).await;
    let addr = node.es_addr();

    let mp = json!({"mappings":{"properties":{"title":{"type":"text"},"tag":{"type":"keyword"},"score":{"type":"long"}}}}).to_string();
    assert_eq!(http_es(&addr, &tok, "PUT", "/mix_idx", Some(&mp)).await.0, 200);

    let mut seed = String::new();
    for i in 0..120usize {
        seed.push_str(&format!("{{\"index\":{{\"_id\":\"d{i}\"}}}}\n{{\"title\":\"seed doc {i}\",\"tag\":\"s{}\",\"score\":{i},\"meta\":{{\"keep\":\"ok\",\"v\":1}}}}\n", i % 4));
    }
    let (st, b) = http_es(&addr, &tok, "POST", "/mix_idx/_bulk", Some(&seed)).await;
    assert_eq!((st, j(&b)["errors"].as_bool()), (200, Some(false)));

    let mut nd = String::new();
    for i in 0..20 { nd.push_str(&format!("{{\"index\":{{\"_id\":\"n{i}\"}}}}\n{{\"title\":\"new {i}\",\"tag\":\"new\",\"score\":{i}}}\n")); }
    for i in 0..20 { nd.push_str(&format!("{{\"create\":{{\"_id\":\"c{i}\"}}}}\n{{\"title\":\"crt {i}\",\"tag\":\"crt\",\"score\":{i}}}\n")); }
    nd.push_str("{\"create\":{\"_id\":\"d0\"}}\n{\"title\":\"dup\",\"tag\":\"dup\",\"score\":999}\n");
    for i in 0..80 { nd.push_str(&format!("{{\"update\":{{\"_id\":\"d{i}\"}}}}\n{{\"doc\":{{\"score\":{},\"meta\":{{\"v\":2,\"added\":true}}}}}}\n", i + 1000)); }
    for i in 0..20 { nd.push_str(&format!("{{\"update\":{{\"_id\":\"u{i}\"}}}}\n{{\"doc\":{{\"title\":\"upserted {i}\",\"tag\":\"dau\",\"score\":{}}},\"doc_as_upsert\":true}}\n", 500 + i)); }
    for i in 0..20 { nd.push_str(&format!("{{\"update\":{{\"_id\":\"up{i}\"}}}}\n{{\"doc\":{{\"score\":1}},\"upsert\":{{\"title\":\"uobj {i}\",\"tag\":\"up\",\"score\":{}}}}}\n", 700 + i)); }
    for i in 80..108 { nd.push_str(&format!("{{\"update\":{{\"_id\":\"d{i}\"}}}}\n{{\"doc\":{{\"score\":{}}}}}\n", i + 2000)); }
    nd.push_str("{\"index\":{\"_id\":\"chain1\"}}\n{\"title\":\"init\",\"tag\":\"ch\",\"score\":1,\"meta\":{\"keep\":\"yes\"}}\n");
    nd.push_str("{\"update\":{\"_id\":\"chain1\"}}\n{\"doc\":{\"score\":11,\"meta\":{\"step\":1}}}\n");
    nd.push_str("{\"update\":{\"_id\":\"chain1\"}}\n{\"doc\":{\"title\":\"chained final token\",\"meta\":{\"step\":2}}}\n");
    nd.push_str("{\"index\":{\"_id\":\"chain_del\"}}\n{\"title\":\"ephemeral\",\"tag\":\"ch\",\"score\":1}\n");
    nd.push_str("{\"update\":{\"_id\":\"chain_del\"}}\n{\"doc\":{\"score\":2}}\n");
    nd.push_str("{\"delete\":{\"_id\":\"chain_del\"}}\n");
    for i in 0..5 { nd.push_str(&format!("{{\"update\":{{\"_id\":\"missing_{i}\"}}}}\n{{\"doc\":{{\"score\":1}}}}\n")); }

    let (st, resp_s) = http_es(&addr, &tok, "POST", "/mix_idx/_bulk", Some(&nd)).await;
    assert_eq!(st, 200, "{resp_s}");
    let resp = j(&resp_s);
    let items = resp["items"].as_array().expect("items");
    assert_eq!((items.len(), resp["errors"].as_bool()), (200, Some(true)));
    assert_eq!(items[40]["create"]["status"], 409);
    for it in &items[195..200] { assert_eq!(it["update"]["status"], 404); }

    let verify_state = |addr: String, tok: String| async move {
        let (s1, b1) = http_es(&addr, &tok, "GET", "/mix_idx/_doc/d42", None).await;
        assert_eq!(s1, 200);
        let d42 = j(&b1)["_source"].clone();
        assert_eq!((d42["score"].as_i64(), d42["meta"]["keep"].as_str(), d42["meta"]["v"].as_i64(), d42["meta"]["added"].as_bool()), (Some(1042), Some("ok"), Some(2), Some(true)));
        let (s2, b2) = http_es(&addr, &tok, "GET", "/mix_idx/_doc/chain1", None).await;
        assert_eq!(s2, 200);
        let ch = j(&b2)["_source"].clone();
        assert_eq!((ch["title"].as_str(), ch["score"].as_i64(), ch["meta"]["keep"].as_str(), ch["meta"]["step"].as_i64()), (Some("chained final token"), Some(11), Some("yes"), Some(2)));
        assert_eq!(http_es(&addr, &tok, "GET", "/mix_idx/_doc/chain_del", None).await.0, 404);
        assert_eq!(j(&http_es(&addr, &tok, "GET", "/mix_idx/_doc/u7", None).await.1)["_source"]["score"], 507);
        assert_eq!(j(&http_es(&addr, &tok, "GET", "/mix_idx/_doc/up9", None).await.1)["_source"]["score"], 709);
        let (_, sb) = http_es(&addr, &tok, "POST", "/mix_idx/_search", Some(r#"{"query":{"match":{"title":"chained final token"}}}"#)).await;
        assert_eq!(j(&sb)["hits"]["hits"][0]["_id"], "chain1");
        let (_, cb) = http_es(&addr, &tok, "POST", "/mix_idx/_count", Some("{}")).await;
        assert_eq!(j(&cb)["count"], 201);
    };
    verify_state(addr.clone(), tok.clone()).await;

    node.kill_now();
    let mut node2 = spawn_es_standalone(&dir, port);
    let tok2 = wait_es_ready(&mut node2).await;
    verify_state(node2.es_addr(), tok2).await;
    drop(node2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn es_mget_500_multi_index_alias_source_filter_and_bounds_e2e() {
    let dir = fresh_dir("mget-500");
    let port = common::reserve_port_block(14);
    let mut node = spawn_es_standalone(&dir, port);
    let tok = wait_es_ready(&mut node).await;
    let addr = node.es_addr();

    let mp = r#"{"mappings":{"properties":{"title":{"type":"text"},"score":{"type":"long"}}}}"#;
    for idx in ["mg1", "mg2", "mg3"] {
        assert_eq!(http_es(&addr, &tok, "PUT", &format!("/{idx}"), Some(mp)).await.0, 200);
        let mut nd = String::new();
        for i in 0..170usize {
            nd.push_str(&format!("{{\"index\":{{\"_id\":\"{idx}_{i}\"}}}}\n{{\"title\":\"{idx} title {i}\",\"secret\":\"top-{i}\",\"nested\":{{\"a\":{i},\"b\":\"hide\"}},\"score\":{i}}}\n"));
        }
        assert_eq!(http_es(&addr, &tok, "POST", &format!("/{idx}/_bulk"), Some(&nd)).await.0, 200);
    }
    let al = json!({"actions":[{"add":{"index":"mg1","alias":"al1"}},{"add":{"index":"mg2","alias":"al2"}}]}).to_string();
    assert_eq!(http_es(&addr, &tok, "POST", "/_aliases", Some(&al)).await.0, 200);

    let mut docs = Vec::with_capacity(500);
    for i in 0..160usize { docs.push(json!({"_index": "al1", "_id": format!("mg1_{i}"), "_source_excludes": ["secret"]})); }
    for i in 0..160usize { docs.push(json!({"_index": "al2", "_id": format!("mg2_{i}"), "_source_includes": ["title", "nested.a"]})); }
    for i in 0..160usize { docs.push(json!({"_index": "mg3", "_id": format!("mg3_{i}"), "_source": false})); }
    for i in 0..20usize { docs.push(json!({"_index": "mg3", "_id": format!("absent_{i}")})); }

    let (st, body) = http_es(&addr, &tok, "POST", "/_mget", Some(&json!({"docs": docs}).to_string())).await;
    assert_eq!(st, 200, "{body}");
    let out = j(&body);
    let arr = out["docs"].as_array().expect("docs");
    assert_eq!(arr.len(), 500);
    for (i, d) in arr[0..160].iter().enumerate() {
        assert_eq!((d["_index"].as_str(), d["found"].as_bool()), (Some("mg1"), Some(true)));
        assert!(d["_source"].get("secret").is_none() && d["_source"]["score"] == i);
    }
    for (i, d) in arr[160..320].iter().enumerate() {
        assert_eq!((d["_index"].as_str(), d["found"].as_bool()), (Some("mg2"), Some(true)));
        assert_eq!(d["_source"]["title"], format!("mg2 title {i}"));
        assert!(d["_source"].get("secret").is_none() && d["_source"].get("score").is_none());
    }
    for d in &arr[320..480] {
        assert_eq!((d["_index"].as_str(), d["found"].as_bool()), (Some("mg3"), Some(true)));
        assert!(d.get("_source").is_none(), "expected _source omitted: {d}");
    }
    for d in &arr[480..500] { assert_eq!(d["found"], false); }

    assert_eq!(http_es(&addr, &tok, "POST", "/_mget", Some(r#"{"docs":[{"_index":"_bad","_id":"1"}]}"#)).await.0, 400);
    assert_eq!(http_es(&addr, &tok, "POST", "/_mget", Some(r#"{"docs":[{"_index":"mg1","_id":"bad/id"}]}"#)).await.0, 400);
    let ids_10001: Vec<String> = (0..10_001).map(|i| format!("x{i}")).collect();
    let (st_cap, b_cap) = http_es(&addr, &tok, "POST", "/mg1/_mget", Some(&json!({"ids": ids_10001}).to_string())).await;
    assert_eq!(st_cap, 400, "expected 400 cap: {b_cap}");
    assert!(b_cap.contains("10000"), "{b_cap}");
    drop(node);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn es_bulk_update_vector_hnsw_hybrid_rrf_sigkill_recall_e2e() {
    let dir = fresh_dir("hnsw-sigkill");
    let port = common::reserve_port_block(14);
    let mut node = spawn_es_standalone(&dir, port);
    let tok = wait_es_ready(&mut node).await;
    let addr = node.es_addr();

    let mp = json!({"mappings":{"properties":{"title":{"type":"text"},"tag":{"type":"keyword"},"vec":{"type":"dense_vector","dims":32}}}}).to_string();
    assert_eq!(http_es(&addr, &tok, "PUT", "/vec_idx", Some(&mp)).await.0, 200);

    let q_vec: Vec<f32> = (0..32).map(|k| if k < 8 { 1.0 } else { 0.0 }).collect();
    let mut seed = String::new();
    for i in 0..256usize {
        let mut v = vec![0.0f32; 32];
        if i < 8 { for c in &mut v[8..16] { *c = 1.0; } } else { v[16 + (i % 16)] = 1.0; v[8 + (i % 8)] = 0.25; }
        let tag = if (200..220).contains(&i) { "drop" } else { "keep" };
        seed.push_str(&format!("{{\"index\":{{\"_id\":\"v{i}\"}}}}\n{{\"title\":\"baseline vector entry {i}\",\"tag\":\"{tag}\",\"vec\":{}}}\n", serde_json::to_string(&v).unwrap()));
    }
    assert_eq!(http_es(&addr, &tok, "POST", "/vec_idx/_bulk", Some(&seed)).await.0, 200);

    let mut upd = String::new();
    for i in 0..8usize {
        let mut v = q_vec.clone();
        v[16 + i] = 0.02 * (i as f32 + 1.0);
        upd.push_str(&format!("{{\"update\":{{\"_id\":\"v{i}\"}}}}\n{{\"doc\":{{\"title\":\"quantum beacon target {i}\",\"vec\":{}}}}}\n", serde_json::to_string(&v).unwrap()));
    }
    let (su, bu) = http_es(&addr, &tok, "POST", "/vec_idx/_bulk", Some(&upd)).await;
    assert_eq!((su, j(&bu)["errors"].as_bool()), (200, Some(false)));

    let (sd, bd) = http_es(&addr, &tok, "POST", "/vec_idx/_delete_by_query", Some(r#"{"query":{"term":{"tag":"drop"}}}"#)).await;
    assert_eq!((sd, j(&bd)["deleted"].as_u64()), (200, Some(20)));

    let hybrid_q = json!({"size": 8, "query": {"match": {"title": "quantum beacon"}}, "knn": {"field": "vec", "query_vector": q_vec, "k": 8, "num_candidates": 64}}).to_string();
    let assert_recall = |addr: String, tok: String, q: String| async move {
        let (st, body) = http_es(&addr, &tok, "POST", "/vec_idx/_search", Some(&q)).await;
        assert_eq!(st, 200, "{body}");
        let hits = j(&body)["hits"]["hits"].as_array().cloned().expect("hits");
        assert_eq!(hits.len(), 8, "{body}");
        let mut got: Vec<String> = hits.iter().map(|h| h["_id"].as_str().unwrap_or("").to_string()).collect();
        got.sort();
        let expected: Vec<String> = (0..8).map(|i| format!("v{i}")).collect();
        assert_eq!(got, expected, "hybrid RRF top-8 recall must hit all 8 updated vectors");
        assert_eq!(j(&http_es(&addr, &tok, "POST", "/vec_idx/_count", Some("{}")).await.1)["count"], 236);
    };
    assert_recall(addr.clone(), tok.clone(), hybrid_q.clone()).await;

    node.kill_now();
    let mut node2 = spawn_es_standalone(&dir, port);
    let tok2 = wait_es_ready(&mut node2).await;
    assert_recall(node2.es_addr(), tok2, hybrid_q).await;
    drop(node2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn es_concurrent_bulk_update_and_msearch_contention_e2e() {
    let dir = fresh_dir("conc-msearch");
    let port = common::reserve_port_block(14);
    let mut node = spawn_es_standalone(&dir, port);
    let tok = wait_es_ready(&mut node).await;
    let addr = node.es_addr();

    let mp = r#"{"mappings":{"properties":{"title":{"type":"text"},"shard":{"type":"keyword"},"score":{"type":"long"}}}}"#;
    assert_eq!(http_es(&addr, &tok, "PUT", "/conc_idx", Some(mp)).await.0, 200);
    let mut seed = String::new();
    for i in 0..160usize {
        seed.push_str(&format!("{{\"index\":{{\"_id\":\"k{i}\"}}}}\n{{\"title\":\"concurrent item {i}\",\"shard\":\"w{}\",\"score\":0,\"rev\":0}}\n", i / 40));
    }
    assert_eq!(http_es(&addr, &tok, "POST", "/conc_idx/_bulk", Some(&seed)).await.0, 200);

    let mut tasks = tokio::task::JoinSet::new();
    for w in 0..4usize {
        let (a, t) = (addr.clone(), tok.clone());
        tasks.spawn(async move {
            for r in 1..=10usize {
                let mut nd = String::new();
                for j in 0..40usize {
                    let id = w * 40 + j;
                    nd.push_str(&format!("{{\"update\":{{\"_id\":\"k{id}\"}}}}\n{{\"doc\":{{\"score\":{},\"rev\":{r}}}}}\n", id * 100 + r));
                }
                let (st, body) = http_es(&a, &t, "POST", "/conc_idx/_bulk", Some(&nd)).await;
                assert_eq!((st, serde_json::from_str::<Value>(&body).unwrap()["errors"].as_bool()), (200, Some(false)));
            }
        });
    }
    for rdr in 0..4usize {
        let (a, t) = (addr.clone(), tok.clone());
        tasks.spawn(async move {
            let ms = format!(
                "{{\"index\":\"conc_idx\"}}\n{{\"query\":{{\"term\":{{\"shard\":\"w{rdr}\"}}}},\"size\":5}}\n{{\"index\":\"conc_idx\"}}\n{{\"query\":{{\"match\":{{\"title\":\"concurrent\"}}}},\"size\":10}}\n{{\"index\":\"conc_idx\"}}\n{{\"query\":{{\"range\":{{\"score\":{{\"gte\":0}}}}}},\"size\":5}}\n"
            );
            for iter in 0..15usize {
                let (st, body) = http_es(&a, &t, "POST", "/_msearch", Some(&ms)).await;
                assert_eq!(st, 200, "reader {rdr} iter {iter}: {body}");
                let v: Value = serde_json::from_str(&body).unwrap();
                let resps = v["responses"].as_array().expect("responses");
                assert_eq!(resps.len(), 3);
                for r in resps { assert!(r.get("error").is_none(), "msearch err: {r}"); }
            }
        });
    }
    while let Some(res) = tasks.join_next().await { res.expect("worker panicked"); }

    let ids: Vec<String> = (0..160).map(|i| format!("k{i}")).collect();
    let (st, body) = http_es(&addr, &tok, "POST", "/conc_idx/_mget", Some(&json!({"ids": ids}).to_string())).await;
    assert_eq!(st, 200, "{body}");
    let docs = j(&body)["docs"].as_array().cloned().expect("docs");
    assert_eq!(docs.len(), 160);
    for (i, d) in docs.iter().enumerate() {
        assert_eq!((d["found"].as_bool(), d["_source"]["score"].as_i64(), d["_source"]["rev"].as_i64()), (Some(true), Some((i * 100 + 10) as i64), Some(10)));
    }
    drop(node);
    let _ = std::fs::remove_dir_all(&dir);
}
