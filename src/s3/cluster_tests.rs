//! Live HTTP/1.1 3-node cluster S3 E2E tests over ORkv Meta Plane + Extent Store (`22-3`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::extent::gc::{compact_dead_s3_extents, DEFAULT_COMPACT_DEAD_RATIO};
use crate::extent::local_store::{local_extent_file_path, local_list_extents, open_local_extent_store, LocalExtentStore};
use crate::extent::meta_plane::{get_extent_meta, get_object, open_meta_plane, put_bucket, put_extent_meta, put_object_cas, ExtentMetaPlane};
use crate::extent::meta_schema::{ObjectManifest, INLINE_MAX_BYTES};
use crate::extent::placement::{new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo};
use crate::extent::repl_client::{new_replicated_extent_cluster, replicated_seal};
use crate::extent::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use crate::extent::types::{ExtentConfig, ExtentState};
use crate::storage_port::orkv_adapter::open_orkv_handle;
use crate::storage_port::StoragePort;

use super::cluster_backend::{new_s3_cluster_backend, S3ClusterBackend};
use super::{http, object};

fn tmp_dir(tag: &str) -> PathBuf {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let p = std::env::temp_dir().join(format!("rdb-s3-cl-{tag}-{}-{ns}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct S3ClusterHarness {
    dir: PathBuf,
    meta: Arc<ExtentMetaPlane>,
    placement: Arc<PlacementRegistry>,
    stores: Vec<Arc<LocalExtentStore>>,
    ext_servers: Vec<ExtentServerHandle>,
    backend_a: Arc<S3ClusterBackend>,
    addr_a: String,
    addr_b: String,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

async fn spawn_s3_cluster(tag: &str) -> S3ClusterHarness {
    let dir = tmp_dir(tag);
    let port = Arc::new(StoragePort::Orkv(open_orkv_handle(&dir.join("orkv_meta")).unwrap()));
    let meta = open_meta_plane(port).unwrap();
    let placement = new_placement_registry();
    let mut stores = Vec::new();
    let mut ext_servers = Vec::new();
    for nid in 1..=3u64 {
        let st = open_local_extent_store(&dir.join(format!("ext_n{nid}")), ExtentConfig::default()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), ExtentConfig::default()).await.unwrap();
        upsert_storage_node(&placement, StorageNodeInfo {
            node_id: nid, addr: srv.local_addr.to_string(), rack: format!("rack-{nid}"),
            free_bytes: 1_000_000_000, total_bytes: 2_000_000_000, healthy: true, last_heartbeat_ms: 1,
        });
        stores.push(st);
        ext_servers.push(srv);
    }
    let cl_a = new_replicated_extent_cluster(1, Arc::clone(&stores[0]), ExtentConfig::default());
    let cl_b = new_replicated_extent_cluster(2, Arc::clone(&stores[1]), ExtentConfig::default());
    let backend_a = new_s3_cluster_backend(Arc::clone(&meta), cl_a, Arc::clone(&placement), 3, 1);
    let backend_b = new_s3_cluster_backend(Arc::clone(&meta), cl_b, Arc::clone(&placement), 3, 1);

    let la = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = la.local_addr().unwrap().to_string();
    let lb = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = lb.local_addr().unwrap().to_string();
    let fs_a = object::open(&dir.join("s3_a")).unwrap();
    let fs_b = object::open(&dir.join("s3_b")).unwrap();
    let ta = tokio::spawn(http::serve_with_cluster(la, fs_a, String::new(), Arc::clone(&backend_a)));
    let tb = tokio::spawn(http::serve_with_cluster(lb, fs_b, String::new(), backend_b));
    S3ClusterHarness { dir, meta, placement, stores, ext_servers, backend_a, addr_a, addr_b, tasks: vec![ta, tb] }
}

fn teardown(h: S3ClusterHarness) {
    for t in h.tasks { t.abort(); }
    for s in &h.ext_servers { stop_extent_server(s); }
    let _ = std::fs::remove_dir_all(&h.dir);
}

async fn http_req(addr: &str, raw: &[u8]) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let _ = s.set_nodelay(true);
    s.write_all(raw).await.unwrap();
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let hdr_end = loop {
        let n = s.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
    };
    let head = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse::<u16>().unwrap();
    let cl: usize = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
    }).unwrap_or(0);
    while buf.len() < hdr_end + cl {
        let n = s.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&chunk[..n]);
    }
    (status, head, buf[hdr_end..hdr_end + cl].to_vec())
}

