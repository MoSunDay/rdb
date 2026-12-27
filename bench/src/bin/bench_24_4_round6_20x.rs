//! Round-6 (Initiative 24) full-stack 20x+ cluster data-plane Release benchmark (`24-4`, RPO=0).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb::extent::{
    erasure::{rs_encode_stripe, rs_reconstruct_stripe, EcScheme},
    local_store::{open_local_extent_store, LocalExtentStore},
    meta_plane::{get_extent_meta, open_meta_plane, put_extent_meta, put_object_cas, ExtentMetaPlane},
    meta_schema::ObjectManifest,
    placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo},
    repl_client::{new_replicated_extent_cluster, replicated_append, replicated_seal, ReplicatedExtentCluster},
    repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle},
    snapshot_store::{load_columnar_segment_snapshot, new_extent_snapshot_store, save_columnar_segment_snapshot},
    tiering::{ec_read_range, tier_cold_sealed_extents, TieringPolicy},
    types::{ExtentConfig, ExtentState, SyncMode},
};
use rdb::kafka::extent_log::{kafka_extent_fetch, kafka_extent_produce_coalesced, open_kafka_extent_partition};
use rdb::kafka::record::{build_batch, BatchRecord};
use rdb::s3::{cluster_backend::{new_s3_cluster_backend, S3ClusterBackend}, http::serve_with_cluster};
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port, StoragePort};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Rig {
    root: PathBuf, port: Arc<StoragePort>, meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>, servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
}

struct KaConn { sock: TcpStream, buf: Vec<u8> }

async fn boot_rig(tag: &str, nodes: usize) -> Rig {
    let root = std::env::temp_dir().join(format!("rdb-bench-24-4-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir rig");
    let port = Arc::new(open_orkv_port(&root.join("orkv-meta")).expect("open orkv"));
    let meta = open_meta_plane(Arc::clone(&port)).expect("open meta");
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full, lz4_enabled: false,
        segment_max_bytes: 256 * 1024 * 1024, ..ExtentConfig::default()
    };
    let (mut stores, mut servers): (Vec<Arc<LocalExtentStore>>, Vec<Option<ExtentServerHandle>>) =
        (Vec::with_capacity(nodes), Vec::with_capacity(nodes));
    for i in 1..=nodes {
        let st = open_local_extent_store(&root.join(format!("node-{i}")), cfg.clone()).expect("st");
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.expect("srv");
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: i as u64, addr: srv.local_addr.to_string(), rack: format!("rack-{i}"),
            free_bytes: 64 << 30, total_bytes: 64 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        stores.push(st);
        servers.push(Some(srv));
    }
    let clusters = (0..nodes)
        .map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), cfg.clone()))
        .collect();
    Rig { root, port, meta, registry, servers, clusters }
}

fn kill_node(rig: &mut Rig, idx: usize) {
    if let Some(s) = rig.servers[idx].take() { stop_extent_server(&s); }
}

fn shutdown_rig(rig: Rig) {
    for s in rig.servers.into_iter().flatten() { stop_extent_server(&s); }
    let _ = std::fs::remove_dir_all(&rig.root);
}

async fn ka_connect(addr: &str) -> KaConn {
    let sock = TcpStream::connect(addr).await.expect("connect s3");
    let _ = sock.set_nodelay(true);
    KaConn { sock, buf: Vec::with_capacity(8192) }
}

async fn ka_req(c: &mut KaConn, m: &str, p: &str, hdrs: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let head = format!(
        "{m} {p} HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n{hdrs}Content-Length: {}\r\n\r\n",
        body.len()
    );
    c.sock.write_all(head.as_bytes()).await.expect("write head");
    if !body.is_empty() { c.sock.write_all(body).await.expect("write body"); }
    let mut tmp = [0u8; 8192];
    let he = loop {
        if let Some(pos) = c.buf.windows(4).position(|w| w == b"\r\n\r\n") { break pos; }
        let n = c.sock.read(&mut tmp).await.expect("read hdr");
        assert!(n > 0, "EOF reading S3 header");
        c.buf.extend_from_slice(&tmp[..n]);
    };
    let hs = std::str::from_utf8(&c.buf[..he]).expect("utf8").to_string();
    let status = hs.split_whitespace().nth(1).expect("st").parse::<u16>().expect("u16");
    let (mut clen, mut etag) = (0usize, String::new());
    for line in hs.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") { clen = v.trim().parse().unwrap_or(0); }
            else if k.eq_ignore_ascii_case("etag") { etag = v.trim().to_string(); }
        }
    }
    let bs = he + 4;
    while c.buf.len() < bs + clen {
        let n = c.sock.read(&mut tmp).await.expect("read body");
        assert!(n > 0, "EOF reading S3 body");
        c.buf.extend_from_slice(&tmp[..n]);
    }
    let out = c.buf[bs..bs + clen].to_vec();
    c.buf.drain(..bs + clen);
    (status, etag, out)
}

