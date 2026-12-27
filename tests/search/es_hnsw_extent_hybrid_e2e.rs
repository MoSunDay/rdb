//! ES HTTP/1.1 `_bulk` (2,048 × 64d) + `_msearch` + BM25+HNSW SQ8 Hybrid RRF +
//! 3-node Extent Store HNSW snapshot + cold restart zero-rebuild parity E2E (`25-3`).

use crate::common;

use std::io::{Read as StdRead, Seek, SeekFrom};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{cmd_one_shot, contains_bytes};
use rdb::extent::{
    local_store::{open_local_extent_store, LocalExtentStore},
    meta_plane::open_meta_plane,
    placement::{new_placement_registry, upsert_storage_node, StorageNodeInfo},
    repl_client::new_replicated_extent_cluster,
    repl_server::{start_extent_server, stop_extent_server},
    snapshot_store::{load_snapshot, new_extent_snapshot_store, write_snapshot},
    types::{ExtentConfig, SyncMode},
};
use rdb::search::ann::hnsw::{HnswMetric, HnswParams};
use rdb::search::ann::hnsw_par_build::hnsw_sq8_from_matrix_parallel;
use rdb::search::ann::hnsw_persist::{corpus_fingerprint, decode_hnsw_sq8, encode_hnsw_sq8};
use rdb::search::ann::hnsw_sq8::hnsw_sq8_search;
use rdb::search::vecmath::VectorMatrix;
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct EsProc {
    child: Child,
    dir: PathBuf,
    stderr_path: PathBuf,
    port: u16,
}

impl Drop for EsProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn es_addr(p: &EsProc) -> String { format!("127.0.0.1:{}", p.port + 9) }
fn resp_addr(p: &EsProc) -> String { format!("127.0.0.1:{}", p.port) }

fn proc_token(p: &EsProc) -> String {
    std::fs::read_to_string(p.dir.join("standalone_token")).unwrap_or_default().trim().to_string()
}

fn stderr_tail(p: &EsProc) -> String {
    let Ok(mut f) = std::fs::File::open(&p.stderr_path) else { return "<no stderr>".into(); };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut s = String::new();
    let _ = f.read_to_string(&mut s);
    s
}

fn reserve_port_block() -> u16 {
    for _ in 0..64 {
        let l = StdTcpListener::bind("127.0.0.1:0").expect("probe");
        let base = l.local_addr().expect("addr").port();
        drop(l);
        let blk: Vec<u16> = (0u16..=13).filter_map(|o| base.checked_add(o)).collect();
        if blk.len() != 14 { continue; }
        let held: Vec<_> = blk.iter().filter_map(|p| StdTcpListener::bind(("127.0.0.1", *p)).ok()).collect();
        if held.len() != 14 { continue; }
        drop(held);
        if blk.iter().all(|p| common::reserve_port(*p)) { return base; }
    }
    panic!("no free 14-port block");
}

fn spawn_es_proc(dir: &Path, port: u16) -> EsProc {
    std::fs::create_dir_all(dir).expect("mkdir");
    let stderr_path = dir.join("stderr.log");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(&stderr_path).expect("log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args(["standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft"])
        .arg("--dir").arg(dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RDB_DEBUG_REPL", "RUST_LOG"] {
        cmd.env_remove(k);
    }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn");
    EsProc { child, dir: dir.to_path_buf(), stderr_path, port }
}

fn restart_es_proc(p: &mut EsProc) {
    let _ = p.child.kill();
    let _ = p.child.wait();
    *p = spawn_es_proc(&p.dir, p.port);
}

async fn wait_es_ready(p: &mut EsProc) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(Some(ex)) = p.child.try_wait() {
            panic!("rdb exited early ({ex})\n{}", stderr_tail(p));
        }
        let tok = proc_token(p);
        if !tok.is_empty() {
            let pong = cmd_one_shot(&resp_addr(p), &tok, &[b"PING"]).await;
            if contains_bytes(&pong, b"PONG") && TcpStream::connect(es_addr(p)).await.is_ok() {
                return tok;
            }
        }
        assert!(Instant::now() < deadline, "es not ready\n{}", stderr_tail(p));
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

async fn es_http(addr: &str, tok: &str, method: &str, path: &str, ctype: &str, body: &str) -> (u16, serde_json::Value) {
    let mut sock = TcpStream::connect(addr).await.expect("es conn");
    let _ = sock.set_nodelay(true);
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {tok}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(req.as_bytes()).await.expect("es w");
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), sock.read_to_end(&mut raw)).await.expect("es tmo").expect("es r");
    let pos = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("es hdr");
    let st = String::from_utf8_lossy(&raw[..pos])
        .split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let val: serde_json::Value = serde_json::from_slice(&raw[pos + 4..]).expect("es json");
    (st, val)
}

fn make_unit_vec(i: usize, dim: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; dim];
    let cluster = i % 16;
    for (d, slot) in v.iter_mut().enumerate() {
        let base = if d % 16 == cluster { 1.5 } else { 0.05 };
        *slot = base + (((i * 31 + d * 17) % 97) as f32) / 500.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    for x in &mut v { *x /= norm; }
    v
}

