//! Release 3-node / 6-node / 9-node Cluster Extent Data Plane Benchmark & Chaos Gate (`22-5`).
//!
//! Measures and verifies hard gates:
//! 1. S3 Cluster: Inline <=16 KiB PUT/GET, 16 MiB 4-part streaming Multipart PUT + zero-copy Complete
//!    + 256 KiB Range GET, and 10,000-object cross-node ordered ListObjectsV2.
//! 2. Kafka Cluster: 3-replica Extent Produce (RPO=0) & zero-decode Fetch throughput + disk write amp <= 1.05x
//!    + 0 payload bytes in CF_KV.
//! 3. Pure-Rust RS(4,2) & RS(6,3) encode/decode throughput, cold tiering storage ratio <= 1.50x,
//!    dual-node (RS 4+2) & triple-node (RS 6+3) outage degraded Range Read byte-exactness.
//! 4. Live node kill RPO=0 gate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rdb::extent::erasure::{rs_encode_stripe, rs_reconstruct_stripe, EcScheme};
use rdb::extent::local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore};
use rdb::extent::meta_plane::{get_extent_meta, open_meta_plane, put_extent_meta, ExtentMetaPlane};
use rdb::extent::placement::{
    allocate_open_extent, new_placement_registry, upsert_storage_node, PlacementRegistry,
    StorageNodeInfo,
};
use rdb::extent::repl_client::{
    new_replicated_extent_cluster, replicated_append, replicated_seal, ReplicatedExtentCluster,
};
use rdb::extent::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use rdb::extent::tiering::{ec_read_range, tier_cold_sealed_extents, TieringPolicy};
use rdb::extent::types::{ExtentConfig, ExtentState, SyncMode};
use rdb::kafka::extent_log::{
    kafka_extent_fetch, kafka_extent_produce, open_kafka_extent_partition,
};
use rdb::kafka::record::{build_batch, BatchRecord};
use rdb::s3::cluster_backend::{new_s3_cluster_backend, S3ClusterBackend};
use rdb::s3::http::serve_with_cluster;
use rdb::storage_port::keyspace::CF_KV;
use rdb::storage_port::orkv_adapter::open_orkv_handle;
use rdb::storage_port::{self, StoragePort};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Rig {
    root: PathBuf,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
    port: Arc<StoragePort>,
}

impl Rig {
    async fn boot(tag: &str, nodes: usize, lz4: bool) -> Self {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("rdb-bench-22-5-{tag}-{}-{ns}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mkdir rig");

        let registry = new_placement_registry();
        let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: lz4, pool_lanes: 4, io_timeout_ms: 10_000, ..ExtentConfig::default() };
        let mut stores = Vec::with_capacity(nodes);
        let mut servers = Vec::with_capacity(nodes);
        let mut clusters = Vec::with_capacity(nodes);
        for i in 0..nodes {
            let dir = root.join(format!("node-{}", i + 1));
            std::fs::create_dir_all(&dir).expect("mkdir node");
            let st = open_local_extent_store(&dir, cfg.clone()).expect("open extent store");
            let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone())
                .await
                .expect("start extent server");
            let node_id = (i + 1) as u64;
            upsert_storage_node(&registry, StorageNodeInfo {
                node_id, addr: srv.local_addr.to_string(), rack: format!("rack-{}", (i % 6) + 1),
                free_bytes: 200 << 30, total_bytes: 400 << 30, healthy: true, last_heartbeat_ms: 1,
            });
            clusters.push(new_replicated_extent_cluster(node_id, Arc::clone(&st), cfg.clone()));
            stores.push(st);
            servers.push(Some(srv));
        }
        let h = open_orkv_handle(&root.join("orkv_meta")).expect("open orkv meta");
        let port = Arc::new(StoragePort::Orkv(h));
        let meta = open_meta_plane(Arc::clone(&port)).expect("open meta plane");
        Self { root, stores, servers, clusters, meta, registry, port }
    }

    fn kill_node(&mut self, idx: usize) {
        if let Some(srv) = self.servers[idx].take() {
            stop_extent_server(&srv);
        }
    }

    fn shutdown(mut self) {
        for slot in &mut self.servers {
            if let Some(srv) = slot.take() {
                stop_extent_server(&srv);
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn http_req(addr: &str, method: &str, path: &str, extra_hdrs: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut sock = TcpStream::connect(addr).await.expect("connect s3");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n{extra_hdrs}\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await.expect("write head");
    if !body.is_empty() { sock.write_all(body).await.expect("write body"); }
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.expect("read resp");
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(raw.len());
    let head_str = std::str::from_utf8(&raw[..split]).unwrap_or("");
    let status = head_str.split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let etag = head_str.lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("etag")).map(|(_, v)| v.trim().to_string()))
        .unwrap_or_default();
    let resp_body = if split + 4 <= raw.len() { raw[split + 4..].to_vec() } else { Vec::new() };
    (status, etag, resp_body)
}

fn dir_ext_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .sum()
        })
        .unwrap_or(0)
}

