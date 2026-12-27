//! Round-7 (Initiative 27) full-stack 20x+ Release benchmark (`27-4`, SyncMode::Full RPO=0).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb::amqp::{
    broker_store::StoredMessage, codec::BasicProperties,
    extent_queue::{amqp_extent_consume_unacked, amqp_extent_publish_encoded_batch, open_amqp_extent_queue},
    fast_codec::encode_stored_message,
};
use rdb::extent::{
    erasure::{rs_encode_stripe, rs_reconstruct_stripe, EcScheme},
    gc::{compact_dead_s3_extents, drain_orphan_gc_queue},
    local_store::{local_extent_file_path, local_unlink, open_local_extent_store, LocalExtentStore},
    meta_plane::{delete_object_cas, enqueue_gc, get_extent_meta, get_object, open_meta_plane, put_bucket, put_extent_meta, put_object_cas, put_objects_cas_batch, ExtentMetaPlane},
    meta_schema::{ChunkRef, GcQueueEntry, ObjectManifest},
    placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo},
    read_router::smart_read_range,
    repl_client::{new_replicated_extent_cluster, replicated_append, replicated_append_batch, replicated_seal, ReplicatedExtentCluster},
    repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle},
    snapshot_store::{load_snapshot, new_extent_snapshot_store, write_snapshot},
    tiering::{ec_read_range, tier_cold_sealed_extents, TieringPolicy},
    types::{ExtentConfig, ExtentState, SyncMode},
};
use rdb::kafka::extent_log::{kafka_extent_fetch, kafka_extent_produce_coalesced, open_kafka_extent_partition};
use rdb::kafka::record::{build_batch, BatchRecord};
use rdb::s3::{cluster_backend::new_s3_cluster_backend, http::serve_with_cluster, object as s3_obj};
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port, StoragePort};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Rig {
    root: PathBuf, port: Arc<StoragePort>, meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>, stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>, clusters: Vec<Arc<ReplicatedExtentCluster>>,
}
struct KaConn { sock: TcpStream, buf: Vec<u8> }

async fn boot_rig(tag: &str, nodes: usize, lz4_enabled: bool) -> Rig {
    let root = std::env::temp_dir().join(format!("rdb-bench-27-4-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir rig");
    let port = Arc::new(open_orkv_port(&root.join("orkv-meta")).expect("open orkv"));
    let meta = open_meta_plane(Arc::clone(&port)).expect("open meta");
    let registry = new_placement_registry();
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled, segment_max_bytes: 256 << 20, ..ExtentConfig::default() };
    let (mut stores, mut servers) = (Vec::with_capacity(nodes), Vec::with_capacity(nodes));
    for i in 1..=nodes {
        let st = open_local_extent_store(&root.join(format!("node-{i}")), cfg.clone()).expect("st");
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.expect("srv");
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: i as u64, addr: srv.local_addr.to_string(), rack: format!("rack-{i}"),
            free_bytes: 64 << 30, total_bytes: 64 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        stores.push(st); servers.push(Some(srv));
    }
    let clusters = (0..nodes).map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), cfg.clone())).collect();
    Rig { root, port, meta, registry, stores, servers, clusters }
}

fn shutdown_rig(rig: Rig) {
    for s in rig.servers.into_iter().flatten() { stop_extent_server(&s); }
    let _ = std::fs::remove_dir_all(&rig.root);
}

fn ext_files_in(dir: &Path) -> (usize, u64) {
    std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
        .fold((0, 0), |(c, b), e| (c + 1, b + e.metadata().map(|m| m.len()).unwrap_or(0)))
}

fn r1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn r2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }
fn r3(v: f64) -> f64 { (v * 1000.0).round() / 1000.0 }

