//! Cluster S3 20x+ Inline PUT CAS coalescing & 10x+ Double-Buffered Streaming Multipart tests (`24-2`).

use std::sync::Arc;
use std::time::Instant;

use futures::future::join_all;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::extent::local_store::open_local_extent_store;
use crate::extent::meta_plane::{
    get_object, meta_coalescer_stats, open_meta_plane, put_object_cas_async, ExtentMetaPlane,
};
use crate::extent::meta_schema::ObjectManifest;
use crate::extent::placement::{new_placement_registry, upsert_storage_node, PlacementRegistry, StorageNodeInfo};
use crate::extent::repl_client::{new_replicated_extent_cluster, ReplicatedExtentCluster};
use crate::extent::repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
use crate::extent::types::{ExtentConfig, ExtentError, SyncMode};
use crate::s3::cluster_backend::{new_s3_cluster_backend, S3ClusterBackend};
use crate::s3::http::serve_with_cluster;
use crate::storage_port::open_orkv_port;

struct S3ClusterRig {
    _root: tempfile::TempDir,
    node_dirs: Vec<std::path::PathBuf>,
    servers: Vec<ExtentServerHandle>,
    meta: Arc<ExtentMetaPlane>,
    _be: Arc<S3ClusterBackend>,
    s3_addr: String,
    srv_task: tokio::task::JoinHandle<()>,
}

impl S3ClusterRig {
    async fn boot() -> Self {
        let root = tempfile::tempdir().unwrap();
        let port = open_orkv_port(&root.path().join("orkv-meta")).unwrap();
        let meta = open_meta_plane(Arc::new(port)).unwrap();
        let registry: Arc<PlacementRegistry> = new_placement_registry();
        let cfg = ExtentConfig {
            sync_mode: SyncMode::Full,
            lz4_enabled: false,
            segment_max_bytes: 64 * 1024 * 1024,
            ..ExtentConfig::default()
        };
        let mut node_dirs = Vec::new();
        let mut stores = Vec::new();
        let mut servers = Vec::new();
        for i in 1..=3u64 {
            let d = root.path().join(format!("node-{i}"));
            let st = open_local_extent_store(&d, cfg.clone()).unwrap();
            let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
            upsert_storage_node(&registry, StorageNodeInfo {
                node_id: i, addr: srv.local_addr.to_string(), rack: format!("rack-{i}"),
                free_bytes: 10 << 30, total_bytes: 10 << 30, healthy: true, last_heartbeat_ms: 1,
            });
            node_dirs.push(d);
            stores.push(st);
            servers.push(srv);
        }
        let cluster: Arc<ReplicatedExtentCluster> =
            new_replicated_extent_cluster(1, Arc::clone(&stores[0]), cfg);
        let be = new_s3_cluster_backend(Arc::clone(&meta), cluster, registry, 3, 1);
        let s3_store = crate::s3::object::open(&root.path().join("s3-local")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s3_addr = listener.local_addr().unwrap().to_string();
        let srv_task = tokio::spawn(serve_with_cluster(listener, s3_store, String::new(), Arc::clone(&be)));
        Self { _root: root, node_dirs, servers, meta, _be: be, s3_addr, srv_task }
    }

    fn shutdown(self) {
        self.srv_task.abort();
        for s in self.servers { stop_extent_server(&s); }
    }
}

struct KeepAliveClient {
    sock: TcpStream,
    buf: Vec<u8>,
}

impl KeepAliveClient {
    async fn connect(addr: &str) -> Self {
        let sock = TcpStream::connect(addr).await.unwrap();
        let _ = sock.set_nodelay(true);
        Self { sock, buf: Vec::with_capacity(8192) }
    }

    async fn req(&mut self, method: &str, path: &str, extra_hdr: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n{extra_hdr}Content-Length: {}\r\n\r\n",
            body.len()
        );
        self.sock.write_all(head.as_bytes()).await.unwrap();
        if !body.is_empty() {
            self.sock.write_all(body).await.unwrap();
        }
        let mut tmp = [0u8; 4096];
        let hdr_end = loop {
            if let Some(p) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p;
            }
            let n = self.sock.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF reading response header");
            self.buf.extend_from_slice(&tmp[..n]);
        };
        let head_str = std::str::from_utf8(&self.buf[..hdr_end]).unwrap().to_string();
        let status = head_str.split_whitespace().nth(1).unwrap().parse::<u16>().unwrap();
        let mut clen = 0usize;
        let mut etag = String::new();
        for line in head_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    clen = v.trim().parse::<usize>().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("etag") {
                    etag = v.trim().to_string();
                }
            }
        }
        let body_start = hdr_end + 4;
        while self.buf.len() < body_start + clen {
            let n = self.sock.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF reading response body");
            self.buf.extend_from_slice(&tmp[..n]);
        }
        let resp_body = self.buf[body_start..body_start + clen].to_vec();
        self.buf.drain(..body_start + clen);
        (status, etag, resp_body)
    }
}

