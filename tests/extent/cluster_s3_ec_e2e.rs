//! 6-node real HTTP/1.1 cluster S3 + RS(4,2) cold EC dual-kill + GC compaction E2E (`25-1`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rdb::extent::{
    erasure::EcScheme,
    gc::{compact_dead_s3_extents, drain_orphan_gc_queue, DEFAULT_COMPACT_DEAD_RATIO},
    local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore},
    meta_plane::{
        get_extent_meta, list_extent_metas, open_meta_plane, put_extent_meta, ExtentMetaPlane,
    },
    placement::{
        mark_node_health, new_placement_registry, upsert_storage_node, PlacementRegistry,
        StorageNodeInfo,
    },
    repl_client::{new_replicated_extent_cluster, replicated_seal, ReplicatedExtentCluster},
    repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle},
    tiering::{tier_cold_sealed_extents, TieringPolicy},
    types::{ExtentConfig, ExtentState, SyncMode},
};
use rdb::s3::{cluster_backend::new_s3_cluster_backend, http::serve_with_cluster, object};
use rdb::storage_port::open_orkv_port;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct S3Rig {
    _root: TempDir,
    node_dirs: Vec<std::path::PathBuf>,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<Option<ExtentServerHandle>>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    registry: Arc<PlacementRegistry>,
}

async fn boot_s3_rig(nodes: usize) -> S3Rig {
    let root = tempfile::tempdir().expect("tempdir");
    let port = Arc::new(open_orkv_port(&root.path().join("orkv-meta")).expect("orkv"));
    let meta = open_meta_plane(port).expect("meta");
    let registry = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full,
        lz4_enabled: false,
        segment_max_bytes: 64 * 1024 * 1024,
        ..ExtentConfig::default()
    };
    let (mut node_dirs, mut stores, mut servers) = (Vec::new(), Vec::new(), Vec::new());
    for i in 1..=nodes {
        let dir = root.path().join(format!("node-{i}"));
        let st = open_local_extent_store(&dir, cfg.clone()).expect("local store");
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.expect("srv");
        upsert_storage_node(&registry, StorageNodeInfo {
            node_id: i as u64,
            addr: srv.local_addr.to_string(),
            rack: format!("rack-{i}"),
            free_bytes: 64 << 30,
            total_bytes: 64 << 30,
            healthy: true,
            last_heartbeat_ms: 1,
        });
        node_dirs.push(dir);
        stores.push(st);
        servers.push(Some(srv));
    }
    let clusters = (0..nodes)
        .map(|i| new_replicated_extent_cluster((i + 1) as u64, Arc::clone(&stores[i]), cfg.clone()))
        .collect();
    S3Rig { _root: root, node_dirs, stores, servers, clusters, meta, registry }
}

fn stop_all_nodes(rig: S3Rig) {
    for s in rig.servers.into_iter().flatten() {
        stop_extent_server(&s);
    }
}