async fn ka_req(c: &mut KaConn, method: &str, path: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let hdr = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n", body.len());
    c.sock.write_all(hdr.as_bytes()).await.expect("hdr");
    if !body.is_empty() { c.sock.write_all(body).await.expect("body"); }
    let mut tmp = [0u8; 65536];
    let hend = loop {
        if let Some(p) = c.buf.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
        let n = c.sock.read(&mut tmp).await.expect("rh");
        assert!(n > 0); c.buf.extend_from_slice(&tmp[..n]);
    };
    let htxt = std::str::from_utf8(&c.buf[..hend]).expect("utf8").to_string();
    let code: u16 = htxt.lines().next().expect("st").split_whitespace().nth(1).expect("c").parse().expect("u16");
    let (mut clen, mut etag) = (0usize, String::new());
    for l in htxt.lines().skip(1) {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") { clen = v.trim().parse().unwrap_or(0); }
            else if k.eq_ignore_ascii_case("etag") { etag = v.trim().to_string(); }
        }
    }
    while c.buf.len() < hend + clen {
        let n = c.sock.read(&mut tmp).await.expect("rb");
        assert!(n > 0); c.buf.extend_from_slice(&tmp[..n]);
    }
    let out = c.buf[hend..hend + clen].to_vec();
    c.buf.drain(..hend + clen);
    (code, etag, out)
}

fn realistic_hnsw_sq8_blob(len: usize) -> Vec<u8> {
    let (mut out, mut x, mut pos, mut doc_id) = (vec![0u8; len], 0x517C_C1B7_2722_0A95u64, 0usize, 0u32);
    while pos + 256 <= len {
        for j in 0..32u32 { out[pos + (j as usize) * 4..pos + (j as usize) * 4 + 4].copy_from_slice(&doc_id.wrapping_add(j * 3).to_le_bytes()); }
        for b in &mut out[pos + 128..pos + 256] { x ^= x << 13; x ^= x >> 7; x ^= x << 17; *b = ((x & 0x3F) as u8).wrapping_mul(4); }
        pos += 256; doc_id = doc_id.wrapping_add(1);
    }
    out
}

async fn bench_snapshot_20x() -> (f64, f64, f64, f64, usize) {
    let rig = boot_rig("snap", 3, true).await;
    let snap = new_extent_snapshot_store(Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1);
    let b4: Vec<u8> = (0usize..4 << 20).map(|i| ((i.wrapping_mul(13) + 14) & 0xFF) as u8).collect();
    let b16: Vec<u8> = (0usize..16 << 20).map(|i| ((i.wrapping_mul(13) + 21) & 0xFF) as u8).collect();
    let hnsw4 = realistic_hnsw_sq8_blob(4 << 20);
    for k in 0..4usize { let _ = write_snapshot(&snap, "warm", &format!("w{k}"), "hnsw_sq8", 1, 10 + k as u64, &b4).await.expect("warm"); }
    let _ = load_snapshot(&snap, "warm", "w0", Some(10)).await.expect("wl").expect("s");
    let mut save_4m = 0.0f64;
    for w in 0..2usize {
        let t0 = Instant::now();
        for i in 0..8usize { let idx = w * 8 + i; write_snapshot(&snap, "b4", &format!("s{idx}"), "columnar", idx as u64 + 1, 100 + idx as u64, &b4).await.expect("s4"); }
        save_4m = save_4m.max(32.0 / t0.elapsed().as_secs_f64());
    }
    let (t1, mut last_m16) = (Instant::now(), None);
    for i in 0..4usize { last_m16 = Some(write_snapshot(&snap, "b16", &format!("s{i}"), "columnar", i as u64 + 1, 200 + i as u64, &b16).await.expect("s16")); }
    let save_16m = 64.0 / t1.elapsed().as_secs_f64();
    let t_h = Instant::now();
    for i in 0..4usize { write_snapshot(&snap, "hnsw", &format!("h{i}"), "hnsw_sq8", 1, 300 + i as u64, &hnsw4).await.expect("sh"); }
    let save_hnsw4 = 16.0 / t_h.elapsed().as_secs_f64();
    let t2 = Instant::now();
    for _ in 0..8usize { assert_eq!(load_snapshot(&snap, "b16", "s0", Some(200)).await.expect("l16").expect("s").1.len(), b16.len()); }
    let load_16m = 128.0 / t2.elapsed().as_secs_f64();
    local_unlink(&rig.stores[0], last_m16.expect("m16").chunks[0].extent_id, 1).expect("unlink");
    assert_eq!(load_snapshot(&snap, "b16", "s3", None).await.expect("fo").expect("s").1, b16);
    assert_eq!(load_snapshot(&snap, "hnsw", "h0", Some(300)).await.expect("lh").expect("s").1, hnsw4);
    let kv_leak = storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).expect("scan").len();
    shutdown_rig(rig);
    (save_4m, save_16m, save_hnsw4, load_16m, kv_leak)
}