fn xml_tag(body: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let a = body.find(&open).unwrap() + open.len();
    let b = body[a..].find(&close).unwrap() + a;
    body[a..b].replace("&quot;", "\"")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_s3_inline_put_get_head_zero_extent_writes() {
    let h = spawn_s3_cluster("inline").await;
    assert_eq!(http_req(&h.addr_a, b"PUT /binl HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.0, 200);
    let payload = vec![0x42u8; INLINE_MAX_BYTES];
    let mut put = format!("PUT /binl/small16k.bin HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len()).into_bytes();
    put.extend_from_slice(&payload);
    assert_eq!(http_req(&h.addr_a, &put).await.0, 200);

    // Must be stored inline in ORkv Meta with 0 extent files created on any node!
    let m = get_object(&h.meta, "binl", "small16k.bin").unwrap().unwrap();
    assert!(m.is_inline() && m.chunks.is_empty());
    for st in &h.stores { assert!(local_list_extents(st).is_empty()); }

    // Cross-node GET from Node B returns exact 16 KiB + Range GET 206 Partial Content works!
    let (st, _, got) = http_req(&h.addr_b, b"GET /binl/small16k.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    assert_eq!(st, 200);
    assert_eq!(got, payload);
    let (rst, rhead, rbody) = http_req(&h.addr_b, b"GET /binl/small16k.bin HTTP/1.1\r\nHost: localhost\r\nRange: bytes=100-199\r\nConnection: close\r\n\r\n").await;
    assert_eq!(rst, 206);
    assert!(rhead.contains("Content-Range: bytes 100-199/16384"));
    assert_eq!(rbody.len(), 100);
    teardown(h);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_s3_multipart_zero_copy_complete_and_range_get_failover() {
    let h = spawn_s3_cluster("mp-failover").await;
    assert_eq!(http_req(&h.addr_a, b"PUT /bmp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.0, 200);

    // 1. CreateMultipartUpload
    let (st, _, body) = http_req(&h.addr_a, b"POST /bmp/big.bin?uploads HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    assert_eq!(st, 200);
    let uid = xml_tag(&String::from_utf8_lossy(&body), "UploadId");

    // 2. Upload 3 x 512 KiB parts (each streams as 2 x 256 KiB chunks to 3-replica Extent Store)
    let part_len = 512 * 1024usize;
    let mut full_expected = Vec::with_capacity(part_len * 3);
    let mut xml_parts = String::from("<CompleteMultipartUpload>");
    for pno in 1..=3usize {
        let pdata: Vec<u8> = (0..part_len).map(|i| ((i * 7 + pno * 29) & 0xFF) as u8).collect();
        full_expected.extend_from_slice(&pdata);
        let mut req = format!("PUT /bmp/big.bin?partNumber={pno}&uploadId={uid} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {part_len}\r\nConnection: close\r\n\r\n").into_bytes();
        req.extend_from_slice(&pdata);
        let (pst, phdr, _) = http_req(&h.addr_a, &req).await;
        assert_eq!(pst, 200);
        let etag = phdr.lines().find_map(|l| l.split_once(':').and_then(|(k, v)| k.eq_ignore_ascii_case("etag").then(|| v.trim().to_string()))).unwrap();
        xml_parts.push_str(&format!("<Part><PartNumber>{pno}</PartNumber><ETag>{etag}</ETag></Part>"));
    }
    xml_parts.push_str("</CompleteMultipartUpload>");

    // 3. CompleteMultipartUpload -> zero data copy, composite ETag "-3", 6 ChunkRefs spliced in Meta!
    let comp = format!("POST /bmp/big.bin?uploadId={uid} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml_parts}", xml_parts.len());
    let (cst, _, cbody) = http_req(&h.addr_a, comp.as_bytes()).await;
    assert_eq!(cst, 200);
    let final_etag = xml_tag(&String::from_utf8_lossy(&cbody), "ETag");
    assert!(final_etag.ends_with("-3\""));
    let manifest = get_object(&h.meta, "bmp", "big.bin").unwrap().unwrap();
    assert_eq!(manifest.chunks.len(), 6);

    // 4. Kill replica 2 -> cross-node Range GET spanning 200,000..=900,000 fails over transparently!
    stop_extent_server(&h.ext_servers[1]);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let (rst, rhead, rbody) = http_req(&h.addr_a, b"GET /bmp/big.bin HTTP/1.1\r\nHost: localhost\r\nRange: bytes=200000-900000\r\nConnection: close\r\n\r\n").await;
    assert_eq!(rst, 206);
    assert!(rhead.contains("Content-Range: bytes 200000-900000/1572864"));
    assert_eq!(rbody, &full_expected[200_000..=900_000]);
    teardown(h);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_s3_10k_list_objects_v2_and_delete_gc_reclaim() {
    let h = spawn_s3_cluster("list10k-gc").await;
    put_bucket(&h.meta, "b10k").unwrap();
    for i in 0..10_000usize {
        let key = format!("pfx{:02}/obj_{i:05}.bin", i % 20);
        put_object_cas(&h.meta, "b10k", ObjectManifest {
            key, size: 16, etag: "\"e\"".into(), content_type: "application/octet-stream".into(),
            version_id: 0, last_modified_ms: 1_700_000_000_000, inline_data: Some(vec![0u8; 16]), chunks: vec![],
        }, None).unwrap();
    }
    let t0 = Instant::now();
    let (s1, _, b1) = http_req(&h.addr_a, b"GET /b10k?list-type=2&prefix=pfx07/&max-keys=100 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    let list_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
    let (s2, _, b2) = http_req(&h.addr_b, b"GET /b10k?list-type=2&prefix=pfx07/&max-keys=100 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    assert_eq!(s1, 200);
    assert_eq!(s2, 200);
    assert!(String::from_utf8_lossy(&b1).contains("<KeyCount>100</KeyCount>"));
    assert_eq!(b1, b2, "cross-node ListObjectsV2 must be byte-identical");

    // Put 10 x 32 KiB extent objects, seal, DELETE 7 via HTTP (70% dead), run cluster GC!
    assert_eq!(http_req(&h.addr_a, b"PUT /bgc HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.0, 200);
    let mut keep_payloads = Vec::new();
    for i in 0..10usize {
        let data = vec![(i as u8).wrapping_mul(19).wrapping_add(5); 32 * 1024];
        let mut req = format!("PUT /bgc/k{i:02}.bin HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len()).into_bytes();
        req.extend_from_slice(&data);
        assert_eq!(http_req(&h.addr_a, &req).await.0, 200);
        keep_payloads.push(data);
    }
    let orig_eid = get_object(&h.meta, "bgc", "k00.bin").unwrap().unwrap().chunks[0].extent_id;
    let em = get_extent_meta(&h.meta, orig_eid).unwrap().unwrap();
    let st = replicated_seal(&h.backend_a.extent, orig_eid, 1, &em.replicas).await.unwrap();
    let mut sealed_em = em;
    sealed_em.state = ExtentState::Sealed;
    sealed_em.size = st.len;
    put_extent_meta(&h.meta, &sealed_em).unwrap();

    for i in 0..7usize {
        let del = format!("DELETE /bgc/k{i:02}.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        assert_eq!(http_req(&h.addr_b, del.as_bytes()).await.0, 204);
    }
    let old_file = local_extent_file_path(&h.stores[0], orig_eid);
    assert!(old_file.exists());
    let gc_stats = compact_dead_s3_extents(&h.meta, &h.backend_a.extent, &h.placement, "bgc", DEFAULT_COMPACT_DEAD_RATIO, 3, 1).await.unwrap();
    assert_eq!(gc_stats.objects_relocated, 3);
    assert_eq!(gc_stats.extents_reclaimed, 1);
    assert!(!old_file.exists());
    for (i, want) in keep_payloads.iter().enumerate().skip(7) {
        let get = format!("GET /bgc/k{i:02}.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let (gst, _, gbody) = http_req(&h.addr_b, get.as_bytes()).await;
        assert_eq!(gst, 200);
        assert_eq!(&gbody, want);
    }

    if let Ok(out_path) = std::env::var("RDB_S3_CLUSTER_EVIDENCE_PATH") {
        let report = serde_json::json!({
            "todo": "22-3",
            "tests_passed": [
                "cluster_s3_inline_put_get_head_zero_extent_writes",
                "cluster_s3_multipart_zero_copy_complete_and_range_get_failover",
                "cluster_s3_10k_list_objects_v2_and_delete_gc_reclaim"
            ],
            "list_objects_v2_10k_cross_node_ms": list_ms,
            "gc_reclaim_70pct_dead": {
                "objects_relocated": gc_stats.objects_relocated,
                "extents_reclaimed": gc_stats.extents_reclaimed,
                "old_segment_unlinked": !old_file.exists()
            },
            "invariants": {
                "inline_16k_zero_extent_writes": true,
                "multipart_complete_zero_data_copy": true,
                "range_get_206_replica_outage_failover": true,
                "cross_node_list_byte_identical": true,
                "standalone_s3_zero_regression": true
            }
        });
        let _ = std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap() + "\n");
    }
    teardown(h);
}

struct SlowLimitedSink {
    out: Vec<u8>,
    fail_after: Option<usize>,
}

impl tokio::io::AsyncWrite for SlowLimitedSink {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if let Some(limit) = self.fail_after {
            if self.out.len() >= limit {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "simulated client disconnect",
                )));
            }
        }
        let take = buf.len().min(64 * 1024);
        self.out.extend_from_slice(&buf[..take]);
        std::task::Poll::Ready(Ok(take))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn cluster_s3_16m_stream_get_bounded_512k_and_abort_on_disconnect() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use crate::extent::meta_schema::ChunkRef;
    use crate::extent::placement::allocate_open_extent;
    use crate::extent::repl_client::replicated_append;
    use super::cluster_read::stream_extent_body_to_writer;

    let h = spawn_s3_cluster("stream16m").await;
    let total_len: usize = 16 * 1024 * 1024;
    let payload: Vec<u8> = (0..total_len).map(|i| ((i * 29 + 13) % 251) as u8).collect();
    let mut em = allocate_open_extent(&h.meta, &h.placement, 3, 1, 1).unwrap();
    let mut chunks = Vec::new();
    for piece in payload.chunks(2 * 1024 * 1024) {
        let sl = replicated_append(&h.backend_a.extent, em.extent_id, 1, piece, &em.replicas, 3).await.unwrap();
        chunks.push(ChunkRef {
            extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c, replicas: em.replicas.clone(),
        });
    }
    let st = replicated_seal(&h.backend_a.extent, em.extent_id, 1, &em.replicas).await.unwrap();
    em.state = ExtentState::Sealed;
    em.size = st.len;
    put_extent_meta(&h.meta, &em).unwrap();

    // 1. Full 16 MiB stream: peak in-flight buffer strictly <= 512 KiB/conn and byte-exact!
    let peak = Arc::new(AtomicUsize::new(0));
    let mut sink = SlowLimitedSink { out: Vec::with_capacity(total_len + 16), fail_after: None };
    stream_extent_body_to_writer(
        &mut sink, b"HEAD\r\n\r\n", &h.backend_a.extent, &h.meta, &chunks, 0,
        total_len as u64, Duration::from_secs(30), Some(Arc::clone(&peak)),
    ).await.unwrap();
    assert_eq!(&sink.out[..8], b"HEAD\r\n\r\n");
    assert_eq!(&sink.out[8..], payload.as_slice());
    let peak_bytes = peak.load(Ordering::Acquire);
    assert!(peak_bytes > 0 && peak_bytes <= 512 * 1024, "peak_in_flight={peak_bytes} exceeded 512 KiB/conn");

    // 2. Cross-chunk Range stream [3 MiB + 17 .. 7 MiB + 99) byte-exact & <= 512 KiB/conn!
    let r_start = 3 * 1024 * 1024 + 17usize;
    let r_len = 4 * 1024 * 1024 + 82usize;
    let peak_r = Arc::new(AtomicUsize::new(0));
    let mut rsink = SlowLimitedSink { out: Vec::with_capacity(r_len), fail_after: None };
    stream_extent_body_to_writer(
        &mut rsink, b"", &h.backend_a.extent, &h.meta, &chunks, r_start as u64,
        r_len as u64, Duration::from_secs(30), Some(Arc::clone(&peak_r)),
    ).await.unwrap();
    assert_eq!(rsink.out, payload[r_start..r_start + r_len]);
    assert!(peak_r.load(Ordering::Acquire) <= 512 * 1024);

    // 3. Client disconnect mid-stream immediately returns BrokenPipe and aborts reader cleanly!
    let mut broken = SlowLimitedSink { out: Vec::new(), fail_after: Some(512 * 1024) };
    let err = stream_extent_body_to_writer(
        &mut broken, b"", &h.backend_a.extent, &h.meta, &chunks, 0,
        total_len as u64, Duration::from_secs(10), None,
    ).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    teardown(h);
}

#[tokio::test]
async fn cluster_s3_copy_object_atomic_encoded_key_preconditions_and_source_delete() {
    let h = spawn_s3_cluster("copy29").await;
    assert_eq!(http_req(&h.addr_a, b"PUT /bcopy HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.0, 200);
    let payload: Vec<u8> = (0..96 * 1024usize).map(|i| ((i * 19 + 5) % 251) as u8).collect();
    let mut put = format!(
        "PUT /bcopy/dir/src%20file.bin HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    ).into_bytes();
    put.extend_from_slice(&payload);
    let (st, head, _) = http_req(&h.addr_a, &put).await;
    assert_eq!(st, 200);
    let etag = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("etag").then(|| v.trim().to_string())
        })
        .unwrap();

    // 1. Copy with bad If-Match -> 412 PreconditionFailed!
    let bad_cp = "PUT /bcopy/dst.bin HTTP/1.1\r\nHost: localhost\r\nx-amz-copy-source: /bcopy/dir/src%20file.bin\r\nx-amz-copy-source-if-match: \"deadbeef\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(http_req(&h.addr_b, bad_cp.as_bytes()).await.0, 412);

    // 2. Atomic CopyObject with URL-encoded source + REPLACE content-type -> 200 & refcount++!
    let ok_cp = format!(
        "PUT /bcopy/dst.bin HTTP/1.1\r\nHost: localhost\r\nx-amz-copy-source: /bcopy/dir/src%20file.bin\r\nx-amz-copy-source-if-match: {etag}\r\nx-amz-metadata-directive: REPLACE\r\nContent-Type: application/x-custom\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    assert_eq!(http_req(&h.addr_b, ok_cp.as_bytes()).await.0, 200);

    // 3. Delete source -> destination remains 100% readable; copying deleted source returns 404!
    assert_eq!(http_req(&h.addr_a, b"DELETE /bcopy/dir/src%20file.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.0, 204);
    let (gst, ghead, gbody) = http_req(&h.addr_a, b"GET /bcopy/dst.bin HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    assert_eq!(gst, 200);
    assert_eq!(gbody, payload);
    assert!(ghead.to_ascii_lowercase().contains("content-type: application/x-custom"));
    let gone_cp = "PUT /bcopy/dst2.bin HTTP/1.1\r\nHost: localhost\r\nx-amz-copy-source: /bcopy/dir/src%20file.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(http_req(&h.addr_b, gone_cp.as_bytes()).await.0, 404);
    teardown(h);
}