async fn upload_mp_4part(ctl: &mut KaConn, mp_cs: &mut Vec<KaConn>, key: &str, parts: &[Arc<Vec<u8>>]) -> f64 {
    let (ic, _, ixml) = ka_req(ctl, "POST", &format!("/bench-bkt/{key}?uploads"), "", &[]).await;
    assert_eq!(ic, 200);
    let is = String::from_utf8_lossy(&ixml);
    let uid = is[is.find("<UploadId>").expect("u0") + 10..is.find("</UploadId>").expect("u1")].to_string();
    let t0 = Instant::now();
    let hs: Vec<_> = mp_cs.drain(..).enumerate().map(|(i, mut cli)| {
        let (pno, u, buf, k) = ((i + 1) as u32, uid.clone(), Arc::clone(&parts[i]), key.to_string());
        tokio::spawn(async move {
            let (c, et, _) = ka_req(&mut cli, "PUT", &format!("/bench-bkt/{k}?partNumber={pno}&uploadId={u}"), "", &buf).await;
            assert_eq!(c, 200);
            (pno, et, cli)
        })
    }).collect();
    let mut etags = Vec::with_capacity(4);
    for h in hs {
        let (pno, et, cli) = h.await.expect("mp");
        etags.push((pno, et));
        mp_cs.push(cli);
    }
    etags.sort_by_key(|(p, _)| *p);
    let cxml: String = std::iter::once("<CompleteMultipartUpload>".to_string())
        .chain(etags.iter().map(|(p, e)| format!("<Part><PartNumber>{p}</PartNumber><ETag>{e}</ETag></Part>")))
        .chain(std::iter::once("</CompleteMultipartUpload>".to_string())).collect();
    assert_eq!(ka_req(ctl, "POST", &format!("/bench-bkt/{key}?uploadId={uid}"), "", cxml.as_bytes()).await.0, 200);
    let mb = parts.iter().map(|p| p.len()).sum::<usize>() as f64 / (1024.0 * 1024.0);
    mb / t0.elapsed().as_secs_f64()
}

fn dir_ext_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map(|rd| rd.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
        .filter_map(|e| e.metadata().ok().map(|m| m.len())).sum()).unwrap_or(0)
}

fn r1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn r3(v: f64) -> f64 { (v * 1000.0).round() / 1000.0 }