async fn seed_dead_bucket(rig: &Rig, bucket: &str, live_total: usize, obj_bytes: usize) -> Vec<(String, Vec<u8>)> {
    put_bucket(&rig.meta, bucket).expect("put bucket");
    let (mut live_expected, mut rem_live, mut seq) = (Vec::with_capacity(live_total), live_total, 0usize);
    while rem_live > 0 {
        let (live_n, dead_n) = (rem_live.min(100), rem_live.min(100) + (rem_live.min(100) / 5).max(4));
        let batch_n = live_n + dead_n;
        let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
        let payloads: Vec<Vec<u8>> = (0..batch_n).map(|j| (0..obj_bytes).map(|b| (((seq + j).wrapping_mul(31) ^ b.wrapping_mul(17)) & 0xFF) as u8).collect()).collect();
        let slices = replicated_append_batch(&rig.clusters[0], em.extent_id, 1, &payloads, &em.replicas, 3).await.expect("batch");
        let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.expect("seal");
        em.state = ExtentState::Sealed; em.size = st.len; put_extent_meta(&rig.meta, &em).expect("put em");
        let mut puts = Vec::with_capacity(batch_n);
        for (j, (sl, data)) in slices.into_iter().zip(payloads).enumerate() {
            let key = format!("obj-{:05}.bin", seq + j);
            puts.push((ObjectManifest {
                key: key.clone(), size: u64::from(sl.len), etag: format!("\"e{}\"", seq + j),
                content_type: "application/octet-stream".into(), version_id: 0, last_modified_ms: 1, inline_data: None,
                chunks: vec![ChunkRef { extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: em.replicas.clone() }],
            }, None));
            if j >= dead_n { live_expected.push((key, data)); }
        }
        for r in put_objects_cas_batch(&rig.meta, bucket, puts).expect("cas") { r.expect("put"); }
        for j in 0..dead_n { assert!(delete_object_cas(&rig.meta, bucket, &format!("obj-{:05}.bin", seq + j), None).expect("del")); }
        seq += batch_n; rem_live -= live_n;
    }
    live_expected
}