fn sum_ext_bytes(dirs: &[std::path::PathBuf]) -> u64 {
    dirs.iter().map(|d| dir_ext_bytes(d)).sum()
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

async fn http_raw(addr: &str, raw: &[u8]) -> (u16, String, Vec<u8>) {
    let mut sock = TcpStream::connect(addr).await.expect("connect s3");
    let _ = sock.set_nodelay(true);
    sock.write_all(raw).await.expect("write req");
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let hdr_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = sock.read(&mut tmp).await.expect("read hdr");
        assert!(n > 0, "EOF before HTTP headers");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
    let status = head.split_whitespace().nth(1).expect("status").parse::<u16>().expect("u16");
    let mut clen = 0usize;
    let is_head = raw.starts_with(b"HEAD ");
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                clen = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let bs = hdr_end + 4;
    if is_head {
        return (status, head, Vec::new());
    }
    while buf.len() < bs + clen {
        let n = sock.read(&mut tmp).await.expect("read body");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    (status, head, buf[bs..buf.len().min(bs + clen)].to_vec())
}

async fn http_req(addr: &str, method: &str, path: &str, extra: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(body);
    http_raw(addr, &req).await
}

fn xml_tag(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let a = xml.find(&open).expect("open tag") + open.len();
    let b = xml[a..].find(&close).expect("close tag") + a;
    xml[a..b].to_string()
}

fn header_val(head: &str, name: &str) -> String {
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case(name) {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

#[tokio::test]
async fn e2e_s3_6node_inline_chunked_multipart_copy_cross_node_consistency() {
    let rig = boot_s3_rig(6).await;
    let be_a = new_s3_cluster_backend(
        Arc::clone(&rig.meta), Arc::clone(&rig.clusters[0]), Arc::clone(&rig.registry), 3, 1,
    );
    let be_b = new_s3_cluster_backend(
        Arc::clone(&rig.meta), Arc::clone(&rig.clusters[1]), Arc::clone(&rig.registry), 3, 1,
    );
    let (l_a, l_b) = (
        TcpListener::bind("127.0.0.1:0").await.expect("bind a"),
        TcpListener::bind("127.0.0.1:0").await.expect("bind b"),
    );
    let (addr_a, addr_b) = (l_a.local_addr().unwrap().to_string(), l_b.local_addr().unwrap().to_string());
    let (s_a, s_b) = (
        object::open(&rig._root.path().join("s3-a")).expect("s3-a"),
        object::open(&rig._root.path().join("s3-b")).expect("s3-b"),
    );
    let t_a = tokio::spawn(serve_with_cluster(l_a, s_a, String::new(), be_a));
    let t_b = tokio::spawn(serve_with_cluster(l_b, s_b, String::new(), be_b));

    // 1. Bucket + Inline 4 KiB PUT via node-A -> 0 Extent bytes, instant GET/HEAD on node-B.
    assert_eq!(http_req(&addr_a, "PUT", "/s3-e2e", "", &[]).await.0, 200);
    let inl_v1 = vec![0x42u8; 4096];
    let (c, h1, _) = http_req(&addr_a, "PUT", "/s3-e2e/inline.bin", "", &inl_v1).await;
    assert_eq!(c, 200);
    assert_eq!(sum_ext_bytes(&rig.node_dirs), 0, "Inline PUT must write 0 Extent bytes");
    let (cg, hg, bg) = http_req(&addr_b, "GET", "/s3-e2e/inline.bin", "", &[]).await;
    assert_eq!((cg, bg), (200, inl_v1));
    assert_eq!(header_val(&hg, "etag"), header_val(&h1, "etag"));
    assert_eq!(http_req(&addr_b, "HEAD", "/s3-e2e/inline.bin", "", &[]).await.0, 200);

    // 2. Transfer-Encoding: chunked PUT (96 KiB across 3 chunks) on node-A -> byte-exact on node-B.
    let chunked_body: Vec<u8> = (0..96 * 1024usize).map(|i| ((i * 29 + 5) % 251) as u8).collect();
    let mut raw_ch = b"PUT /s3-e2e/chunked.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for piece in chunked_body.chunks(32 * 1024) {
        raw_ch.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
        raw_ch.extend_from_slice(piece);
        raw_ch.extend_from_slice(b"\r\n");
    }
    raw_ch.extend_from_slice(b"0\r\n\r\n");
    assert_eq!(http_raw(&addr_a, &raw_ch).await.0, 200);
    let (cc, _, bc) = http_req(&addr_b, "GET", "/s3-e2e/chunked.bin", "", &[]).await;
    assert_eq!((cc, bc), (200, chunked_body));

    // 3. 3-Part Multipart (540 KiB) + zero-copy Complete + cross-part Range 206 on node-B.
    let (ic, _, ixml) = http_req(&addr_a, "POST", "/s3-e2e/mp.bin?uploads", "", &[]).await;
    assert_eq!(ic, 200);
    let uid = xml_tag(&String::from_utf8_lossy(&ixml), "UploadId");
    let plen = 180 * 1024usize;
    let parts: Vec<Vec<u8>> = (1..=3u8)
        .map(|p| (0..plen).map(|i| p.wrapping_mul(41).wrapping_add((i % 251) as u8)).collect())
        .collect();
    let mut cxml = String::from("<CompleteMultipartUpload>");
    for (idx, p) in parts.iter().enumerate() {
        let pno = idx + 1;
        let (pc, ph, _) = http_req(&addr_a, "PUT", &format!("/s3-e2e/mp.bin?partNumber={pno}&uploadId={uid}"), "", p).await;
        assert_eq!(pc, 200);
        cxml.push_str(&format!("<Part><PartNumber>{pno}</PartNumber><ETag>{}</ETag></Part>", header_val(&ph, "etag")));
    }
    cxml.push_str("</CompleteMultipartUpload>");
    let bytes_before_complete = sum_ext_bytes(&rig.node_dirs);
    assert_eq!(http_req(&addr_a, "POST", &format!("/s3-e2e/mp.bin?uploadId={uid}"), "", cxml.as_bytes()).await.0, 200);
    assert_eq!(sum_ext_bytes(&rig.node_dirs), bytes_before_complete, "Multipart Complete must be zero-copy");

    let mut full_mp = Vec::with_capacity(plen * 3);
    for p in &parts { full_mp.extend_from_slice(p); }
    let (r_start, r_end) = (plen - 8192, plen + 16384 - 1);
    let (rc, _, rb) = http_req(&addr_b, "GET", "/s3-e2e/mp.bin", &format!("Range: bytes={r_start}-{r_end}\r\n"), &[]).await;
    assert_eq!(rc, 206);
    assert_eq!(rb, &full_mp[r_start..=r_end]);

    // 4. Zero-copy CopyObject via node-B -> disk .ext bytes unchanged, byte-exact on node-A.
    let bytes_before_copy = sum_ext_bytes(&rig.node_dirs);
    let (cp_c, _, _) = http_req(&addr_b, "PUT", "/s3-e2e/mp-copy.bin", "x-amz-copy-source: /s3-e2e/mp.bin\r\n", &[]).await;
    assert_eq!(cp_c, 200);
    assert_eq!(sum_ext_bytes(&rig.node_dirs), bytes_before_copy, "CopyObject must be zero-copy");
    assert_eq!(http_req(&addr_a, "GET", "/s3-e2e/mp-copy.bin", "", &[]).await.2, full_mp);

    // 5. Cross-node overwrite & delete immediate consistency (no stale metadata cache).
    let inl_v2 = vec![0x99u8; 2048];
    assert_eq!(http_req(&addr_a, "PUT", "/s3-e2e/inline.bin", "", &inl_v2).await.0, 200);
    assert_eq!(http_req(&addr_b, "GET", "/s3-e2e/inline.bin", "", &[]).await.2, inl_v2);
    assert_eq!(http_req(&addr_b, "DELETE", "/s3-e2e/inline.bin", "", &[]).await.0, 204);
    assert_eq!(http_req(&addr_a, "GET", "/s3-e2e/inline.bin", "", &[]).await.0, 404);

    // 6. Batch POST /{bucket}?delete (DeleteObjects) removes multiple keys cleanly.
    let del_xml = b"<Delete><Object><Key>chunked.bin</Key></Object><Object><Key>mp-copy.bin</Key></Object></Delete>";
    let (dc, _, db) = http_req(&addr_a, "POST", "/s3-e2e?delete", "", del_xml).await;
    assert_eq!(dc, 200);
    let db_s = String::from_utf8_lossy(&db);
    assert!(db_s.contains("<Key>chunked.bin</Key>") && db_s.contains("<Key>mp-copy.bin</Key>"));
    assert_eq!(http_req(&addr_b, "GET", "/s3-e2e/chunked.bin", "", &[]).await.0, 404);
    assert_eq!(http_req(&addr_b, "GET", "/s3-e2e/mp-copy.bin", "", &[]).await.0, 404);

    t_a.abort();
    t_b.abort();
    stop_all_nodes(rig);
}

#[tokio::test]
async fn e2e_s3_6node_cold_rs4_2_dual_kill_range206_and_gc_compaction_cleanup() {
    // Part A: Cold RS(4,2) tiering + dual-node kill transparent HTTP Range 206 read.
    let mut rig = boot_s3_rig(6).await;
    let be = new_s3_cluster_backend(
        Arc::clone(&rig.meta), Arc::clone(&rig.clusters[0]), Arc::clone(&rig.registry), 3, 1,
    );
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().unwrap().to_string();
    let srv = tokio::spawn(serve_with_cluster(l, object::open(&rig._root.path().join("s3-ec")).unwrap(), String::new(), be));

    assert_eq!(http_req(&addr, "PUT", "/ec-bkt", "", &[]).await.0, 200);
    let mut objs = Vec::new();
    for i in 0..5u8 {
        let data: Vec<u8> = (0..64 * 1024usize).map(|j| ((j * 17 + i as usize * 53) % 251) as u8).collect();
        assert_eq!(http_req(&addr, "PUT", &format!("/ec-bkt/obj-{i}"), "", &data).await.0, 200);
        objs.push(data);
    }
    let mut em = list_extent_metas(&rig.meta).expect("list")[0].clone();
    let stat = replicated_seal(&rig.clusters[0], em.extent_id, 1, &em.replicas).await.expect("seal");
    em.state = ExtentState::Sealed;
    em.size = stat.len;
    put_extent_meta(&rig.meta, &em).expect("put");

    let policy = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 32 * 1024, stripe_bytes: 128 * 1024 };
    let tier = tier_cold_sealed_extents(&rig.clusters[0], &rig.meta, &rig.registry, policy).await.expect("tier");
    assert_eq!(tier.converted_extents, 1);
    assert!(tier.storage_ratio_after() <= 1.501);

    let ec_em = get_extent_meta(&rig.meta, em.extent_id).unwrap().unwrap();
    let shards = ec_em.ec_stripe.as_ref().unwrap().shard_extents.clone();
    let mut killed = Vec::new();
    for (_, tgt) in &shards {
        let idx = (tgt.node_id - 1) as usize;
        if idx != 0 && !killed.contains(&idx) {
            killed.push(idx);
            if killed.len() == 2 { break; }
        }
    }
    for &idx in &killed {
        if let Some(s) = rig.servers[idx].take() { stop_extent_server(&s); }
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (r0, r1) = (12_345usize, 61_000usize);
    let (rc, _, rb) = http_req(&addr, "GET", "/ec-bkt/obj-4", &format!("Range: bytes={r0}-{r1}\r\n"), &[]).await;
    assert_eq!(rc, 206);
    assert_eq!(rb, &objs[4][r0..=r1]);
    srv.abort();
    stop_all_nodes(rig);

    // Part B: High dead-ratio GC compaction on EC extent + 6/6 EC shard physical cleanup.
    let rig2 = boot_s3_rig(6).await;
    let be2 = new_s3_cluster_backend(
        Arc::clone(&rig2.meta), Arc::clone(&rig2.clusters[0]), Arc::clone(&rig2.registry), 3, 1,
    );
    let l2 = TcpListener::bind("127.0.0.1:0").await.expect("bind2");
    let addr2 = l2.local_addr().unwrap().to_string();
    let srv2 = tokio::spawn(serve_with_cluster(l2, object::open(&rig2._root.path().join("s3-gc")).unwrap(), String::new(), be2));

    assert_eq!(http_req(&addr2, "PUT", "/gc-bkt", "", &[]).await.0, 200);
    let dead_a: Vec<u8> = (0..180 * 1024usize).map(|j| ((j * 7) % 251) as u8).collect();
    let live_b: Vec<u8> = (0..90 * 1024usize).map(|j| ((j * 19 + 3) % 251) as u8).collect();
    assert_eq!(http_req(&addr2, "PUT", "/gc-bkt/dead-a", "", &dead_a).await.0, 200);
    assert_eq!(http_req(&addr2, "PUT", "/gc-bkt/live-b", "", &live_b).await.0, 200);

    let mut em2 = list_extent_metas(&rig2.meta).expect("list2")[0].clone();
    let st2 = replicated_seal(&rig2.clusters[0], em2.extent_id, 1, &em2.replicas).await.expect("seal2");
    em2.state = ExtentState::Sealed;
    em2.size = st2.len;
    put_extent_meta(&rig2.meta, &em2).expect("put2");
    let t2 = tier_cold_sealed_extents(&rig2.clusters[0], &rig2.meta, &rig2.registry, policy).await.expect("tier2");
    assert_eq!(t2.converted_extents, 1);
    let old_shards = get_extent_meta(&rig2.meta, em2.extent_id).unwrap().unwrap().ec_stripe.unwrap().shard_extents;

    assert_eq!(http_req(&addr2, "DELETE", "/gc-bkt/dead-a", "", &[]).await.0, 204);
    let gc = compact_dead_s3_extents(&rig2.meta, &rig2.clusters[0], &rig2.registry, "gc-bkt", DEFAULT_COMPACT_DEAD_RATIO, 3, 1)
        .await
        .expect("compact");
    let _ = drain_orphan_gc_queue(&rig2.meta, &rig2.clusters[0]).await.expect("drain");
    assert_eq!(gc.objects_relocated, 1);
    assert_eq!(gc.extents_reclaimed, 1);
    for (sh_eid, tgt) in &old_shards {
        let p = local_extent_file_path(&rig2.stores[(tgt.node_id - 1) as usize], *sh_eid);
        assert!(!p.exists(), "EC shard {} leaked on node {}", sh_eid, tgt.node_id);
    }
    let (lc, _, lb) = http_req(&addr2, "GET", "/gc-bkt/live-b", "", &[]).await;
    assert_eq!((lc, lb), (200, live_b));
    mark_node_health(&rig2.registry, 6, true);
    srv2.abort();
    stop_all_nodes(rig2);
}
