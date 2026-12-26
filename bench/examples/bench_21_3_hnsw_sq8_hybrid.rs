//! Live Release benchmark for `21-3`:
//! 1. 100k x 768d pure-Rust multi-threaded HNSW parallel build (`<= 8.0s`, `>= 6x` vs 49.38s)
//! 2. SQ8 memory footprint (`<= 120 MB` vs 318 MB) + `RDBHNSW2` compact snapshot
//! 3. SQ8 + AVX2/NEON HNSW coarse+rerank kernel (`p50 <= 0.16ms`, `Recall@10 >= 0.97`)
//! 4. Live HTTP 100k-doc BM25 WAND + SQ8-HNSW Hybrid RRF (`p50 <= 1.5ms`)
//! 5. Live HTTP `_msearch` 16-concurrency batch throughput vs single HTTP `_search` (`>= 8x`)

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use rdb::cluster_port::legacy_guard;
use rdb::embedded::{EmbeddedDb, EmbeddedOpts, SyncMode};
use rdb::search::ann::hnsw::{HnswMetric, HnswParams};
use rdb::search::ann::{hnsw_par_build, hnsw_persist, hnsw_sq8};
use rdb::search::index_codec::{
    doc_key, encode_doc, encode_meta, encode_posting, encode_termstat, meta_key, posting_key,
    termstat_key, DocRecord, PostEntry, TermFreq, TermStat,
};
use rdb::search::vecmath::VectorMatrix;
use rdb::search::vecmath_simd;
use rdb::store::{ops, WriteBatch};

const N_VECS: usize = 100_000;
const DIM: usize = 768;
const N_CLUSTERS: usize = 256;
const N_QUERIES: usize = 40;
const K: usize = 10;

fn next_u64(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn rand_f32(s: &mut u64) -> f32 {
    ((next_u64(s) >> 40) as f32) / ((1u32 << 24) as f32) * 2.0 - 1.0
}

fn build_corpus() -> (VectorMatrix, Vec<Vec<f32>>) {
    let mut rng = 0x2130_dead_beef_cafeu64;
    let mut centers = vec![0.0f32; N_CLUSTERS * DIM];
    for c in 0..N_CLUSTERS {
        let row = &mut centers[c * DIM..(c + 1) * DIM];
        for x in row.iter_mut() { *x = rand_f32(&mut rng); }
        let inv = vecmath_simd::inv_norm_f32(row);
        for x in row.iter_mut() { *x *= inv; }
    }
    let mut docids = Vec::with_capacity(N_VECS);
    let mut data_f32 = vec![0.0f32; N_VECS * DIM];
    let mut inv_norms = vec![0.0f32; N_VECS];
    for i in 0..N_VECS {
        docids.push(format!("d{i:06}").into_bytes());
        let c = (i * 37 + 11) % N_CLUSTERS;
        let c_slice = &centers[c * DIM..(c + 1) * DIM];
        let dst = &mut data_f32[i * DIM..(i + 1) * DIM];
        for d in 0..DIM { dst[d] = c_slice[d] + 0.14 * rand_f32(&mut rng); }
        let inv = vecmath_simd::inv_norm_f32(dst);
        for x in dst.iter_mut() { *x *= inv; }
        inv_norms[i] = 1.0;
    }
    let mut queries = Vec::with_capacity(N_QUERIES);
    for q in 0..N_QUERIES {
        let c = (q * 19 + 5) % N_CLUSTERS;
        let c_slice = &centers[c * DIM..(c + 1) * DIM];
        let mut qv = vec![0.0f32; DIM];
        for d in 0..DIM { qv[d] = c_slice[d] + 0.14 * rand_f32(&mut rng); }
        let inv = vecmath_simd::inv_norm_f32(&qv);
        for x in qv.iter_mut() { *x *= inv; }
        queries.push(qv);
    }
    (VectorMatrix { dim: DIM, docids, data_f32, inv_norms, attrs: vec![None; N_VECS] }, queries)
}

fn pct_ms(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    if v.is_empty() { return 0.0; }
    let idx = (((v.len() as f64) * p).ceil() as usize).saturating_sub(1).min(v.len() - 1);
    v[idx]
}

async fn http_req_ka(addr: std::net::SocketAddr, stream: &mut TcpStream, req: &[u8]) -> (u16, String) {
    stream.write_all(req).await.unwrap();
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let hdr_end = loop {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break pos + 4; }
    };
    let head = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse::<u16>().unwrap();
    let cl: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
        })
        .unwrap_or(0);
    while buf.len() < hdr_end + cl {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF body");
        buf.extend_from_slice(&chunk[..n]);
    }
    let closed = head.lines().any(|l| {
        l.split_once(':').is_some_and(|(k, v)| k.eq_ignore_ascii_case("connection") && v.trim().eq_ignore_ascii_case("close"))
    });
    if closed {
        *stream = TcpStream::connect(addr).await.unwrap();
        stream.set_nodelay(true).unwrap();
    }
    (status, String::from_utf8_lossy(&buf[hdr_end..hdr_end + cl]).into_owned())
}