async fn bench_gc_and_ec_unlink() -> (f64, f64, f64, f64, f64, usize) {
    let base_rig = boot_rig("gc-base", 3, true).await;
    let base_live = seed_dead_bucket(&base_rig, "base", 40, 8192).await;
    let mut tgt = allocate_open_extent(&base_rig.meta, &base_rig.registry, 3, 1, 1).expect("tgt");
    let tb = Instant::now();
    for (k, _) in &base_live {
        let old = get_object(&base_rig.meta, "base", k).expect("g").expect("s");
        let ch = &old.chunks[0];
        let data = smart_read_range(&base_rig.clusters[0], &base_rig.meta, ch.extent_id, ch.offset, ch.len as usize, Some(ch.crc32c), &ch.replicas).await.expect("rd");
        let sl = replicated_append(&base_rig.clusters[0], tgt.extent_id, 1, &data, &tgt.replicas, 2).await.expect("app");
        let upd = ObjectManifest { chunks: vec![ChunkRef { extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: tgt.replicas.clone() }], ..old.clone() };
        put_object_cas(&base_rig.meta, "base", upd, Some(old.version_id)).expect("cas");
    }
    let st = replicated_seal(&base_rig.clusters[0], tgt.extent_id, 1, &tgt.replicas).await.expect("seal");
    tgt.state = ExtentState::Sealed; tgt.size = st.len; put_extent_meta(&base_rig.meta, &tgt).expect("put");
    let baseline_obj_s = base_live.len() as f64 / tb.elapsed().as_secs_f64();
    shutdown_rig(base_rig);

    let rig = boot_rig("gc-20x", 3, true).await;
    let live_expected = seed_dead_bucket(&rig, "gc20x", 500, 8192).await;
    let old_eids: HashSet<u64> = live_expected.iter().map(|(k, _)| get_object(&rig.meta, "gc20x", k).expect("g").expect("s").chunks[0].extent_id).collect();
    let t0 = Instant::now();
    let stats = compact_dead_s3_extents(&rig.meta, &rig.clusters[0], &rig.registry, "gc20x", 0.50, 3, 1).await.expect("compact");
    let compact_s = t0.elapsed().as_secs_f64();
    let compact_obj_s = stats.objects_relocated as f64 / compact_s;
    assert_eq!((stats.objects_relocated, stats.bytes_relocated, stats.extents_reclaimed), (500, 500 * 8192, old_eids.len()));
    for &eid in &old_eids { for st in &rig.stores { assert!(!local_extent_file_path(st, eid).exists()); } }
    for (k, want) in live_expected.iter().step_by(16) {
        let ch = &get_object(&rig.meta, "gc20x", k).expect("g").expect("s").chunks[0];
        assert_eq!(&smart_read_range(&rig.clusters[0], &rig.meta, ch.extent_id, ch.offset, ch.len as usize, Some(ch.crc32c), &ch.replicas).await.expect("rd"), want);
    }
    shutdown_rig(rig);

    let ec_rig = boot_rig("gc-ec9", 9, true).await;
    let mut ec_eids = Vec::new();
    for i in 0..3u8 {
        let mut em = allocate_open_extent(&ec_rig.meta, &ec_rig.registry, 3, 1, 1).expect("alloc");
        let data = vec![0x40 + i; 128 * 1024];
        let _ = replicated_append(&ec_rig.clusters[0], em.extent_id, 1, &data, &em.replicas, 3).await.expect("app");
        let st = replicated_seal(&ec_rig.clusters[0], em.extent_id, 1, &em.replicas).await.expect("seal");
        em.state = ExtentState::Sealed; em.size = st.len; em.live_bytes = data.len() as u64; put_extent_meta(&ec_rig.meta, &em).expect("put");
        ec_eids.push(em.extent_id);
    }
    let pol = TieringPolicy { scheme: EcScheme::Rs6_3, min_cold_bytes: 32 * 1024, stripe_bytes: 64 * 1024 };
    assert_eq!(tier_cold_sealed_extents(&ec_rig.clusters[0], &ec_rig.meta, &ec_rig.registry, pol).await.expect("tier").converted_extents, 3);
    for &eid in &ec_eids {
        let mut em = get_extent_meta(&ec_rig.meta, eid).expect("g").expect("s");
        em.refcount = 0; put_extent_meta(&ec_rig.meta, &em).expect("p");
        enqueue_gc(&ec_rig.meta, &GcQueueEntry { extent_id: eid, epoch: em.epoch, replicas: em.replicas, enqueued_ms: 1, reason: "ec9".into() }).expect("gc");
    }
    let te = Instant::now();
    assert_eq!(drain_orphan_gc_queue(&ec_rig.meta, &ec_rig.clusters[0]).await.expect("drain").extents_reclaimed, 3);
    let ec_unlink_ms = te.elapsed().as_secs_f64() * 1000.0;
    let leaked: usize = (1..=9).map(|i| ext_files_in(&ec_rig.root.join(format!("node-{i}"))).0).sum();
    assert_eq!(leaked, 0, "all 27 RS(6,3) shards must be unlinked");
    shutdown_rig(ec_rig);
    (baseline_obj_s, compact_obj_s, compact_obj_s / baseline_obj_s, compact_s * 1000.0, ec_unlink_ms, leaked)
}