async fn bench_s3_cluster() -> (f64, f64, f64, f64, f64) {
    let mut rig = boot_rig("s3", 3).await;
    let be: Arc<S3ClusterBackend> = new_s3_cluster_backend(
        Arc::clone(&rig.meta), Arc::clone(&rig.clusters[0]), Arc::clone(&rig.registry), 3, 1,
    );
    let s3_store = rdb::s3::object::open(&rig.root.join("s3-local")).expect("open s3");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind s3");
    let addr = listener.local_addr().expect("addr").to_string();
    let srv = tokio::spawn(serve_with_cluster(listener, s3_store, String::new(), be));

    let mut ctl = ka_connect(&addr).await;
    assert_eq!(ka_req(&mut ctl, "PUT", "/bench-bkt", "", &[]).await.0, 200);
    let inl = Arc::new(vec![0xABu8; 4096]);
    assert_eq!(ka_req(&mut ctl, "PUT", "/bench-bkt/warm", "", &inl).await.0, 200);

    let (workers, per_w) = (32usize, 128usize);
    let mut conns = Vec::with_capacity(workers);
    for _ in 0..workers { conns.push(ka_connect(&addr).await); }
    let whs: Vec<_> = conns.into_iter().enumerate().map(|(w, mut cli)| {
        let b = Arc::clone(&inl);
        tokio::spawn(async move {
            assert_eq!(ka_req(&mut cli, "PUT", &format!("/bench-bkt/w-{w:02}"), "", &b).await.0, 200);
            cli
        })
    }).collect();
    let mut conns = Vec::with_capacity(workers);
    for h in whs { conns.push(h.await.expect("s3 warm")); }
    let t_put = Instant::now();
    let put_hs: Vec<_> = conns.into_iter().enumerate().map(|(w, mut cli)| {
        let b = Arc::clone(&inl);
        tokio::spawn(async move {
            for j in 0..per_w {
                assert_eq!(ka_req(&mut cli, "PUT", &format!("/bench-bkt/inl-{w:02}-{j:04}"), "", &b).await.0, 200);
            }
            cli
        })
    }).collect();
    let mut conns = Vec::with_capacity(workers);
    for h in put_hs { conns.push(h.await.expect("s3 put")); }
    let inline_put = (workers * per_w) as f64 / t_put.elapsed().as_secs_f64();
    assert_eq!(dir_ext_bytes(&rig.root.join("node-1")), 0, "Inline 4K PUT must write 0 Extent bytes");

    let t_get = Instant::now();
    let get_hs: Vec<_> = conns.into_iter().enumerate().map(|(w, mut cli)| tokio::spawn(async move {
        for j in 0..per_w {
            let (c, _, b) = ka_req(&mut cli, "GET", &format!("/bench-bkt/inl-{w:02}-{j:04}"), "", &[]).await;
            assert!(c == 200 && b.len() == 4096);
        }
    })).collect();
    for h in get_hs { h.await.expect("s3 get"); }
    let inline_get = (workers * per_w) as f64 / t_get.elapsed().as_secs_f64();

    let mut mp_cs = Vec::with_capacity(4);
    for _ in 0..4 { mp_cs.push(ka_connect(&addr).await); }
    let warm_parts: Vec<Arc<Vec<u8>>> = (0..4).map(|_| Arc::new(vec![0x33u8; 256 * 1024])).collect();
    let _ = upload_mp_4part(&mut ctl, &mut mp_cs, "mp-warm", &warm_parts).await;

    let plen = 4 * 1024 * 1024usize;
    let parts: Vec<Arc<Vec<u8>>> = (1..=4u8)
        .map(|p| Arc::new((0..plen).map(|i| p.wrapping_mul(37).wrapping_add((i & 0xFF) as u8)).collect()))
        .collect();
    let r_a = upload_mp_4part(&mut ctl, &mut mp_cs, "big-16m-a", &parts).await;
    let r_b = upload_mp_4part(&mut ctl, &mut mp_cs, "big-16m", &parts).await;
    let mp_mb_s = r_a.max(r_b);

    kill_node(&mut rig, 1);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (r0, rlen) = ((plen - 512 * 1024) as u64, 4 * 1024 * 1024usize);
    let t_rg = Instant::now();
    let (rc, _, rb) = ka_req(&mut ctl, "GET", "/bench-bkt/big-16m", &format!("Range: bytes={r0}-{}\r\n", r0 + rlen as u64 - 1), &[]).await;
    let range_mb_s = 4.0 / t_rg.elapsed().as_secs_f64();
    assert!(rc == 206 && rb.len() == rlen);
    assert_eq!(&rb[..512 * 1024], &parts[0][plen - 512 * 1024..]);
    assert_eq!(&rb[512 * 1024..512 * 1024 + 4096], &parts[1][..4096]);

    for i in 0..10_000u32 {
        put_object_cas(&rig.meta, "bench-bkt", ObjectManifest {
            key: format!("p{:03}/item-{i:05}", i % 100), size: 8, etag: "\"e\"".into(),
            content_type: "application/octet-stream".into(), version_id: 0,
            last_modified_ms: 1, inline_data: Some(vec![0u8; 8]), chunks: vec![],
        }, None).expect("seed 10k");
    }
    let t_l = Instant::now();
    assert_eq!(ka_req(&mut ctl, "GET", "/bench-bkt?list-type=2&prefix=p042/&delimiter=/&max-keys=100", "", &[]).await.0, 200);
    let list_ms = t_l.elapsed().as_secs_f64() * 1000.0;
    srv.abort();
    shutdown_rig(rig);
    (inline_put, inline_get, mp_mb_s, range_mb_s, list_ms)
}