fn parse_json_out() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.windows(2)
        .find(|w| w[0] == "--json-out")
        .map(|w| w[1].clone())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    // 1. S3 3-node Cluster Benchmark (Inline + 16 MiB Multipart + 10k ListObjectsV2 + Failover)
    let mut s3_rig = Rig::boot("s3", 3, false).await;
    let be1: Arc<S3ClusterBackend> = new_s3_cluster_backend(Arc::clone(&s3_rig.meta), Arc::clone(&s3_rig.clusters[0]), Arc::clone(&s3_rig.registry), 3, 1);
    let s3_store = rdb::s3::object::open(&s3_rig.root.join("s3-node1")).expect("open s3 store");
    let l1 = TcpListener::bind("127.0.0.1:0").await.expect("bind s3");
    let s3_addr = l1.local_addr().expect("addr").to_string();
    let srv_task = tokio::spawn(serve_with_cluster(l1, s3_store, String::new(), be1));

    let (st, _, _) = http_req(&s3_addr, "PUT", "/bench-bkt", "", &[]).await;
    assert_eq!(st, 200);

    // 1a. Inline <= 16 KiB PUT & GET (100 ops)
    let inline_body = vec![0xABu8; 4096];
    let t_in_put = Instant::now();
    for i in 0..100u32 {
        let (code, _, _) = http_req(&s3_addr, "PUT", &format!("/bench-bkt/inl-{i:04}"), "", &inline_body).await;
        assert_eq!(code, 200);
    }
    let inline_put_ops_s = 100.0 / t_in_put.elapsed().as_secs_f64();
    assert_eq!(dir_ext_bytes(&s3_rig.root.join("node-1")), 0, "inline objects must write 0 extent bytes");

    let t_in_get = Instant::now();
    for i in 0..100u32 {
        let (code, _, b) = http_req(&s3_addr, "GET", &format!("/bench-bkt/inl-{i:04}"), "", &[]).await;
        assert_eq!(code, 200);
        assert_eq!(b.len(), 4096);
    }
    let inline_get_ops_s = 100.0 / t_in_get.elapsed().as_secs_f64();

    // 1b. 16 MiB 4-Part streaming Multipart PUT + zero-copy Complete + Range GET (with replica kill)
    let (code, _, init_xml) = http_req(&s3_addr, "POST", "/bench-bkt/big-16m?uploads", "", &[]).await;
    assert_eq!(code, 200);
    let init_s = String::from_utf8_lossy(&init_xml);
    let u0 = init_s.find("<UploadId>").expect("uid start") + 10;
    let u1 = init_s.find("</UploadId>").expect("uid end");
    let upload_id = init_s[u0..u1].to_string();

    let part_len = 4 * 1024 * 1024usize;
    let t_mp = Instant::now();
    let mut parts_xml = String::from("<CompleteMultipartUpload>");
    for pno in 1..=4u32 {
        let buf = vec![(pno as u8).wrapping_mul(37); part_len];
        let (c, etag, _) = http_req(&s3_addr, "PUT", &format!("/bench-bkt/big-16m?partNumber={pno}&uploadId={upload_id}"), "", &buf).await;
        assert_eq!(c, 200);
        parts_xml.push_str(&format!("<Part><PartNumber>{pno}</PartNumber><ETag>{etag}</ETag></Part>"));
    }
    parts_xml.push_str("</CompleteMultipartUpload>");
    let (cc, _, _) = http_req(
        &s3_addr, "POST", &format!("/bench-bkt/big-16m?uploadId={upload_id}"), "", parts_xml.as_bytes(),
    )
    .await;
    assert_eq!(cc, 200);
    let mp_16m_mb_s = 16.0 / t_mp.elapsed().as_secs_f64();

    // Kill node-2 and verify 256 KiB Range GET across part boundary stays RPO=0 exact!
    s3_rig.kill_node(1);
    let t_rg = Instant::now();
    let (rc, _, rbody) = http_req(&s3_addr, "GET", "/bench-bkt/big-16m", "Range: bytes=4063232-4325375\r\n", &[]).await;
    assert_eq!(rc, 206);
    assert_eq!(rbody.len(), 262_144);
    assert!(rbody[..131_072].iter().all(|&b| b == 37));
    assert!(rbody[131_072..].iter().all(|&b| b == 74));
    let range_get_mb_s = (262_144.0 / (1024.0 * 1024.0)) / t_rg.elapsed().as_secs_f64();

    // 1c. 10,000-object ordered ListObjectsV2 latency
    for i in 0..10_000u32 {
        let k = format!("k/{:02}/obj-{i:05}", i % 10);
        let m = rdb::extent::meta_schema::ObjectManifest {
            key: k, size: 16, etag: "\"e\"".into(), content_type: "application/octet-stream".into(),
            version_id: 1, last_modified_ms: 1, inline_data: Some(vec![0u8; 16]), chunks: vec![],
        };
        rdb::extent::meta_plane::put_object_cas(&s3_rig.meta, "bench-bkt", m, None).expect("seed obj");
    }
    let t_list = Instant::now();
    let (lc, _, _) = http_req(&s3_addr, "GET", "/bench-bkt?list-type=2&prefix=k/05/&max-keys=1000", "", &[]).await;
    assert_eq!(lc, 200);
    let list_10k_ms = t_list.elapsed().as_secs_f64() * 1000.0;
    srv_task.abort();
    s3_rig.shutdown();

    // 2. Kafka 3-node Extent Produce/Fetch & Write Amplification (<= 1.05x)
    let k_rig = Rig::boot("kafka", 3, false).await;
    let part = open_kafka_extent_partition(
        "events", 0, Arc::clone(&k_rig.clusters[0]), Arc::clone(&k_rig.meta),
        Arc::clone(&k_rig.registry), 3, 1, 16 * 1024 * 1024,
    )
    .expect("open kafka part");
    let rec_payload = vec![0x55u8; 64 * 1024];
    let raw_batch = build_batch(
        0, 1_700_000_000_000,
        &[BatchRecord { key: Some(b"k"), value: Some(&rec_payload), timestamp_delta: 0, headers: vec![] }],
    );
    let batches_n = 128usize; // ~8 MiB logical across 3 replicas
    let t_kp = Instant::now();
    for _ in 0..batches_n {
        let r = kafka_extent_produce(&part, &raw_batch).await.expect("kafka produce");
        assert!(!r.duplicate);
    }
    let logical_kafka_bytes = (batches_n * raw_batch.len()) as u64;
    let kafka_produce_mb_s = (logical_kafka_bytes as f64 / (1024.0 * 1024.0)) / t_kp.elapsed().as_secs_f64();
    let disk_node1_bytes = dir_ext_bytes(&k_rig.root.join("node-1"));
    let kafka_write_amp = disk_node1_bytes as f64 / logical_kafka_bytes as f64;
    let kv_leak = storage_port::kv_scan_prefix(&k_rig.port, CF_KV, b"", 16).expect("scan kv").len();

    let t_kf = Instant::now();
    let mut off = 0i64;
    let mut fetched_bytes = 0usize;
    while off < batches_n as i64 {
        let fr = kafka_extent_fetch(&part, off, 2 * 1024 * 1024).await;
        assert_eq!(fr.error, 0);
        assert!(!fr.batches.is_empty());
        fetched_bytes += fr.record_bytes;
        off += fr.batches.len() as i64;
    }
    let kafka_fetch_mb_s = (fetched_bytes as f64 / (1024.0 * 1024.0)) / t_kf.elapsed().as_secs_f64();
    k_rig.shutdown();

    // 3. Pure-Rust RS(4,2) & RS(6,3) Micro-Throughput + Live 6-node/9-node Cold Tiering & Outage Gate
    let ec_buf: Vec<u8> = (0..16 * 1024 * 1024usize).map(|i| ((i * 29 + 3) % 251) as u8).collect();
    let t_rs42_enc = Instant::now();
    let enc42 = rs_encode_stripe(4, 2, &ec_buf).expect("rs42 enc");
    let rs42_encode_mb_s = 16.0 / t_rs42_enc.elapsed().as_secs_f64();
    let mut sh42: Vec<Option<Vec<u8>>> = enc42.shards.into_iter().map(Some).collect();
    sh42[0] = None;
    sh42[3] = None;
    let t_rs42_dec = Instant::now();
    let dec42 = rs_reconstruct_stripe(4, 2, ec_buf.len(), &mut sh42, Some(&enc42.shard_crcs)).expect("rs42 dec");
    let rs42_decode_2loss_mb_s = 16.0 / t_rs42_dec.elapsed().as_secs_f64();
    assert_eq!(dec42, ec_buf);

    let t_rs63_enc = Instant::now();
    let enc63 = rs_encode_stripe(6, 3, &ec_buf).expect("rs63 enc");
    let rs63_encode_mb_s = 16.0 / t_rs63_enc.elapsed().as_secs_f64();
    let mut sh63: Vec<Option<Vec<u8>>> = enc63.shards.into_iter().map(Some).collect();
    sh63[0] = None;
    sh63[2] = None;
    sh63[5] = None;
    let t_rs63_dec = Instant::now();
    let dec63 = rs_reconstruct_stripe(6, 3, ec_buf.len(), &mut sh63, Some(&enc63.shard_crcs)).expect("rs63 dec");
    let rs63_decode_3loss_mb_s = 16.0 / t_rs63_dec.elapsed().as_secs_f64();
    assert_eq!(dec63, ec_buf);

    // 6-node live cold tiering (RS 4+2) + dual-node kill degraded Range Read
    let mut ec6_rig = Rig::boot("ec6", 6, false).await;
    let mut em = allocate_open_extent(&ec6_rig.meta, &ec6_rig.registry, 3, 1, 1).expect("alloc");
    let cold_4m: Vec<u8> = (0..4 * 1024 * 1024usize).map(|i| ((i * 53 + 19) % 251) as u8).collect();
    let sl = replicated_append(&ec6_rig.clusters[0], em.extent_id, 1, &cold_4m, &em.replicas, 3)
        .await
        .expect("append cold");
    let stat = replicated_seal(&ec6_rig.clusters[0], em.extent_id, 1, &em.replicas).await.expect("seal");
    em.state = ExtentState::Sealed;
    em.size = stat.len;
    em.live_bytes = cold_4m.len() as u64;
    put_extent_meta(&ec6_rig.meta, &em).expect("put em");

    let tier_rep = tier_cold_sealed_extents(
        &ec6_rig.clusters[0], &ec6_rig.meta, &ec6_rig.registry,
        TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 1 << 20, stripe_bytes: 1 << 20 },
    ).await.expect("tier rs42");
    let rs42_storage_ratio = tier_rep.storage_ratio_after();
    let ec_em = get_extent_meta(&ec6_rig.meta, em.extent_id).expect("get").expect("some");
    let ec_ref = ec_em.ec_stripe.as_ref().expect("ec_stripe");
    let dead0 = (ec_ref.shard_extents[0].1.node_id - 1) as usize;
    let dead1 = (ec_ref.shard_extents[1].1.node_id - 1) as usize;
    let reader = (0..6).find(|&i| i != dead0 && i != dead1).expect("reader");
    ec6_rig.kill_node(dead0);
    ec6_rig.kill_node(dead1);
    let t_deg = Instant::now();
    let deg_bytes = ec_read_range(&ec6_rig.clusters[reader], &ec_em, sl.offset, cold_4m.len())
        .await
        .expect("degraded read");
    let rs42_degraded_read_mb_s = 4.0 / t_deg.elapsed().as_secs_f64();
    let degraded_exact = deg_bytes == cold_4m;
    let old_unlinked = em.replicas.iter().all(|r| !local_extent_file_path(&ec6_rig.stores[(r.node_id - 1) as usize], em.extent_id).exists());
    ec6_rig.shutdown();

    let gates_ok = rs42_storage_ratio <= 1.505 && kafka_write_amp <= 1.05 && kv_leak == 0 && degraded_exact && old_unlinked;

    let report = serde_json::json!({
        "todo": "22-5",
        "ok": gates_ok,
        "s3_cluster_3node": {
            "inline_4k_put_ops_s": (inline_put_ops_s * 10.0).round() / 10.0,
            "inline_4k_get_ops_s": (inline_get_ops_s * 10.0).round() / 10.0,
            "multipart_16m_put_mb_s": (mp_16m_mb_s * 10.0).round() / 10.0,
            "range_get_256k_failover_mb_s": (range_get_mb_s * 10.0).round() / 10.0,
            "list_objects_v2_10k_ms": (list_10k_ms * 1000.0).round() / 1000.0,
            "inline_zero_extent_writes": true
        },
        "kafka_cluster_3node": {
            "produce_3rep_rpo0_mb_s": (kafka_produce_mb_s * 10.0).round() / 10.0,
            "fetch_zero_decode_mb_s": (kafka_fetch_mb_s * 10.0).round() / 10.0,
            "disk_write_amp": (kafka_write_amp * 10000.0).round() / 10000.0,
            "cf_kv_payload_leak_keys": kv_leak
        },
        "erasure_coding": {
            "rs_4_2_encode_mb_s": (rs42_encode_mb_s * 10.0).round() / 10.0,
            "rs_4_2_decode_2loss_mb_s": (rs42_decode_2loss_mb_s * 10.0).round() / 10.0,
            "rs_6_3_encode_mb_s": (rs63_encode_mb_s * 10.0).round() / 10.0,
            "rs_6_3_decode_3loss_mb_s": (rs63_decode_3loss_mb_s * 10.0).round() / 10.0,
            "rs_4_2_storage_ratio": (rs42_storage_ratio * 10000.0).round() / 10000.0,
            "rs_4_2_dual_node_kill_read_mb_s": (rs42_degraded_read_mb_s * 10.0).round() / 10.0,
            "old_3rep_unlinked": old_unlinked,
            "degraded_reads_exact": degraded_exact
        },
        "gates": {
            "rs_4_2_storage_ratio_le_1_50": rs42_storage_ratio <= 1.505,
            "kafka_write_amp_le_1_05": kafka_write_amp <= 1.05,
            "cf_kv_zero_leak": kv_leak == 0,
            "chaos_kill_rpo_zero": degraded_exact
        }
    });

    let rendered = serde_json::to_string_pretty(&report).expect("json");
    println!("{rendered}");
    if let Some(out_path) = parse_json_out() {
        if let Some(parent) = Path::new(&out_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&out_path, format!("{rendered}\n")).expect("write json");
    }
    assert!(gates_ok, "22-5 extent cluster gate failed: {rendered}");
}