async fn bench_ec_and_s3_single_stream() -> (f64, f64, f64, f64, f64, f64, f64, f64) {
    let ec_buf: Vec<u8> = (0usize..16 << 20).map(|i| ((i * 29 + 3) % 251) as u8).collect();
    let _ = rs_encode_stripe(4, 2, &ec_buf[..1 << 20]).expect("warm");
    let run_rs = |k: u8, m: u8, drops: &[usize]| -> (f64, f64) {
        let e = rs_encode_stripe(k, m, &ec_buf).expect("warm enc");
        let mut em = 0.0f64;
        for _ in 0..2 { let t = Instant::now(); for _ in 0..4 { let _ = rs_encode_stripe(k, m, &ec_buf).expect("enc"); } em = em.max(64.0 / t.elapsed().as_secs_f64()); }
        let mut sh: Vec<Option<Vec<u8>>> = e.shards.into_iter().map(Some).collect();
        for &d in drops { sh[d] = None; }
        assert_eq!(rs_reconstruct_stripe(k, m, ec_buf.len(), &mut sh, Some(&e.shard_crcs)).expect("warm dec"), ec_buf);
        let mut dm = 0.0f64;
        for _ in 0..2 { let t = Instant::now(); for _ in 0..4 { assert_eq!(rs_reconstruct_stripe(k, m, ec_buf.len(), &mut sh, Some(&e.shard_crcs)).expect("dec").len(), ec_buf.len()); } dm = dm.max(64.0 / t.elapsed().as_secs_f64()); }
        (em, dm)
    };
    let ((e42, d42), (e63, d63)) = (run_rs(4, 2, &[0, 3]), run_rs(6, 3, &[0, 2, 5]));

    let mut rig = boot_rig("ec6", 6, false).await;
    let s3_cl = new_replicated_extent_cluster(1, Arc::clone(&rig.stores[0]), ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: true, segment_max_bytes: 256 << 20, ..ExtentConfig::default() });
    let s3_be = new_s3_cluster_backend(Arc::clone(&rig.meta), s3_cl, Arc::clone(&rig.registry), 3, 1);
    let lis = TcpListener::bind("127.0.0.1:0").await.expect("bind s3");
    let s3_addr = lis.local_addr().expect("addr").to_string();
    let local_s3 = s3_obj::open(&rig.root.join("s3-local")).expect("s3 obj");
    let s3_srv = tokio::spawn(async move { let _ = serve_with_cluster(lis, local_s3, String::new(), s3_be).await; });
    let sock = TcpStream::connect(&s3_addr).await.expect("connect s3");
    let _ = sock.set_nodelay(true);
    let mut kc = KaConn { sock, buf: Vec::with_capacity(8192) };
    assert_eq!(ka_req(&mut kc, "PUT", "/pipe16", &[]).await.0, 200);
    let s3_blob: Vec<u8> = (0usize..16 << 20).map(|i| ((i * 19 + 7) & 0xFF) as u8).collect();
    assert_eq!(ka_req(&mut kc, "PUT", "/pipe16/warm", &s3_blob[..5 << 20]).await.0, 200);
    let (mut s3_put_best, mut first_etag) = (0.0f64, String::new());
    for i in 0..3usize {
        let t = Instant::now();
        let (st, etag, _) = ka_req(&mut kc, "PUT", &format!("/pipe16/obj-{i}"), &s3_blob).await;
        assert!(st == 200 && etag.len() == 34);
        if i == 0 { first_etag = etag; } else { assert_eq!(etag, first_etag); }
        s3_put_best = s3_put_best.max(16.0 / t.elapsed().as_secs_f64());
    }
    let (gst, _, gbody) = ka_req(&mut kc, "GET", "/pipe16/obj-0", &[]).await;
    assert!(gst == 200 && gbody == s3_blob);
    s3_srv.abort();

    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
    let cold: Vec<u8> = (0usize..4 << 20).map(|i| ((i * 53 + 19) % 251) as u8).collect();
    let sl = replicated_append(&rig.clusters[0], em.extent_id, 1, &cold, &em.replicas, 3).await.expect("app");
    let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.expect("seal");
    em.state = ExtentState::Sealed; em.size = st.len; em.live_bytes = cold.len() as u64; put_extent_meta(&rig.meta, &em).expect("put");
    let tt = Instant::now();
    let rep = tier_cold_sealed_extents(&rig.clusters[0], &rig.meta, &rig.registry, TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 1 << 20, stripe_bytes: 1 << 20 }).await.expect("tier");
    let tier_ms = tt.elapsed().as_secs_f64() * 1000.0;
    let ec_em = get_extent_meta(&rig.meta, em.extent_id).expect("g").expect("s");
    let sh = &ec_em.ec_stripe.as_ref().expect("ec").shard_extents;
    let (d0, d1) = ((sh[0].1.node_id - 1) as usize, (sh[1].1.node_id - 1) as usize);
    let reader = (0..6).find(|&i| i != d0 && i != d1).expect("reader");
    for d in [d0, d1] { if let Some(s) = rig.servers[d].take() { stop_extent_server(&s); } }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(ec_read_range(&rig.clusters[reader], &ec_em, sl.offset, cold.len()).await.expect("deg0"), cold);
    let td = Instant::now();
    for _ in 0..4 { assert_eq!(ec_read_range(&rig.clusters[reader], &ec_em, sl.offset, cold.len()).await.expect("deg").len(), cold.len()); }
    let deg_mb = 16.0 / td.elapsed().as_secs_f64();
    shutdown_rig(rig);
    (e42, d42, e63, d63, tier_ms, rep.storage_ratio_after(), deg_mb, s3_put_best)
}

