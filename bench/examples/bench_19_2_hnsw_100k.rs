//! Release benchmark for 19-2: 100k 768d Pure-Rust HNSW + SIMD AVX2/NEON
//! vs SIMD Brute-Force vs Scalar f64, plus Live HTTP ES kNN & Live RESP VSIM.

use std::sync::Arc;
use std::time::Instant;

use rdb::embedded::{EmbeddedDb, EmbeddedOpts, SyncMode};
use rdb::ds::vectorset_ds;
use rdb::search::ann::hnsw::{self, HnswMetric, HnswParams};
use rdb::search::ann::hnsw_persist;
use rdb::search::index_codec::{doc_key, encode_doc, DocRecord};
use rdb::search::vecmath::VectorMatrix;
use rdb::search::vecmath_simd;
use rdb::cluster_port::legacy_guard;
use rdb::store::{ops, WriteBatch};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const N_VECS: usize = 100_000;
const DIM: usize = 768;
const CLUSTERS: usize = 256;
const K: usize = 10;
const N_QUERIES: usize = 40;

fn next_f32(state: &mut u64) -> f32 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    ((z >> 40) as f32 / ((1u32 << 24) as f32)) * 2.0 - 1.0
}

fn gen_corpus_and_queries() -> (VectorMatrix, Vec<Vec<f32>>) {
    let mut rng = 0x1902_7680_0001u64;
    let centroids: Vec<Vec<f32>> = (0..CLUSTERS)
        .map(|_| {
            let mut v: Vec<f32> = (0..DIM).map(|_| next_f32(&mut rng)).collect();
            let inv = vecmath_simd::inv_norm_f32(&v);
            for x in &mut v { *x *= inv; }
            v
        })
        .collect();
    let mut data_f32 = vec![0.0f32; N_VECS * DIM];
    let mut inv_norms = vec![0.0f32; N_VECS];
    let mut docids = Vec::with_capacity(N_VECS);
    for i in 0..N_VECS {
        let c = &centroids[i % CLUSTERS];
        let off = i * DIM;
        let dst = &mut data_f32[off..off + DIM];
        for d in 0..DIM {
            dst[d] = c[d] + 0.08 * next_f32(&mut rng);
        }
        let inv = vecmath_simd::inv_norm_f32(dst);
        for x in dst.iter_mut() { *x *= inv; }
        inv_norms[i] = 1.0;
        docids.push(format!("d{i:06}").into_bytes());
    }
    let queries: Vec<Vec<f32>> = (0..N_QUERIES)
        .map(|q| {
            let c = &centroids[(q * 7) % CLUSTERS];
            let mut v: Vec<f32> = c.iter().map(|&x| x + 0.08 * next_f32(&mut rng)).collect();
            let inv = vecmath_simd::inv_norm_f32(&v);
            for x in &mut v { *x *= inv; }
            v
        })
        .collect();
    let mat = VectorMatrix { dim: DIM, docids, data_f32, inv_norms, attrs: vec![None; N_VECS] };
    (mat, queries)
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() { return 0.0; }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    (sorted[idx.min(sorted.len() - 1)] * 1000.0).round() / 1000.0
}

fn f32_to_fp16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let frac = (bits & 0x007f_ffff) >> 13;
    if exp <= 0 { sign } else if exp >= 31 { sign | 0x7c00 } else { sign | ((exp as u16) << 10) | (frac as u16) }
}

async fn http_req(stream: &mut TcpStream, req: &str) -> (u16, String) {
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP response");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse::<u16>().unwrap();
    let cl: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + cl {
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP body");
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + cl]).into_owned();
    (status, body)
}