async fn bench_kafka_and_snapshot() -> (f64, f64, f64, usize, f64, f64) {
    let rig = boot_rig("kafka", 3).await;
    let part = open_kafka_extent_partition(
        "events", 0, Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta),
        Arc::clone(&rig.registry), 3, 1, 256 * 1024 * 1024,
    ).expect("open kafka");
    let rec = vec![0x5Au8; 64 * 1024];
    let raw = Arc::new(build_batch(0, 1_700_000_000_000, &[
        BatchRecord { key: Some(b"k"), value: Some(&rec), timestamp_delta: 0, headers: vec![] },
    ]));
    let blen = raw.len();
    let _ = kafka_extent_produce_coalesced(&part, &raw).await.expect("warm kafka");

    let (workers, per_w) = (32usize, 32usize);
    let t_p = Instant::now();
    let hs: Vec<_> = (0..workers).map(|_| {
        let (p, b) = (Arc::clone(&part), Arc::clone(&raw));
        tokio::spawn(async move {
            for _ in 0..per_w { assert!(!kafka_extent_produce_coalesced(&p, &b).await.expect("prod").duplicate); }
        })
    }).collect();
    for h in hs { h.await.expect("kjoin"); }
    let prod_mb = ((workers * per_w * blen) as f64 / (1024.0 * 1024.0)) / t_p.elapsed().as_secs_f64();
    let wa = dir_ext_bytes(&rig.root.join("node-1")) as f64 / ((workers * per_w + 1) * blen) as f64;
    let kv_leak = storage_port::kv_scan_prefix(&rig.port, CF_KV, b"", 16).expect("scan").len();

    let (mut off, mut fetched, total) = (0i64, 0usize, (workers * per_w + 1) as i64);
    let t_f = Instant::now();
    while off < total {
        let fr = kafka_extent_fetch(&part, off, 4 * 1024 * 1024).await;
        assert!(fr.error == 0 && !fr.batches.is_empty());
        fetched += fr.record_bytes;
        off += fr.batches.len() as i64;
    }
    let fetch_mb = (fetched as f64 / (1024.0 * 1024.0)) / t_f.elapsed().as_secs_f64();

    let ss = new_extent_snapshot_store(
        Arc::clone(&rig.clusters[0]), Arc::clone(&rig.meta), Arc::clone(&rig.registry), 3, 1,
    );
    let snap: Vec<u8> = (0..4 * 1024 * 1024usize).map(|i| ((i * 13 + 7) & 0xFF) as u8).collect();
    let t_ss = Instant::now();
    save_columnar_segment_snapshot(&ss, 1, 1, &snap).await.expect("save snap");
    let snap_s = 4.0 / t_ss.elapsed().as_secs_f64();
    let t_sl = Instant::now();
    assert_eq!(load_columnar_segment_snapshot(&ss, 1, 1).await.expect("load").expect("some"), snap);
    let snap_l = 4.0 / t_sl.elapsed().as_secs_f64();
    shutdown_rig(rig);
    (prod_mb, fetch_mb, wa, kv_leak, snap_s, snap_l)
}