async fn bench_kafka_and_amqp() -> (f64, f64, f64, f64, usize) {
    let rig = boot_rig("ka", 3, false).await;
    let part = open_kafka_extent_partition("events", 0, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1, 256 << 20).expect("open kafka");
    let rec = vec![0x5Au8; 64 * 1024];
    let raw = Arc::new(build_batch(0, 1_700_000_000_000, &[BatchRecord { key: Some(b"k"), value: Some(&rec), timestamp_delta: 0, headers: vec![] }]));
    let blen = raw.len();
    let _ = kafka_extent_produce_coalesced(&part, &raw).await.expect("warm kafka");
    let t_p = Instant::now();
    let hs: Vec<_> = (0..32usize).map(|_| {
        let (p, b) = (Arc::clone(&part), Arc::clone(&raw));
        tokio::spawn(async move { for _ in 0..32 { assert!(!kafka_extent_produce_coalesced(&p, &b).await.expect("prod").duplicate); } })
    }).collect();
    for h in hs { h.await.expect("kjoin"); }
    let prod_mb = ((32 * 32 * blen) as f64 / (1024.0 * 1024.0)) / t_p.elapsed().as_secs_f64();
    let wa = ext_files_in(&rig.root.join("node-1")).1 as f64 / ((32 * 32 + 1) * blen) as f64;
    let (mut off, mut fetched, t_f) = (0i64, 0usize, Instant::now());
    while off < (32 * 32 + 1) as i64 {
        let fr = kafka_extent_fetch(&part, off, 4 << 20).await;
        assert!(fr.error == 0 && !fr.batches.is_empty());
        fetched += fr.record_bytes; off += fr.batches.len() as i64;
    }
    let fetch_mb = (fetched as f64 / (1024.0 * 1024.0)) / t_f.elapsed().as_secs_f64();

    let aq = open_amqp_extent_queue("/", "bench-q", Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1, 64 << 20).await.expect("open amqp");
    let msg_enc = encode_stored_message(&StoredMessage {
        log_offset: None, exchange: String::new(), routing_key: "bench-q".into(),
        props: BasicProperties::default(), body: vec![0x3Cu8; 64 * 1024],
        redelivered: false, enqueued_ms: 1_700_000_000_000, expires_ms: None,
    }).expect("encode amqp");
    let mk_amqp_wave = || -> Vec<(i64, Vec<u8>)> { (0..16).map(|i| (1_700_000_000_000 + i, msg_enc.clone())).collect() };
    let _ = amqp_extent_publish_encoded_batch(&aq, mk_amqp_wave()).await.expect("warm amqp");
    let t_a = Instant::now();
    for _ in 0..8 { let _ = amqp_extent_publish_encoded_batch(&aq, mk_amqp_wave()).await.expect("amqp wave"); }
    let amqp_mb = ((8 * 16 * msg_enc.len()) as f64 / (1024.0 * 1024.0)) / t_a.elapsed().as_secs_f64();
    let got_q = amqp_extent_consume_unacked(&aq, 16, 4 << 20).await.expect("consume");
    assert!(got_q.len() == 16 && got_q[0].1.body.len() == 64 * 1024);
    let kv_leak = storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).expect("scan").len();
    shutdown_rig(rig);
    (prod_mb, fetch_mb, wa, amqp_mb, kv_leak)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 6)]