async fn bench_live_es_and_vsim(mat: &VectorMatrix, queries: &[Vec<f32>], hnsw_l2: &hnsw::HnswIndex) -> serde_json::Value {
    let dir = std::env::temp_dir().join(format!("rdb_19_2_live_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = EmbeddedDb::open(&dir, EmbeddedOpts { synchronous: SyncMode::Off, ..Default::default() }).unwrap();
    let shared = db.shared();

    // 1. Live HTTP ES server + 100k 768d vector docs
    let es_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let es_addr = es_listener.local_addr().unwrap();
    tokio::spawn(rdb::es::http::serve(es_listener, Arc::clone(&shared), String::new()));

    let mut es_sock = TcpStream::connect(es_addr).await.unwrap();
    es_sock.set_nodelay(true).unwrap();
    eprintln!("[19-2] Seeding 100k ES docs...");
    let create_body = r#"{"mappings":{"properties":{"emb":{"type":"dense_vector","dims":768}}}}"#;
    let create_req = format!(
        "PUT /bench_vec HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        create_body.len(), create_body
    );
    let (st, _) = http_req(&mut es_sock, &create_req).await;
    assert_eq!(st, 200, "create ES index failed");

    let es_prefix = legacy_guard::key_prefix_for(&shared, b"bench_vec");
    for base in (0..N_VECS).step_by(5_000) {
        let mut wb = WriteBatch::with_capacity(5_000);
        for i in base..(base + 5_000).min(N_VECS) {
            let off = i * DIM;
            let v64: Vec<f64> = mat.data_f32[off..off + DIM].iter().map(|&x| f64::from(x)).collect();
            let rec = DocRecord {
                doclen: 1,
                terms: Vec::new(),
                centroid: 0,
                vector: v64,
                doc: format!(r#"{{"id":{i}}}"#).into_bytes(),
            };
            wb.put(doc_key(&es_prefix, b"bench_vec", &mat.docids[i]), encode_doc(&rec));
        }
        ops::batch_write(&shared.store, wb).unwrap();
    }
    // Pre-build & persist HNSW snapshot so live query benchmark measures steady-state serving
    let _ = rdb::search::hot_cache::get_or_load_vectors(&shared.store, &es_prefix, b"bench_vec", DIM as u64, || {
        Ok(mat.docids.iter().enumerate().map(|(i, id)| {
            let off = i * DIM;
            (id.clone(), mat.data_f32[off..off + DIM].iter().map(|&x| f64::from(x)).collect())
        }).collect())
    }).unwrap();
    let es_fp = hnsw_persist::corpus_fingerprint(&mat.docids, DIM, &mat.data_f32);
    let es_skey = hnsw_persist::hnsw_snapshot_key(&es_prefix, b"bench_vec", b"emb");
    hnsw_persist::save_hnsw_to_store(&shared.store, &es_skey, hnsw_l2, es_fp).unwrap();
    let t_cold = Instant::now();
    let _ = rdb::search::hot_cache::get_or_build_hnsw(&shared.store, &es_prefix, b"bench_vec", b"emb", mat, HnswMetric::L2Sq);
    let es_cold_load_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    eprintln!("[19-2] Live ES cold-loaded HNSW snapshot from ORkv in {es_cold_load_ms:.1}ms");

    let build_es_req = |q: &[f32]| -> String {
        let q_json = serde_json::json!({
            "size": K,
            "knn": {"field": "emb", "query_vector": q, "k": K, "num_candidates": 64}
        }).to_string();
        format!(
            "POST /bench_vec/_search HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            q_json.len(), q_json
        )
    };
    let (st, _) = http_req(&mut es_sock, &build_es_req(&queries[0])).await;
    assert_eq!(st, 200);
    let mut es_lats = Vec::with_capacity(queries.len());
    for q in queries {
        let req = build_es_req(q);
        let t0 = Instant::now();
        let (st, body) = http_req(&mut es_sock, &req).await;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(st, 200);
        assert!(body.contains("\"hits\""), "unexpected ES response");
        es_lats.push(ms);
    }
    es_lats.sort_by(f64::total_cmp);

    // 2. Live RESP VSIM server + 100k 768d VectorSet
    let resp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resp_addr = resp_listener.local_addr().unwrap();
    tokio::spawn(rdb::resp::serve(resp_listener, Arc::clone(&shared)));

    let vkey = b"v100k";
    let v_prefix = legacy_guard::key_prefix_for(&shared, vkey);
    {
        let mut wb = WriteBatch::with_capacity(2);
        vectorset_ds::write_meta(&mut wb, &v_prefix, vkey, 0, 0, DIM as u64, N_VECS as u64);
        ops::batch_write(&shared.store, wb).unwrap();
    }
    for base in (0..N_VECS).step_by(5_000) {
        let mut wb = WriteBatch::with_capacity(5_000);
        for i in base..(base + 5_000).min(N_VECS) {
            let off = i * DIM;
            let v64: Vec<f64> = mat.data_f32[off..off + DIM].iter().map(|&x| f64::from(x)).collect();
            vectorset_ds::put_elem(&mut wb, &v_prefix, vkey, &mat.docids[i], DIM as u64, &v64, None);
        }
        ops::batch_write(&shared.store, wb).unwrap();
    }
    let _ = rdb::search::hot_cache::get_or_load_vectorset(&shared.store, &v_prefix, vkey, DIM as u64, || {
        Ok(mat.docids.iter().enumerate().map(|(i, id)| {
            let off = i * DIM;
            (id.clone(), mat.data_f32[off..off + DIM].iter().map(|&x| f64::from(x)).collect(), None)
        }).collect())
    }).unwrap();
    let mut hnsw_cos = hnsw_l2.clone();
    hnsw_cos.metric = HnswMetric::Cosine;
    let vs_fp = hnsw_persist::corpus_fingerprint(&mat.docids, DIM, &mat.data_f32);
    let vs_skey = hnsw_persist::hnsw_snapshot_key(&v_prefix, vkey, b"vset");
    hnsw_persist::save_hnsw_to_store(&shared.store, &vs_skey, &hnsw_cos, vs_fp).unwrap();
    let _ = rdb::search::hot_cache::get_or_build_hnsw(&shared.store, &v_prefix, vkey, b"vset", mat, HnswMetric::Cosine);
    eprintln!("[19-2] Live VSIM ready, running {} RESP queries...", queries.len());

    let mut r_sock = rdb::resp::client::connect_authed(
        &resp_addr.to_string(),
        &shared.conf.raft_token,
        5_000,
    )
    .await
    .unwrap();
    r_sock.set_nodelay(true).unwrap();
    let mut vsim_lats = Vec::with_capacity(queries.len());
    for (idx, q) in queries.iter().enumerate() {
        let mut fp16 = Vec::with_capacity(DIM * 2);
        for &f in q {
            fp16.extend_from_slice(&f32_to_fp16(f).to_le_bytes());
        }
        let args: [&[u8]; 7] = [b"VSIM", vkey, b"COUNT", b"10", b"WITHSCORES", b"FP16", &fp16];
        let t0 = Instant::now();
        rdb::resp::client::send_command(&mut r_sock, &args).await.unwrap();
        let rep = rdb::resp::client::read_reply(&mut r_sock).await.unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if idx > 0 {
            vsim_lats.push(ms);
        }
        assert!(format!("{rep:?}").contains("Array"), "unexpected VSIM reply: {rep:?}");
    }
    vsim_lats.sort_by(f64::total_cmp);

    drop(shared);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    serde_json::json!({
        "live_es_cold_snapshot_load_ms": (es_cold_load_ms * 100.0).round() / 100.0,
        "live_http_es_knn_100k_768d": {
            "queries": es_lats.len(),
            "p50_ms": pct(&es_lats, 0.50),
            "p95_ms": pct(&es_lats, 0.95),
            "p99_ms": pct(&es_lats, 0.99),
        },
        "live_resp_vsim_100k_768d": {
            "queries": vsim_lats.len(),
            "p50_ms": pct(&vsim_lats, 0.50),
            "p95_ms": pct(&vsim_lats, 0.95),
            "p99_ms": pct(&vsim_lats, 0.99),
        },
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    let (mat, queries) = gen_corpus_and_queries();
    let t_build = Instant::now();
    let hnsw_l2 = hnsw::hnsw_from_matrix(&mat, HnswMetric::L2Sq, HnswParams::default());
    let build_s = t_build.elapsed().as_secs_f64();
    eprintln!("[19-2] Built 100k 768d HNSW in {build_s:.2}s");

    // Snapshot encode/decode round-trip check
    let fp = hnsw_persist::corpus_fingerprint(&mat.docids, DIM, &mat.data_f32);
    let t_enc = Instant::now();
    let snap = hnsw_persist::encode_hnsw(&hnsw_l2, fp);
    let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
    let t_dec = Instant::now();
    let _ = hnsw_persist::decode_hnsw(&snap, Some(fp)).unwrap();
    let dec_ms = t_dec.elapsed().as_secs_f64() * 1000.0;

    // 1. Scalar f64 brute-force (5 queries to avoid long wait; linear per query)
    let sample_rows_f64: Vec<Vec<f64>> = (0..N_VECS)
        .map(|i| mat.data_f32[i * DIM..(i + 1) * DIM].iter().map(|&x| f64::from(x)).collect())
        .collect();
    let mut scalar_lats = Vec::with_capacity(5);
    for q in &queries[..5] {
        let q64: Vec<f64> = q.iter().map(|&x| f64::from(x)).collect();
        let t0 = Instant::now();
        let mut best = f64::MAX;
        for v in &sample_rows_f64 {
            let d = vecmath_simd::l2_sq_f64_scalar(v, &q64);
            if d < best { best = d; }
        }
        std::hint::black_box(best);
        scalar_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    scalar_lats.sort_by(f64::total_cmp);
    drop(sample_rows_f64);

    // 2. SIMD AVX2+FMA f32 brute-force + exact ground truth Top-10 for all N_QUERIES
    let mut dists = vec![0.0f32; N_VECS];
    vecmath_simd::batch_l2_sq_f32(&mat.data_f32, DIM, &queries[0], &mut dists);
    let mut simd_lats = Vec::with_capacity(N_QUERIES);
    let mut truths: Vec<Vec<u32>> = Vec::with_capacity(N_QUERIES);
    for q in &queries {
        let t0 = Instant::now();
        vecmath_simd::batch_l2_sq_f32(&mat.data_f32, DIM, q, &mut dists);
        simd_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
        let mut pairs: Vec<(f32, u32)> = dists.iter().enumerate().map(|(i, &d)| (d, i as u32)).collect();
        pairs.select_nth_unstable_by(K, |a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        pairs.truncate(K);
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        truths.push(pairs.into_iter().map(|(_, id)| id).collect());
    }
    simd_lats.sort_by(f64::total_cmp);

    // 3. HNSW+SIMD Top-10 latency & Recall@10
    let _ = hnsw::hnsw_search(&hnsw_l2, &queries[0], K, None);
    let mut hnsw_lats = Vec::with_capacity(N_QUERIES);
    let mut hits = 0usize;
    for (q, truth) in queries.iter().zip(&truths) {
        let t0 = Instant::now();
        let res = hnsw::hnsw_search(&hnsw_l2, q, K, None);
        hnsw_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
        for (id, _) in &res {
            if truth.contains(id) {
                hits += 1;
            }
        }
    }
    hnsw_lats.sort_by(f64::total_cmp);
    let recall_at_10 = hits as f64 / (N_QUERIES * K) as f64;
    let hnsw_p50 = pct(&hnsw_lats, 0.50);
    let simd_p50 = pct(&simd_lats, 0.50);
    let scalar_p50 = pct(&scalar_lats, 0.50);

    eprintln!("[19-2] Kernel done: hnsw_p50={hnsw_p50:.3}ms simd_p50={simd_p50:.3}ms scalar_p50={scalar_p50:.3}ms recall@10={recall_at_10:.4}");
    let live = bench_live_es_and_vsim(&mat, &queries, &hnsw_l2).await;
    let out = serde_json::json!({
        "todo": "19-2",
        "backend": vecmath_simd::active_simd_backend(),
        "corpus": { "vectors": N_VECS, "dim": DIM, "clusters": CLUSTERS, "k": K, "queries": N_QUERIES },
        "hnsw_params": { "m": 16, "m0": 32, "ef_construction": 100, "ef_search": 112 },
        "hnsw_build_s": (build_s * 1000.0).round() / 1000.0,
        "snapshot": {
            "bytes": snap.len(),
            "encode_ms": (enc_ms * 100.0).round() / 100.0,
            "decode_ms": (dec_ms * 100.0).round() / 100.0,
        },
        "kernel_100k_768d": {
            "scalar_f64_p50_ms": scalar_p50,
            "simd_bf_f32_p50_ms": simd_p50,
            "hnsw_simd_p50_ms": hnsw_p50,
            "hnsw_simd_p95_ms": pct(&hnsw_lats, 0.95),
            "hnsw_simd_p99_ms": pct(&hnsw_lats, 0.99),
            "speedup_vs_simd_bf_x": ((simd_p50 / hnsw_p50.max(0.001)) * 100.0).round() / 100.0,
            "speedup_vs_scalar_f64_x": ((scalar_p50 / hnsw_p50.max(0.001)) * 100.0).round() / 100.0,
            "recall_at_10": (recall_at_10 * 10000.0).round() / 10000.0,
        },
        "live": live,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