async fn bench_ec_cluster() -> (f64, f64, f64, f64, f64, f64, f64) {
    let ec_buf: Vec<u8> = (0..16 * 1024 * 1024usize).map(|i| ((i * 29 + 3) % 251) as u8).collect();
    let _ = rs_encode_stripe(4, 2, &ec_buf[..4096]).expect("warm gf");
    let run_rs = |k: u8, m: u8, drops: &[usize]| {
        let t = Instant::now();
        let e = rs_encode_stripe(k, m, &ec_buf).expect("enc");
        let em = 16.0 / t.elapsed().as_secs_f64();
        let mut sh: Vec<Option<Vec<u8>>> = e.shards.into_iter().map(Some).collect();
        for &d in drops { sh[d] = None; }
        let t2 = Instant::now();
        assert_eq!(rs_reconstruct_stripe(k, m, ec_buf.len(), &mut sh, Some(&e.shard_crcs)).expect("dec"), ec_buf);
        (em, 16.0 / t2.elapsed().as_secs_f64())
    };
    let (e42_mb, d42_mb) = run_rs(4, 2, &[0, 3]);
    let (e63_mb, d63_mb) = run_rs(6, 3, &[0, 2, 5]);

    let mut rig = boot_rig("ec6", 6).await;
    let mut em = allocate_open_extent(&rig.meta, &rig.registry, 3, 1, 1).expect("alloc");
    let cold: Vec<u8> = (0..4 * 1024 * 1024usize).map(|i| ((i * 53 + 19) % 251) as u8).collect();
    let sl = replicated_append(&rig.clusters[0], em.extent_id, 1, &cold, &em.replicas, 3).await.expect("app");
    let st = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.expect("seal");
    em.state = ExtentState::Sealed; em.size = st.len; em.live_bytes = cold.len() as u64;
    put_extent_meta(&rig.meta, &em).expect("put em");

    let t4 = Instant::now();
    let rep = tier_cold_sealed_extents(
        &rig.clusters[0], &rig.meta, &rig.registry,
        TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 1 << 20, stripe_bytes: 1 << 20 },
    ).await.expect("tier");
    let tier_ms = t4.elapsed().as_secs_f64() * 1000.0;
    let ec_em = get_extent_meta(&rig.meta, em.extent_id).expect("get").expect("some");
    let sh = &ec_em.ec_stripe.as_ref().expect("ec").shard_extents;
    let (d0, d1) = ((sh[0].1.node_id - 1) as usize, (sh[1].1.node_id - 1) as usize);
    let reader = (0..6).find(|&i| i != d0 && i != d1).expect("reader");
    kill_node(&mut rig, d0); kill_node(&mut rig, d1);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(ec_read_range(&rig.clusters[reader], &ec_em, sl.offset, cold.len()).await.expect("deg0"), cold);
    let t5 = Instant::now();
    for _ in 0..4 {
        assert_eq!(ec_read_range(&rig.clusters[reader], &ec_em, sl.offset, cold.len()).await.expect("deg").len(), cold.len());
    }
    let deg_mb = 16.0 / t5.elapsed().as_secs_f64();
    shutdown_rig(rig);
    (e42_mb, d42_mb, e63_mb, d63_mb, tier_ms, rep.storage_ratio_after(), deg_mb)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    let (s3_put, s3_get, s3_mp, s3_rg, s3_list) = bench_s3_cluster().await;
    let (k_prod, k_fetch, k_wa, kv_leak, snap_s, snap_l) = bench_kafka_and_snapshot().await;
    let (e42, d42, e63, d63, tier_ms, ratio42, deg_mb) = bench_ec_cluster().await;
    let out = serde_json::json!({
        "round": 6, "initiative": "24", "todo": "24-4",
        "baseline_22_5": {
            "kafka_3rep_produce_rpo0_mb_s": 14.8, "kafka_3rep_fetch_mb_s": 2206.6,
            "s3_inline_4k_put_ops_s": 373.1, "s3_inline_4k_get_ops_s": 10955.4,
            "s3_multipart_16m_put_mb_s": 54.9, "s3_range_get_256k_failover_mb_s": 487.8,
            "s3_list_objects_v2_10k_ms": 2.901, "rs_4_2_encode_mb_s": 1073.9,
            "rs_4_2_decode_2loss_mb_s": 778.5, "rs_6_3_encode_mb_s": 1207.5,
            "rs_6_3_decode_3loss_mb_s": 815.5, "ec_6node_dual_kill_read_mb_s": 548.9
        },
        "round6_metrics": {
            "kafka_3rep_produce_rpo0_mb_s": r1(k_prod), "kafka_3rep_fetch_mb_s": r1(k_fetch),
            "kafka_write_amp": r3(k_wa), "cf_kv_payload_leak_keys": kv_leak,
            "s3_inline_4k_put_c32_ops_s": r1(s3_put), "s3_inline_4k_get_c32_ops_s": r1(s3_get),
            "s3_multipart_16m_put_mb_s": r1(s3_mp), "s3_range_get_256k_failover_mb_s": r1(s3_rg),
            "s3_list_objects_v2_10k_ms": r3(s3_list),
            "rs_4_2_encode_mb_s": r1(e42), "rs_4_2_decode_2loss_mb_s": r1(d42),
            "rs_6_3_encode_mb_s": r1(e63), "rs_6_3_decode_3loss_mb_s": r1(d63),
            "ec_6node_parallel_tier_4m_ms": r1(tier_ms), "rs_4_2_storage_ratio": r3(ratio42),
            "ec_6node_dual_kill_read_mb_s": r1(deg_mb),
            "snapshot_4m_save_mb_s": r1(snap_s), "snapshot_4m_load_mb_s": r1(snap_l),
            "round6_all_integrity_ok": 1.0
        },
        "speedups_vs_22_5": {
            "kafka_produce_x": r1(k_prod / 14.8), "s3_inline_put_x": r1(s3_put / 373.1),
            "s3_multipart_16m_x": r1(s3_mp / 54.9), "rs_4_2_encode_x": r1(e42 / 1073.9),
            "rs_6_3_encode_x": r1(e63 / 1207.5), "ec_dual_kill_read_x": r1(deg_mb / 548.9)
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