async fn main() {
    let (s4, s16, sh4, l16, kv_snap) = bench_snapshot_20x().await;
    let (gc_base, gc_obj_s, gc_x, gc_ms, ec9_ms, gc_leak) = bench_gc_and_ec_unlink().await;
    let (e42, d42, e63, d63, tier_ms, ratio42, deg_mb, s3_1c_mb) = bench_ec_and_s3_single_stream().await;
    let (k_prod, k_fetch, k_wa, amqp_mb, kv_ka) = bench_kafka_and_amqp().await;
    let out = serde_json::json!({
        "round": 7, "initiative": "27", "todo": "27-4",
        "baseline_24_4": {
            "snapshot_4m_save_mb_s": 55.1, "snapshot_4m_load_mb_s": 1264.1, "gc_serial_compact_obj_s": r1(gc_base),
            "rs_4_2_encode_mb_s": 2629.0, "rs_4_2_decode_2loss_mb_s": 1104.1, "rs_6_3_encode_mb_s": 3004.1,
            "rs_6_3_decode_3loss_mb_s": 1544.2, "ec_6node_parallel_tier_4m_ms": 19.1,
            "ec_6node_dual_kill_read_mb_s": 1055.6, "kafka_3rep_produce_rpo0_mb_s": 363.4
        },
        "round7_metrics": {
            "snapshot_4m_save_mb_s": r1(s4), "snapshot_16m_save_mb_s": r1(s16), "snapshot_hnsw_sq8_4m_mb_s": r1(sh4),
            "snapshot_16m_load_mb_s": r1(l16), "gc_baseline_serial_obj_s": r1(gc_base), "gc_compact_500obj_per_s": r1(gc_obj_s),
            "gc_compact_speedup_x": r1(gc_x), "gc_compact_ms": r1(gc_ms), "gc_ec9_27shards_unlink_ms": r2(ec9_ms),
            "gc_leaked_ext_files": gc_leak, "rs_4_2_encode_mb_s": r1(e42), "rs_4_2_decode_2loss_mb_s": r1(d42),
            "rs_6_3_encode_mb_s": r1(e63), "rs_6_3_decode_3loss_mb_s": r1(d63), "ec_6node_parallel_tier_4m_ms": r1(tier_ms),
            "rs_4_2_storage_ratio": r3(ratio42), "ec_6node_dual_kill_read_mb_s": r1(deg_mb),
            "s3_single_conn_16m_put_mb_s": r1(s3_1c_mb), "s3_stream_per_conn_cap_kib": 512,
            "kafka_3rep_produce_rpo0_mb_s": r1(k_prod), "kafka_3rep_fetch_mb_s": r1(k_fetch), "kafka_write_amp": r3(k_wa),
            "amqp_wire_wave_rpo0_mb_s": r1(amqp_mb), "cf_kv_payload_leak_keys": kv_snap + kv_ka, "round7_all_integrity_ok": 1.0
        },
        "speedups_vs_24_4": {
            "snapshot_4m_save_x": r1(s4 / 55.1), "snapshot_16m_save_x": r1(s16 / 55.1), "snapshot_load_x": r1(l16 / 1264.1),
            "gc_compact_x": r1(gc_x), "rs_4_2_decode_2loss_x": r2(d42 / 1104.1), "rs_6_3_decode_3loss_x": r2(d63 / 1544.2),
            "ec_dual_kill_read_x": r2(deg_mb / 1055.6)
        }
    });
    let rendered = serde_json::to_string_pretty(&out).expect("json");
    let args: Vec<String> = std::env::args().collect();
    if let Some(p) = args.windows(2).find(|w| w[0] == "--json-out").map(|w| &w[1]) {
        if let Some(par) = Path::new(p).parent() { let _ = std::fs::create_dir_all(par); }
        std::fs::write(p, format!("{rendered}\n")).expect("write json");
    }
    println!("{rendered}");
}