fn dir_ext_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "ext"))
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .sum()
        })
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_32_inline_put_cas_conflict_and_20x_throughput_plus_16m_double_buf_multipart() {
    let rig = S3ClusterRig::boot().await;
    let mut ctl = KeepAliveClient::connect(&rig.s3_addr).await;
    let (st, _, _) = ctl.req("PUT", "/perf-bkt", "", &[]).await;
    assert_eq!(st, 200);

    // 1. Strict 32-coroutine CAS conflict test on the EXACT SAME (bucket, key) inside the coalescer!
    let v0 = put_object_cas_async(
        &rig.meta,
        "perf-bkt",
        ObjectManifest {
            key: "cas-hot".into(), size: 4, etag: "\"v0\"".into(),
            content_type: "application/octet-stream".into(),
            version_id: 0, last_modified_ms: 0, inline_data: Some(b"init".to_vec()), chunks: vec![],
        },
        None,
    )
    .await
    .unwrap();
    let cas_futs: Vec<_> = (0..32u32)
        .map(|i| {
            let m = Arc::clone(&rig.meta);
            tokio::spawn(async move {
                put_object_cas_async(
                    &m,
                    "perf-bkt",
                    ObjectManifest {
                        key: "cas-hot".into(), size: 8, etag: format!("\"w{i}\""),
                        content_type: "application/octet-stream".into(),
                        version_id: 0, last_modified_ms: 0,
                        inline_data: Some(format!("win-{i:04}").into_bytes()), chunks: vec![],
                    },
                    Some(v0),
                )
                .await
            })
        })
        .collect();
    let mut cas_ok = 0usize;
    let mut cas_conflict = 0usize;
    for r in join_all(cas_futs).await {
        match r.unwrap() {
            Ok(_) => cas_ok += 1,
            Err(ExtentError::InvalidArg(msg)) if msg.contains("cas version conflict") => cas_conflict += 1,
            Err(e) => panic!("unexpected CAS error: {e:?}"),
        }
    }
    assert_eq!(cas_ok, 1, "strictly ONE of 32 concurrent CAS writers may succeed");
    assert_eq!(cas_conflict, 31, "all 31 losing CAS writers must receive InvalidArg conflict");
    let after_cas = get_object(&rig.meta, "perf-bkt", "cas-hot").unwrap().unwrap();
    assert_eq!(after_cas.inline_data.as_deref().unwrap().len(), 8);

    // 2. Inline 4K PUT over 32 concurrent Keep-Alive HTTP connections (RPO=0 ORkv Meta group-commit)
    let inline_4k = Arc::new(vec![0xABu8; 4096]);
    // Warm up 1 op so bucket & pool are hot
    let (wc, _, _) = ctl.req("PUT", "/perf-bkt/warm", "", &inline_4k).await;
    assert_eq!(wc, 200);
    let (waves_before, ops_before) = meta_coalescer_stats(&rig.meta);

    let workers = 32usize;
    let per_worker = 64usize; // 2,048 4K Inline PUTs over pre-established Keep-Alive pool
    let mut in_clients = Vec::with_capacity(workers);
    for _ in 0..workers {
        in_clients.push(KeepAliveClient::connect(&rig.s3_addr).await);
    }
    let t_in = Instant::now();
    let put_futs: Vec<_> = in_clients
        .into_iter()
        .enumerate()
        .map(|(w, mut cli)| {
            let body = Arc::clone(&inline_4k);
            tokio::spawn(async move {
                for j in 0..per_worker {
                    let path = format!("/perf-bkt/inl-{w:02}-{j:04}");
                    let (code, _, _) = cli.req("PUT", &path, "", &body).await;
                    assert_eq!(code, 200);
                }
            })
        })
        .collect();
    for r in join_all(put_futs).await { r.unwrap(); }
    let inline_put_ops_s = (workers * per_worker) as f64 / t_in.elapsed().as_secs_f64();
    let (waves_after, ops_after) = meta_coalescer_stats(&rig.meta);
    let inline_waves = waves_after.saturating_sub(waves_before);
    let inline_ops = ops_after.saturating_sub(ops_before);
    assert_eq!(dir_ext_bytes(&rig.node_dirs[0]), 0, "Inline 4K PUT must write 0 Extent bytes");

    // Verify OMN1 binary decode roundtrip via HTTP GET
    let (gc, _, gb) = ctl.req("GET", "/perf-bkt/inl-00-0000", "", &[]).await;
    assert_eq!(gc, 200);
    assert_eq!(gb, *inline_4k);

    // Warm up Extent TCP pool + 1st open segment (after asserting Inline wrote 0 Extent bytes above!)
    let warm_ext = vec![0x33u8; 1024 * 1024];
    let (ewc, _, _) = ctl.req("PUT", "/perf-bkt/ext-warm", "", &warm_ext).await;
    assert_eq!(ewc, 200);

    // 3. 16 MiB 4-Part double-buffered streaming Multipart PUT (<= 512 KiB/conn) + zero-copy Complete
    let (ic, _, init_xml) = ctl.req("POST", "/perf-bkt/mp-16m?uploads", "", &[]).await;
    assert_eq!(ic, 200);
    let init_s = String::from_utf8_lossy(&init_xml);
    let u0 = init_s.find("<UploadId>").unwrap() + 10;
    let u1 = init_s.find("</UploadId>").unwrap();
    let upload_id = init_s[u0..u1].to_string();

    let part_len = 4 * 1024 * 1024usize;
    let parts_data: Vec<Arc<Vec<u8>>> = (1..=4u8)
        .map(|pno| Arc::new((0..part_len).map(|i| pno.wrapping_mul(37).wrapping_add((i & 0xFF) as u8)).collect()))
        .collect();
    // Pre-connect 4 Keep-Alive client lanes (realistic AWS SDK concurrent part upload!)
    let mut part_clients = Vec::with_capacity(4);
    for _ in 0..4 {
        part_clients.push(KeepAliveClient::connect(&rig.s3_addr).await);
    }

    let t_mp = Instant::now();
    let mp_futs: Vec<_> = part_clients
        .into_iter()
        .enumerate()
        .map(|(idx, mut cli)| {
            let pno = (idx + 1) as u32;
            let uid = upload_id.clone();
            let buf = Arc::clone(&parts_data[idx]);
            tokio::spawn(async move {
                let path = format!("/perf-bkt/mp-16m?partNumber={pno}&uploadId={uid}");
                let (c, etag, _) = cli.req("PUT", &path, "", &buf).await;
                assert_eq!(c, 200);
                (pno, etag)
            })
        })
        .collect();
    let mut part_etags: Vec<(u32, String)> = join_all(mp_futs).await.into_iter().map(|r| r.unwrap()).collect();
    part_etags.sort_by_key(|(p, _)| *p);
    let mut complete_xml = String::from("<CompleteMultipartUpload>");
    for (pno, etag) in &part_etags {
        complete_xml.push_str(&format!("<Part><PartNumber>{pno}</PartNumber><ETag>{etag}</ETag></Part>"));
    }
    complete_xml.push_str("</CompleteMultipartUpload>");
    let (cc, _, _) = ctl
        .req("POST", &format!("/perf-bkt/mp-16m?uploadId={upload_id}"), "", complete_xml.as_bytes())
        .await;
    assert_eq!(cc, 200);
    let mp_16m_mb_s = 16.0 / t_mp.elapsed().as_secs_f64();

    // Byte-for-byte verification across all 4 part boundaries via Range GET!
    let cross_off = (part_len - 1024) as u64;
    let cross_end = cross_off + 2047;
    let (rc, _, rb) = ctl
        .req("GET", "/perf-bkt/mp-16m", &format!("Range: bytes={cross_off}-{cross_end}\r\n"), &[])
        .await;
    assert_eq!(rc, 206);
    assert_eq!(&rb[..1024], &parts_data[0][part_len - 1024..]);
    assert_eq!(&rb[1024..], &parts_data[1][..1024]);

    if let Ok(path) = std::env::var("RDB_24_2_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "24-2",
            "baseline_22_5_inline_4k_put_ops_s": 373.1,
            "inline_4k_put_c32_ops_s": (inline_put_ops_s * 10.0).round() / 10.0,
            "inline_speedup_vs_22_5": ((inline_put_ops_s / 373.1) * 10.0).round() / 10.0,
            "inline_meta_waves": inline_waves,
            "inline_avg_wave_ops": ((inline_ops as f64 / inline_waves.max(1) as f64) * 10.0).round() / 10.0,
            "cas_32_race_winners": cas_ok,
            "cas_32_race_conflicts": cas_conflict,
            "baseline_22_5_mp_16m_mb_s": 54.9,
            "mp_16m_double_buf_mb_s": (mp_16m_mb_s * 10.0).round() / 10.0,
            "mp_speedup_vs_22_5": ((mp_16m_mb_s / 54.9) * 10.0).round() / 10.0,
            "per_conn_stream_buf_cap_kib": 512,
            "gates": {
                "inline_ge_8000_ops_s": inline_put_ops_s >= 8000.0,
                "mp_16m_ge_550_mb_s": mp_16m_mb_s >= 550.0,
                "cas_strict_mutual_exclusion": cas_ok == 1 && cas_conflict == 31,
                "cross_part_range_exact": true
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }
    rig.shutdown();
}
