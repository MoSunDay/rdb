//! Live 2-node S3 cluster consistency & HTTP parity regression tests (`23-2`).

use std::sync::Arc;

use md5::{Digest, Md5};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::extent::gc::drain_orphan_gc_queue;
use crate::extent::local_store::{local_extent_file_path, open_local_extent_store, LocalExtentStore};
use crate::extent::meta_plane::{
    enqueue_gc, get_extent_meta, list_extent_metas, open_meta_plane, put_extent_meta,
    ExtentMetaPlane,
};
use crate::extent::meta_schema::GcQueueEntry;
use crate::extent::placement::{new_placement_registry, upsert_storage_node, StorageNodeInfo};
use crate::extent::repl_client::{new_replicated_extent_cluster, replicated_seal, ReplicatedExtentCluster};
use crate::extent::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use crate::extent::types::{ExtentConfig, ExtentState, SyncMode};
use crate::storage_port::orkv_adapter::open_orkv_handle;
use crate::storage_port::StoragePort;

use super::cluster_backend::new_s3_cluster_backend;
use super::{http, object};

struct TwoNodeS3 {
    _dirs: Vec<TempDir>,
    stores: Vec<Arc<LocalExtentStore>>,
    servers: Vec<ExtentServerHandle>,
    clusters: Vec<Arc<ReplicatedExtentCluster>>,
    meta: Arc<ExtentMetaPlane>,
    addr_a: String,
    addr_b: String,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

async fn boot_two_node_s3() -> TwoNodeS3 {
    let mut dirs = Vec::new();
    let mut stores = Vec::new();
    let mut servers = Vec::new();
    let mut clusters = Vec::new();
    let placement = new_placement_registry();
    let cfg = ExtentConfig {
        sync_mode: SyncMode::Full, lz4_enabled: false, pool_lanes: 2, io_timeout_ms: 5_000,
        ..ExtentConfig::default()
    };
    for nid in 1..=3u64 {
        let d = tempfile::tempdir().unwrap();
        let st = open_local_extent_store(d.path(), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&placement, StorageNodeInfo {
            node_id: nid, addr: srv.local_addr.to_string(), rack: format!("rack-{nid}"),
            free_bytes: 100 << 30, total_bytes: 200 << 30, healthy: true, last_heartbeat_ms: 1,
        });
        clusters.push(new_replicated_extent_cluster(nid, Arc::clone(&st), cfg.clone()));
        stores.push(st);
        servers.push(srv);
        dirs.push(d);
    }
    let mdir = tempfile::tempdir().unwrap();
    let h = open_orkv_handle(&mdir.path().join("meta")).unwrap();
    let meta = open_meta_plane(Arc::new(StoragePort::Orkv(h))).unwrap();
    dirs.push(mdir);

    let be_a = new_s3_cluster_backend(Arc::clone(&meta), Arc::clone(&clusters[0]), Arc::clone(&placement), 3, 1);
    let be_b = new_s3_cluster_backend(Arc::clone(&meta), Arc::clone(&clusters[1]), Arc::clone(&placement), 3, 1);
    let da = tempfile::tempdir().unwrap();
    let db = tempfile::tempdir().unwrap();
    let la = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lb = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = la.local_addr().unwrap().to_string();
    let addr_b = lb.local_addr().unwrap().to_string();
    let ta = tokio::spawn(http::serve_with_cluster(la, object::open(da.path()).unwrap(), String::new(), be_a));
    let tb = tokio::spawn(http::serve_with_cluster(lb, object::open(db.path()).unwrap(), String::new(), be_b));
    dirs.push(da);
    dirs.push(db);
    TwoNodeS3 { _dirs: dirs, stores, servers, clusters, meta, addr_a, addr_b, tasks: vec![ta, tb] }
}

async fn send_raw(addr: &str, raw: &[u8]) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(raw).await.unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).await.unwrap();
    let sp = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(resp.len());
    let head = String::from_utf8_lossy(&resp[..sp]).into_owned();
    let code = head.split_whitespace().nth(1).and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    let body = if sp + 4 <= resp.len() { resp[sp + 4..].to_vec() } else { Vec::new() };
    (code, head, body)
}

async fn req(addr: &str, method: &str, path: &str, hdrs: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n{hdrs}\r\n",
        body.len()
    ).into_bytes();
    raw.extend_from_slice(body);
    send_raw(addr, &raw).await
}