fn http_post(path: &str, ct: &str, body: &str) -> Vec<u8> {
    format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

async fn bench_live_hybrid_and_msearch(
    mat: &VectorMatrix,
    queries: &[Vec<f32>],
    sq8: &hnsw_sq8::HnswSq8Index,
) -> serde_json::Value {
    let dir = std::env::temp_dir().join(format!("rdb_21_3_live_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = EmbeddedDb::open(&dir, EmbeddedOpts { synchronous: SyncMode::Off, ..Default::default() }).unwrap();
    let shared = db.shared();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(rdb::es::http::serve(listener, Arc::clone(&shared), String::new()));

    let mut sock = TcpStream::connect(addr).await.unwrap();
    sock.set_nodelay(true).unwrap();
    let mapping = r#"{"mappings":{"properties":{"body":{"type":"text"},"emb":{"type":"dense_vector","dims":768}}}}"#;
    let create_req = format!(
        "PUT /bench_hybrid HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{mapping}",
        mapping.len()
    );
    let (st, _) = http_req_ka(addr, &mut sock, create_req.as_bytes()).await;
    assert_eq!(st, 200);

    // Seed 100k docs with both BM25 text postings (`body`) and 768d vectors (`emb`).
    let prefix = legacy_guard::key_prefix_for(&shared, b"bench_hybrid");
    let vocab: [&str; 12] = [
        "rust", "hnsw", "orkv", "vector", "simd", "quant",
        "raft", "shard", "index", "cache", "wal", "graph",
    ];
    let mut postings: HashMap<String, Vec<PostEntry>> = HashMap::new();
    for base in (0..N_VECS).step_by(5_000) {
        let mut wb = WriteBatch::with_capacity(5_000);
        for i in base..(base + 5_000).min(N_VECS) {
            let t_rare = format!("topic_{}", i % 500);
            let t_mid = vocab[i % vocab.len()];
            let doc_json = format!(r#"{{"id":{i},"body":"{t_mid} {t_rare}"}}"#);
            let rec = DocRecord {
                doclen: 2,
                terms: vec![
                    TermFreq { field: b"body".to_vec(), term: t_mid.as_bytes().to_vec(), tf: 1 },
                    TermFreq { field: b"body".to_vec(), term: t_rare.as_bytes().to_vec(), tf: 1 },
                ],
                centroid: 0,
                vector: Vec::new(),
                doc: doc_json.into_bytes(),
            };
            wb.put(doc_key(&prefix, b"bench_hybrid", &mat.docids[i]), encode_doc(&rec));
            postings.entry(t_mid.to_string()).or_default().push(PostEntry { docid: mat.docids[i].clone(), tf: 1, positions: vec![0] });
            postings.entry(t_rare).or_default().push(PostEntry { docid: mat.docids[i].clone(), tf: 1, positions: vec![1] });
        }
        ops::batch_write(&shared.store, wb).unwrap();
    }
    let mut pwb = WriteBatch::with_capacity(postings.len() * 2 + 2);
    for (term, mut entries) in postings {
        entries.sort_by(|a, b| a.docid.cmp(&b.docid));
        let df = entries.len() as u64;
        pwb.put(posting_key(&prefix, b"bench_hybrid", b"body", term.as_bytes()), encode_posting(&entries));
        pwb.put(
            termstat_key(&prefix, b"bench_hybrid", b"body", term.as_bytes()),
            encode_termstat(&TermStat { df, total_tf: df }),
        );
    }
    // Update IndexMeta num_docs/sum_doclen so BM25 IDF & avgdl reflect all 100k docs.
    let mut meta = rdb::es::write::index_meta(&shared, "bench_hybrid").ok().flatten().unwrap();
    meta.num_docs = N_VECS as u64;
    meta.sum_doclen = (N_VECS * 2) as u64;
    let mraw = rdb::ds::codec::encode_envelope(0, &encode_meta(&meta));
    pwb.put(meta_key(&prefix, b"bench_hybrid"), mraw);
    ops::batch_write(&shared.store, pwb).unwrap();
    rdb::search::hot_cache::invalidate_by_index(&prefix, b"bench_hybrid");

    // Pre-warm VectorMatrix + RDBHNSW2 snapshot in hot_cache so live HTTP measures steady state.
    let _ = rdb::search::hot_cache::get_or_load_vectors(&shared.store, &prefix, b"bench_hybrid", DIM as u64, || {
        Ok(mat.docids.iter().enumerate().map(|(i, id)| {
            let off = i * DIM;
            (id.clone(), mat.data_f32[off..off + DIM].iter().map(|&x| f64::from(x)).collect())
        }).collect())
    }).unwrap();
    let fp = hnsw_persist::corpus_fingerprint(&mat.docids, DIM, &mat.data_f32);
    let skey = hnsw_persist::hnsw_snapshot_key(&prefix, b"bench_hybrid", b"emb");
    hnsw_persist::save_hnsw_sq8_to_store(&shared.store, &skey, sq8, fp).unwrap();
    let _ = rdb::search::hot_cache::get_or_build_hnsw_sq8(&shared.store, &prefix, b"bench_hybrid", b"emb", mat, HnswMetric::L2Sq);

    // Reconnect fresh keep-alive socket after 100k seeding so idle timeout never closes it.
    let mut sock = TcpStream::connect(addr).await.unwrap();
    sock.set_nodelay(true).unwrap();

    // 1. Live HTTP 100k Hybrid RRF (BM25 WAND + SQ8-HNSW)
    let hybrid_reqs: Vec<Vec<u8>> = (0..N_QUERIES).map(|i| {
        let body = serde_json::json!({
            "size": K,
            "query": {"match": {"body": format!("rust topic_{}", i * 7 % 500)}},
            "knn": {"field": "emb", "query_vector": &queries[i], "k": 32, "num_candidates": 64},
            "rank": {"rrf": {"window_size": 40, "rank_constant": 60}}
        }).to_string();
        http_post("/bench_hybrid/_search", "application/json", &body)
    }).collect();
    // Warm up BM25 slot_table + WAND postings.
    for r in hybrid_reqs.iter().take(4) {
        let (s, b) = http_req_ka(addr, &mut sock, r).await;
        assert_eq!(s, 200, "hybrid warmup err: {b}");
    }
    let mut hybrid_lats = Vec::with_capacity(N_QUERIES);
    for r in &hybrid_reqs {
        let t0 = Instant::now();
        let (s, b) = http_req_ka(addr, &mut sock, r).await;
        assert_eq!(s, 200);
        assert!(b.contains("\"hits\""), "bad hybrid reply");
        hybrid_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // 2. Live HTTP single-query `_search` (c=1) vs `_msearch` 16-concurrency batch (16 queries/req)
    let bm25_bodies: Vec<String> = (0..16)
        .map(|i| format!(r#"{{"size":10,"query":{{"match":{{"body":"topic_{}"}}}}}}"#, i * 13 % 500))
        .collect();
    let single_reqs: Vec<Vec<u8>> = bm25_bodies
        .iter()
        .map(|b| http_post("/bench_hybrid/_search", "application/json", b))
        .collect();
    for r in &single_reqs {
        let (s, _) = http_req_ka(addr, &mut sock, r).await;
        assert_eq!(s, 200);
    }
    let t_s = Instant::now();
    let mut single_ops = 0u64;
    while t_s.elapsed() < Duration::from_secs(2) {
        let (s, _) = http_req_ka(addr, &mut sock, &single_reqs[(single_ops as usize) % single_reqs.len()]).await;
        assert_eq!(s, 200);
        single_ops += 1;
    }
    let single_qps = single_ops as f64 / t_s.elapsed().as_secs_f64();

    let mut ndjson = String::new();
    for b in &bm25_bodies {
        ndjson.push_str("{}\n");
        ndjson.push_str(b);
        ndjson.push('\n');
    }
    let msearch_req = Arc::new(http_post("/bench_hybrid/_msearch", "application/x-ndjson", &ndjson));
    let (s, b) = http_req_ka(addr, &mut sock, &msearch_req).await;
    assert_eq!(s, 200, "msearch err: {b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["responses"].as_array().unwrap().len(), 16);

    let stop = Arc::new(AtomicBool::new(false));
    let t_m = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..16 {
        let (st_flag, req_b) = (Arc::clone(&stop), Arc::clone(&msearch_req));
        handles.push(tokio::spawn(async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.set_nodelay(true).unwrap();
            let mut sub_q = 0u64;
            while !st_flag.load(Ordering::Relaxed) {
                let (code, _) = http_req_ka(addr, &mut s, &req_b).await;
                assert_eq!(code, 200);
                sub_q += 16;
            }
            sub_q
        }));
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    stop.store(true, Ordering::Relaxed);
    let mut msearch_queries = 0u64;
    for h in handles { msearch_queries += h.await.unwrap(); }
    let msearch_qps = msearch_queries as f64 / t_m.elapsed().as_secs_f64();

    drop(sock);
    drop(shared);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    serde_json::json!({
        "hybrid_rrf_100k_http": {
            "queries": N_QUERIES,
            "p50_ms": (pct_ms(&mut hybrid_lats, 0.50) * 1000.0).round() / 1000.0,
            "p95_ms": (pct_ms(&mut hybrid_lats, 0.95) * 1000.0).round() / 1000.0,
            "p99_ms": (pct_ms(&mut hybrid_lats, 0.99) * 1000.0).round() / 1000.0
        },
        "msearch_c16_vs_single_http": {
            "single_http_qps": (single_qps * 10.0).round() / 10.0,
            "msearch_c16_subqueries_per_sec": (msearch_qps * 10.0).round() / 10.0,
            "speedup_x": ((msearch_qps / single_qps.max(1e-6)) * 10.0).round() / 10.0
        }
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 16)]
async fn main() {
    let (mat, queries) = build_corpus();
    let params = HnswParams { m: 16, m0: 32, ef_construction: 100, ef_search: 112 };

    // 1. Parallel HNSW-SQ8 build
    let t0 = Instant::now();
    let sq8 = hnsw_par_build::hnsw_sq8_from_matrix_parallel(&mat, HnswMetric::L2Sq, params);
    let build_s = t0.elapsed().as_secs_f64();

    // 2. Memory footprint & RDBHNSW2 compact snapshot
    let mem_bytes = hnsw_sq8::sq8_memory_bytes(&sq8);
    let fp = hnsw_persist::corpus_fingerprint(&mat.docids, DIM, &mat.data_f32);
    let t_enc = Instant::now();
    let snap = hnsw_persist::encode_hnsw_sq8(&sq8, fp);
    let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
    let t_dec = Instant::now();
    let sq8_dec = hnsw_persist::decode_hnsw_sq8(&snap, Some(fp)).unwrap();
    let dec_ms = t_dec.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(sq8_dec.codes.len(), sq8.codes.len());

    // 3. Exact brute-force ground truth + SQ8+HNSW kernel latency & Recall@10
    let mut gt: Vec<HashSet<u32>> = Vec::with_capacity(N_QUERIES);
    let mut dists = vec![0.0f32; N_VECS];
    for q in &queries {
        vecmath_simd::batch_l2_sq_f32(&mat.data_f32, DIM, q, &mut dists);
        let mut pairs: Vec<(u32, f32)> = dists.iter().enumerate().map(|(i, &d)| (i as u32, d)).collect();
        pairs.select_nth_unstable_by(K - 1, |a, b| a.1.total_cmp(&b.1));
        gt.push(pairs[..K].iter().map(|&(id, _)| id).collect());
    }
    for q in &queries {
        let _ = hnsw_sq8::hnsw_sq8_search_rerank(&sq8, q, &mat.data_f32, K, None);
    }
    let mut sq8_lats = Vec::with_capacity(N_QUERIES);
    let mut hits_sum = 0usize;
    for (qi, q) in queries.iter().enumerate() {
        let ts = Instant::now();
        let res = hnsw_sq8::hnsw_sq8_search_rerank(&sq8, q, &mat.data_f32, K, None);
        sq8_lats.push(ts.elapsed().as_secs_f64() * 1000.0);
        hits_sum += res.iter().filter(|(id, _)| gt[qi].contains(id)).count();
    }
    let recall = hits_sum as f64 / (N_QUERIES * K) as f64;
    let live = bench_live_hybrid_and_msearch(&mat, &queries, &sq8).await;

    let report = serde_json::json!({
        "todo": "21-3",
        "corpus": {"vectors": N_VECS, "dim": DIM, "clusters": N_CLUSTERS, "k": K, "queries": N_QUERIES},
        "parallel_build": {
            "baseline_19_2_s": 49.377,
            "parallel_sq8_build_s": (build_s * 1000.0).round() / 1000.0,
            "speedup_x": ((49.377 / build_s.max(1e-6)) * 100.0).round() / 100.0
        },
        "sq8_memory_and_snapshot": {
            "baseline_19_2_bytes": 318_466_311usize,
            "sq8_memory_bytes": mem_bytes,
            "sq8_memory_mb": ((mem_bytes as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0,
            "memory_reduction_pct": ((1.0 - (mem_bytes as f64 / 318_466_311.0)) * 1000.0).round() / 10.0,
            "snapshot_v2_bytes": snap.len(),
            "snapshot_v2_encode_ms": (enc_ms * 100.0).round() / 100.0,
            "snapshot_v2_decode_ms": (dec_ms * 100.0).round() / 100.0
        },
        "sq8_kernel_100k_768d": {
            "baseline_19_2_f32_p50_ms": 0.284,
            "p50_ms": (pct_ms(&mut sq8_lats, 0.50) * 1000.0).round() / 1000.0,
            "p95_ms": (pct_ms(&mut sq8_lats, 0.95) * 1000.0).round() / 1000.0,
            "p99_ms": (pct_ms(&mut sq8_lats, 0.99) * 1000.0).round() / 1000.0,
            "recall_at_10": (recall * 10000.0).round() / 10000.0
        },
        "live": live
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}