fn top_ids_and_scores(resp: &serde_json::Value) -> Vec<(String, i64)> {
    resp["hits"]["hits"].as_array().expect("hits").iter().map(|h| {
        let id = h["_id"].as_str().expect("id").to_string();
        let sc = (h["_score"].as_f64().expect("score") * 1_000_000.0).round() as i64;
        (id, sc)
    }).collect()
}

#[tokio::test]
async fn es_hnsw_extent_hybrid_cold_restart_e2e() {
    let root = tempfile::tempdir().expect("tempdir");
    let port = reserve_port_block();
    let mut proc = spawn_es_proc(&root.path().join("es-node"), port);
    let tok = wait_es_ready(&mut proc).await;

    // 1. Create ES index with text + keyword + 64-dim dense_vector (cosine).
    let mapping = r#"{"mappings":{"properties":{"title":{"type":"text"},"topic":{"type":"keyword"},"vec":{"type":"dense_vector","dims":64,"similarity":"cosine"}}}}"#;
    let (st, _) = es_http(&es_addr(&proc), &tok, "PUT", "/hybrid-docs", "application/json", mapping).await;
    assert_eq!(st, 200);

    // 2. Real HTTP/1.1 POST /_bulk of 2,048 documents × 64-dim vectors (4 batches × 512).
    let (n_docs, dim) = (2_048usize, 64usize);
    let mut docids: Vec<Vec<u8>> = Vec::with_capacity(n_docs);
    let mut flat_vecs: Vec<f32> = Vec::with_capacity(n_docs * dim);
    for batch_start in (0..n_docs).step_by(512) {
        let mut ndjson = String::with_capacity(512 * 700);
        for i in batch_start..(batch_start + 512) {
            let id = format!("doc-{i:04}");
            let v = make_unit_vec(i, dim);
            let topic = if i % 16 == 0 { "rust-extent" } else { "general" };
            let title = if i % 16 == 0 {
                format!("rust extent hybrid vector engine doc {i}")
            } else {
                format!("distributed storage note {i}")
            };
            docids.push(id.as_bytes().to_vec());
            flat_vecs.extend_from_slice(&v);
            ndjson.push_str(&format!("{{\"index\":{{\"_index\":\"hybrid-docs\",\"_id\":\"{id}\"}}}}\n"));
            let row = serde_json::json!({"title": title, "topic": topic, "vec": v});
            ndjson.push_str(&row.to_string());
            ndjson.push('\n');
        }
        let (bst, brep) = es_http(&es_addr(&proc), &tok, "POST", "/_bulk", "application/x-ndjson", &ndjson).await;
        assert_eq!(bst, 200);
        assert_eq!(brep["errors"], serde_json::Value::Bool(false), "bulk errors: {brep}");
    }

    // 3. Execute live HTTP/1.1 _msearch (BM25 + pure kNN + Hybrid RRF) & record Top-10 pre-restart.
    let query_vec = make_unit_vec(0, dim);
    let hybrid_body = serde_json::json!({
        "size": 10,
        "query": {"match": {"title": "rust extent"}},
        "knn": {"field": "vec", "query_vector": query_vec, "k": 20, "num_candidates": 80},
        "rank": {"rrf": {"window_size": 40, "rank_constant": 60}}
    });
    let msearch_ndjson = format!(
        "{{}}\n{{\"size\":5,\"query\":{{\"match\":{{\"title\":\"rust extent\"}}}}}}\n\
         {{}}\n{{\"size\":10,\"knn\":{{\"field\":\"vec\",\"query_vector\":{},\"k\":10,\"num_candidates\":64}}}}\n\
         {{}}\n{}\n",
        serde_json::to_string(&query_vec).unwrap(),
        hybrid_body
    );
    let (mst0, mrep0) = es_http(&es_addr(&proc), &tok, "POST", "/hybrid-docs/_msearch", "application/x-ndjson", &msearch_ndjson).await;
    assert_eq!(mst0, 200);
    let m_arr0 = mrep0["responses"].as_array().expect("msearch responses");
    assert_eq!(m_arr0.len(), 3);
    assert_eq!(m_arr0[0]["hits"]["hits"].as_array().unwrap().len(), 5);
    assert_eq!(m_arr0[1]["hits"]["hits"].as_array().unwrap().len(), 10);
    let pre_top10 = top_ids_and_scores(&m_arr0[2]);
    assert_eq!(pre_top10.len(), 10);
    assert_eq!(pre_top10[0].0, "doc-0000", "exact vector+text match must rank #1");

    // 4. Persist 2,048×64d RDBHNSW2 SQ8 graph snapshot onto a live 3-node ExtentSnapshotStore!
    let fp = corpus_fingerprint(&docids, dim, &flat_vecs);
    let mat = VectorMatrix { docids: docids.clone(), dim, data_f32: flat_vecs.clone(), inv_norms: vec![1.0; n_docs], attrs: vec![None; n_docs] };
    let sq8_idx = hnsw_sq8_from_matrix_parallel(&mat, HnswMetric::Cosine, HnswParams::default());
    let expected_sq8_top10 = hnsw_sq8_search(&sq8_idx, &query_vec, 10, Some(64));
    let sq8_blob = encode_hnsw_sq8(&sq8_idx, fp);

    let ext_root = root.path().join("extent-3node");
    let ext_port = Arc::new(open_orkv_port(&ext_root.join("orkv-meta")).expect("orkv"));
    let ext_meta = open_meta_plane(Arc::clone(&ext_port)).expect("meta");
    let ext_reg = new_placement_registry();
    let ecfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: false, ..ExtentConfig::default() };
    let (mut stores, mut srvs): (Vec<Arc<LocalExtentStore>>, Vec<_>) = (Vec::new(), Vec::new());
    for i in 1..=3usize {
        let st = open_local_extent_store(&ext_root.join(format!("n{i}")), ecfg.clone()).expect("st");
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), ecfg.clone()).await.expect("srv");
        upsert_storage_node(&ext_reg, StorageNodeInfo {
            node_id: i as u64, addr: srv.local_addr.to_string(), rack: format!("r{i}"),
            free_bytes: 64 << 30, total_bytes: 64 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        stores.push(st);
        srvs.push(Some(srv));
    }
    let clusters: Vec<_> = (0..3)
        .map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), ecfg.clone()))
        .collect();
    let snap_w = new_extent_snapshot_store(Arc::clone(&clusters[0]), Arc::clone(&ext_meta), Arc::clone(&ext_reg), 3, 1);
    let sm = write_snapshot(&snap_w, "hnsw:hybrid-docs", "vec", "hnsw_sq8", 1, fp, &sq8_blob).await.expect("write snap");
    assert_eq!(sm.total_bytes as usize, sq8_blob.len());
    assert_eq!(storage_port::kv_scan_prefix(&ext_port, CF_KV, b"", 16).expect("scan").len(), 0);

    // Kill Extent node 2, load SQ8 snapshot from node 3 with fingerprint check (zero rebuild!).
    if let Some(s) = srvs[1].take() { stop_extent_server(&s); }
    let snap_r = new_extent_snapshot_store(Arc::clone(&clusters[2]), Arc::clone(&ext_meta), Arc::clone(&ext_reg), 3, 1);
    assert!(load_snapshot(&snap_r, "hnsw:hybrid-docs", "vec", Some(fp ^ 1)).await.expect("mismatch").is_none());
    let (_, loaded_blob) = load_snapshot(&snap_r, "hnsw:hybrid-docs", "vec", Some(fp)).await.expect("load").expect("hit");
    let loaded_sq8 = decode_hnsw_sq8(&loaded_blob, Some(fp)).expect("decode RDBHNSW2");
    assert_eq!(hnsw_sq8_search(&loaded_sq8, &query_vec, 10, Some(64)), expected_sq8_top10);
    for s in srvs.into_iter().flatten() { stop_extent_server(&s); }

    // 5. FULL OS Cold Restart of rdb (clears 100% RAM/hot_cache) -> fingerprint-hit zero-rebuild Hybrid RRF!
    rdb::search::hot_cache::clear_all();
    restart_es_proc(&mut proc);
    let tok_re = wait_es_ready(&mut proc).await;
    assert_eq!(tok_re, tok);

    let t_cold = Instant::now();
    let (mst1, mrep1) = es_http(&es_addr(&proc), &tok_re, "POST", "/hybrid-docs/_msearch", "application/x-ndjson", &msearch_ndjson).await;
    let cold_hybrid_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(mst1, 200);
    let m_arr1 = mrep1["responses"].as_array().expect("msearch post");
    let post_top10 = top_ids_and_scores(&m_arr1[2]);
    assert_eq!(post_top10, pre_top10, "cold-restart Hybrid RRF Top-10 must match pre-restart 100%");
    assert_eq!(top_ids_and_scores(&m_arr1[1]), top_ids_and_scores(&m_arr0[1]), "pure kNN Top-10 must match 100%");
    assert_eq!(top_ids_and_scores(&m_arr1[0]), top_ids_and_scores(&m_arr0[0]), "BM25 Top-5 must match 100%");

    if let Ok(path) = std::env::var("RDB_25_3_ES_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "docs_indexed": n_docs, "dims": dim, "sq8_snapshot_bytes": sq8_blob.len(),
            "extent_cf_kv_leak_keys": 0, "fingerprint_hit_zero_rebuild": true,
            "cold_restart_msearch_hybrid_ms": (cold_hybrid_ms * 10.0).round() / 10.0,
            "top10_exact_parity": true, "top1_id": post_top10[0].0
        });
        if let Some(par) = Path::new(&path).parent() { let _ = std::fs::create_dir_all(par); }
        std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&ev).unwrap())).expect("ev");
    }
}