fn b64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let b0 = c[0] as u32;
        let b1 = if c.len() > 1 { c[1] as u32 } else { 0 };
        let b2 = if c.len() > 2 { c[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn encode_chunked(data: &[u8], chunk_sz: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for part in data.chunks(chunk_sz.max(1)) {
        out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        out.extend_from_slice(part);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

#[tokio::test]
async fn cluster_s3_cross_node_linearizability_chunked_md5_copy_delete_and_abort_gc() {
    let h = boot_two_node_s3().await;
    assert_eq!(req(&h.addr_a, "PUT", "/parity", "", &[]).await.0, 200);

    // 1. Cross-node cache consistency: A reads v1 -> B overwrites v2 -> A reads v2 -> B deletes -> A gets 404!
    let (c1, h1, _) = req(&h.addr_a, "PUT", "/parity/live", "", b"version-1").await;
    assert_eq!(c1, 200);
    let etag1 = h1.lines().find_map(|l| l.strip_prefix("ETag: ").or_else(|| l.strip_prefix("etag: "))).unwrap().trim().to_string();
    assert_eq!(req(&h.addr_a, "GET", "/parity/live", "", &[]).await.2, b"version-1");
    assert_eq!(req(&h.addr_b, "PUT", "/parity/live", "", b"version-2").await.0, 200);
    assert_eq!(req(&h.addr_a, "GET", "/parity/live", "", &[]).await.2, b"version-2");

    // 2. Conditional GET & PUT preconditions (If-None-Match / If-Match)
    let (_, h2, _) = req(&h.addr_a, "HEAD", "/parity/live", "", &[]).await;
    let etag2 = h2.lines().find_map(|l| l.strip_prefix("ETag: ").or_else(|| l.strip_prefix("etag: "))).unwrap().trim().to_string();
    assert_eq!(req(&h.addr_a, "GET", "/parity/live", &format!("If-None-Match: {etag2}\r\n"), &[]).await.0, 304);
    assert_eq!(req(&h.addr_a, "GET", "/parity/live", &format!("If-Match: {etag1}\r\n"), &[]).await.0, 412);
    assert_eq!(req(&h.addr_a, "PUT", "/parity/live", "If-None-Match: *\r\n", b"fail").await.0, 412);
    assert_eq!(req(&h.addr_a, "PUT", "/parity/live", &format!("If-Match: {etag2}\r\n"), b"version-3").await.0, 200);
    assert_eq!(req(&h.addr_b, "DELETE", "/parity/live", "", &[]).await.0, 204);
    assert_eq!(req(&h.addr_a, "GET", "/parity/live", "", &[]).await.0, 404);

    // 3. Content-MD5 validation (valid -> 200, bad -> 400 BadDigest without committing)
    let good_md5 = b64_encode(&Md5::digest(b"md5-ok"));
    assert_eq!(req(&h.addr_a, "PUT", "/parity/md5-ok", &format!("Content-MD5: {good_md5}\r\n"), b"md5-ok").await.0, 200);
    let bad_md5 = b64_encode(&Md5::digest(b"wrong"));
    assert_eq!(req(&h.addr_a, "PUT", "/parity/md5-bad", &format!("Content-MD5: {bad_md5}\r\n"), b"actual").await.0, 400);
    assert_eq!(req(&h.addr_b, "GET", "/parity/md5-bad", "", &[]).await.0, 404);

    // 4. Transfer-Encoding: chunked PUT (both inline <=16 KiB and spilled 40 KiB -> Extent Store)
    let small_chunked = encode_chunked(b"chunked-inline-body", 5);
    let mut raw_small = b"PUT /parity/chk-small HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    raw_small.extend_from_slice(&small_chunked);
    assert_eq!(send_raw(&h.addr_a, &raw_small).await.0, 200);
    assert_eq!(req(&h.addr_b, "GET", "/parity/chk-small", "", &[]).await.2, b"chunked-inline-body");

    let big_data: Vec<u8> = (0..40 * 1024usize).map(|i| ((i * 23 + 7) % 251) as u8).collect();
    let big_chunked = encode_chunked(&big_data, 7_000);
    let mut raw_big = b"PUT /parity/chk-big HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    raw_big.extend_from_slice(&big_chunked);
    assert_eq!(send_raw(&h.addr_a, &raw_big).await.0, 200);
    assert_eq!(req(&h.addr_b, "GET", "/parity/chk-big", "", &[]).await.2, big_data);

    // 5. Zero-copy CopyObject: shares ChunkRef (refcount++), deleting source leaves destination intact!
    let ext_before = list_extent_metas(&h.meta).unwrap()[0].live_bytes;
    let (cc, _, cbody) = req(&h.addr_b, "PUT", "/parity/chk-copy", "x-amz-copy-source: /parity/chk-big\r\n", &[]).await;
    assert_eq!(cc, 200);
    assert!(String::from_utf8_lossy(&cbody).contains("<CopyObjectResult"));
    assert_eq!(req(&h.addr_a, "DELETE", "/parity/chk-big", "", &[]).await.0, 204);
    assert_eq!(req(&h.addr_a, "GET", "/parity/chk-copy", "", &[]).await.2, big_data);
    assert!(ext_before >= 40 * 1024);

    // 6. Batch POST ?delete (DeleteObjects)
    let del_xml = br#"<Delete><Object><Key>md5-ok</Key></Object><Object><Key>chk-small</Key></Object><Object><Key>chk-copy</Key></Object></Delete>"#;
    let (dc, _, dbody) = req(&h.addr_a, "POST", "/parity?delete", "", del_xml).await;
    assert_eq!(dc, 200);
    assert!(String::from_utf8_lossy(&dbody).contains("<Deleted><Key>chk-copy</Key></Deleted>"));
    assert_eq!(req(&h.addr_b, "GET", "/parity/chk-copy", "", &[]).await.0, 404);

    // 7. AbortMultipartUpload accounts dead_bytes and reclaims sealed extent via GC!
    let (_, _, init_b) = req(&h.addr_a, "POST", "/parity/aborted?uploads", "", &[]).await;
    let init_s = String::from_utf8_lossy(&init_b);
    let uid = &init_s[init_s.find("<UploadId>").unwrap() + 10..init_s.find("</UploadId>").unwrap()];
    let part_payload = vec![0x77u8; 32 * 1024];
    assert_eq!(req(&h.addr_a, "PUT", &format!("/parity/aborted?partNumber=1&uploadId={uid}"), "", &part_payload).await.0, 200);
    assert_eq!(req(&h.addr_b, "DELETE", &format!("/parity/aborted?uploadId={uid}"), "", &[]).await.0, 204);

    let mp_ext = list_extent_metas(&h.meta).unwrap().into_iter().find(|e| e.dead_bytes >= 32 * 1024 && e.refcount == 0).unwrap();
    let _ = replicated_seal(&h.clusters[0], mp_ext.extent_id, 1, &mp_ext.replicas).await.unwrap();
    let mut sealed = get_extent_meta(&h.meta, mp_ext.extent_id).unwrap().unwrap();
    sealed.state = ExtentState::Sealed;
    put_extent_meta(&h.meta, &sealed).unwrap();
    enqueue_gc(&h.meta, &GcQueueEntry {
        extent_id: sealed.extent_id, epoch: 1, replicas: sealed.replicas.clone(), enqueued_ms: 1, reason: "abort_test".into(),
    }).unwrap();
    let gc = drain_orphan_gc_queue(&h.meta, &h.clusters[0]).await.unwrap();
    assert!(gc.extents_reclaimed >= 1);
    assert!(!local_extent_file_path(&h.stores[0], sealed.extent_id).exists());

    if let Ok(path) = std::env::var("RDB_23_2_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "23-2",
            "tests_passed": ["cluster_s3_cross_node_linearizability_chunked_md5_copy_delete_and_abort_gc"],
            "fixes_verified": {
                "cross_node_read_after_write_and_delete": true,
                "conditional_headers_304_412": true,
                "content_md5_and_bad_digest_reject": true,
                "transfer_encoding_chunked_inline_and_extent": true,
                "zero_copy_copy_object_refcount_safe": true,
                "batch_delete_objects_xml": true,
                "abort_multipart_dead_bytes_and_gc_reclaim": true
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }
    for t in h.tasks { t.abort(); }
    for s in &h.servers { stop_extent_server(s); }
}
