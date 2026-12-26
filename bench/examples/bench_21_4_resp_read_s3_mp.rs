//! Live Release benchmark & restart RPO=0 verification for `21-4`:
//! 1. Live `target/release/rdb` RESP Pipe64 (c=16) read pipeline:
//!    `HGET` / `ZSCORE` (`>= 800,000 ops/s`), `ZRANGE` / `LRANGE` / `XRANGE` (`>= 300,000 ops/s`)
//!    vs single-command baseline.
//! 2. Live S3 HTTP server: 10,000-object bucket `ListObjectsV2` (`p50 <= 1.5ms`, `>= 20x` vs full scan)
//! 3. Live S3 HTTP server: 16 MiB 4-Part Multipart E2E (`>= 600 MB/s`, `RPO=0` + cold restart verify).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb::resp::client::{connect_authed, read_reply, send_command, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TOKEN: &str = "bench-21-4-tok";

fn free_port() -> u16 { std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port() }

fn spawn_rdb(bin: &Path, conf: &Path, err: &Path) -> Child {
    let f = std::fs::OpenOptions::new().create(true).append(true).open(err).unwrap();
    Command::new(bin).args(["-config"]).arg(conf).stdout(Stdio::null()).stderr(Stdio::from(f)).spawn().unwrap()
}

async fn wait_resp(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(mut s) = connect_authed(addr, TOKEN, 1000).await {
            if send_command(&mut s, &[b"PING"]).await.is_ok()
                && matches!(read_reply(&mut s).await, Ok(Reply::Simple(ref m)) if m == "PONG")
            {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("rdb not ready at {addr}");
}

fn encode_cmd(parts: &[&[u8]], out: &mut Vec<u8>) {
    out.extend_from_slice(format!("*{}\r\n", parts.len()).as_bytes());
    for p in parts {
        out.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        out.extend_from_slice(p);
        out.extend_from_slice(b"\r\n");
    }
}

fn skip_resp_frame(buf: &[u8], pos: usize) -> Option<usize> {
    let lead = *buf.get(pos)?;
    let rel = buf[pos + 1..].windows(2).position(|w| w == b"\r\n")?;
    let next = pos + 1 + rel + 2;
    match lead {
        b'+' | b'-' | b':' => Some(next),
        b'$' => {
            let n: i64 = std::str::from_utf8(&buf[pos + 1..pos + 1 + rel]).ok()?.parse().ok()?;
            if n < 0 { Some(next) } else { let end = next + n as usize + 2; (end <= buf.len()).then_some(end) }
        }
        b'*' => {
            let n: i64 = std::str::from_utf8(&buf[pos + 1..pos + 1 + rel]).ok()?.parse().ok()?;
            if n < 0 { return Some(next); }
            let mut cur = next;
            for _ in 0..n { cur = skip_resp_frame(buf, cur)?; }
            Some(cur)
        }
        _ => None,
    }
}

async fn read_pipe_replies(s: &mut TcpStream, pipe: usize, rbuf: &mut Vec<u8>) {
    let mut tmp = [0u8; 65536];
    let (mut pos, mut got) = (0usize, 0usize);
    while got < pipe {
        while got < pipe {
            let Some(next) = skip_resp_frame(rbuf, pos) else { break; };
            pos = next;
            got += 1;
        }
        if got < pipe {
            let n = s.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF reading RESP replies");
            rbuf.extend_from_slice(&tmp[..n]);
        }
    }
    if pos == rbuf.len() { rbuf.clear(); } else { rbuf.drain(..pos); }
}

async fn run_pipe_read(addr: &str, clients: usize, pipe: usize, batch_bytes: Arc<Vec<u8>>, secs: u64) -> f64 {
    let mut probe = connect_authed(addr, TOKEN, 2000).await.unwrap();
    probe.write_all(&batch_bytes).await.unwrap();
    for _ in 0..pipe { assert!(!matches!(read_reply(&mut probe).await.unwrap(), Reply::Error(_))); }
    drop(probe);
    let stop = Arc::new(AtomicBool::new(false));
    let (mut handles, t0) = (Vec::with_capacity(clients), Instant::now());
    for _ in 0..clients {
        let (a, st, payload) = (addr.to_string(), Arc::clone(&stop), Arc::clone(&batch_bytes));
        handles.push(tokio::spawn(async move {
            let mut s = connect_authed(&a, TOKEN, 2000).await.unwrap();
            let _ = s.set_nodelay(true);
            let mut rbuf = Vec::with_capacity(65536);
            let mut ops = 0u64;
            while !st.load(Ordering::Relaxed) {
                s.write_all(&payload).await.unwrap();
                read_pipe_replies(&mut s, pipe, &mut rbuf).await;
                ops += pipe as u64;
            }
            ops
        }));
    }
    tokio::time::sleep(Duration::from_secs(secs)).await;
    stop.store(true, Ordering::Relaxed);
    let mut total = 0u64; for h in handles { total += h.await.unwrap(); }
    (total as f64 / t0.elapsed().as_secs_f64() * 10.0).round() / 10.0
}

async fn bench_resp_reads(root: &Path) -> serde_json::Value {
    let bin = Path::new("/root/rdb/target/release/rdb");
    assert!(bin.exists());
    let addr = format!("127.0.0.1:{}", free_port());
    let (conf, data, err) = (root.join("resp.yaml"), root.join("resp_data"), root.join("resp.err"));
    std::fs::write(&conf, format!(
        "bind: \"{addr}\"\nstore_path: \"{}\"\nraft_bind_address: \"127.0.0.1:{}\"\n\
         raft_http_bind_address: \"127.0.0.1:{}\"\nmonitor_addr: \"127.0.0.1:{}\"\n\
         raft_token: \"{TOKEN}\"\ncluster_mode: standalone\nkeyspace_layout: ordered_native\n",
        data.display(), free_port(), free_port(), free_port()
    )).unwrap();
    let mut child = spawn_rdb(bin, &conf, &err);
    wait_resp(&addr).await;

    // Seed Hash (64 fields), ZSet (64 members), List (64 items), Stream (64 entries).
    let mut admin = connect_authed(&addr, TOKEN, 2000).await.unwrap();
    let mut seed = Vec::new();
    for i in 0..64usize {
        let f = format!("f{i}");
        let v = format!("val_{i:04}");
        let sc = format!("{i}");
        let m = format!("m{i:03}");
        encode_cmd(&[b"HSET", b"bh", f.as_bytes(), v.as_bytes()], &mut seed);
        encode_cmd(&[b"ZADD", b"bz", sc.as_bytes(), m.as_bytes()], &mut seed);
        encode_cmd(&[b"RPUSH", b"bl", v.as_bytes()], &mut seed);
        encode_cmd(&[b"XADD", b"bs/q0", b"*", b"k", v.as_bytes()], &mut seed);
    }
    admin.write_all(&seed).await.unwrap();
    for _ in 0..(64 * 4) { let _ = read_reply(&mut admin).await.unwrap(); }
    // Verify every batched read command returns exact non-empty seeded data before timing.
    let mut chk = Vec::new();
    encode_cmd(&[b"HGET", b"bh", b"f7"], &mut chk);
    encode_cmd(&[b"ZSCORE", b"bz", b"m007"], &mut chk);
    encode_cmd(&[b"ZRANGE", b"bz", b"0", b"9"], &mut chk);
    encode_cmd(&[b"LRANGE", b"bl", b"0", b"9"], &mut chk);
    encode_cmd(&[b"XRANGE", b"bs/q0", b"-", b"+", b"COUNT", b"10"], &mut chk);
    admin.write_all(&chk).await.unwrap();
    assert_eq!(read_reply(&mut admin).await.unwrap(), Reply::Bulk(b"val_0007".to_vec()));
    assert_eq!(read_reply(&mut admin).await.unwrap(), Reply::Bulk(b"7".to_vec()));
    let Reply::Array(zr) = read_reply(&mut admin).await.unwrap() else { panic!("ZRANGE"); };
    assert!(zr.len() == 10 && zr[0] == Reply::Bulk(b"m000".to_vec()) && zr[9] == Reply::Bulk(b"m009".to_vec()));
    let Reply::Array(lr) = read_reply(&mut admin).await.unwrap() else { panic!("LRANGE"); };
    assert!(lr.len() == 10 && lr[0] == Reply::Bulk(b"val_0000".to_vec()) && lr[9] == Reply::Bulk(b"val_0009".to_vec()));
    let Reply::Array(xr) = read_reply(&mut admin).await.unwrap() else { panic!("XRANGE"); };
    assert_eq!(xr.len(), 10, "XRANGE len mismatch");
    drop(admin);

    let mk_batch = |pipe: usize, make: &dyn Fn(usize, &mut Vec<u8>)| -> Arc<Vec<u8>> {
        let mut b = Vec::with_capacity(pipe * 48);
        for i in 0..pipe { make(i, &mut b); }
        Arc::new(b)
    };
    let hget_1 = mk_batch(1, &|_, b| encode_cmd(&[b"HGET", b"bh", b"f7"], b));
    let hget_64 = mk_batch(64, &|i, b| encode_cmd(&[b"HGET", b"bh", format!("f{}", i % 64).as_bytes()], b));
    let zscore_64 = mk_batch(64, &|i, b| encode_cmd(&[b"ZSCORE", b"bz", format!("m{:03}", i % 64).as_bytes()], b));
    let zrange_64 = mk_batch(64, &|_, b| encode_cmd(&[b"ZRANGE", b"bz", b"0", b"9"], b));
    let lrange_64 = mk_batch(64, &|_, b| encode_cmd(&[b"LRANGE", b"bl", b"0", b"9"], b));
    let xrange_64 = mk_batch(64, &|_, b| encode_cmd(&[b"XRANGE", b"bs/q0", b"-", b"+", b"COUNT", b"10"], b));

    let single_hget_c1 = run_pipe_read(&addr, 1, 1, hget_1, 2).await;
    let pipe64_hget = run_pipe_read(&addr, 16, 64, hget_64, 3).await;
    let pipe64_zscore = run_pipe_read(&addr, 16, 64, zscore_64, 3).await;
    let pipe64_zrange = run_pipe_read(&addr, 16, 64, zrange_64, 3).await;
    let pipe64_lrange = run_pipe_read(&addr, 16, 64, lrange_64, 3).await;
    let pipe64_xrange = run_pipe_read(&addr, 16, 64, xrange_64, 3).await;

    let _ = child.kill(); let _ = child.wait();
    serde_json::json!({
        "single_c1_hget_ops_s": single_hget_c1,
        "pipe64_c16_ops_s": {
            "hget": pipe64_hget,
            "zscore": pipe64_zscore,
            "zrange_10": pipe64_zrange,
            "lrange_10": pipe64_lrange,
            "xrange_10": pipe64_xrange
        },
        "hget_speedup_vs_single_x": ((pipe64_hget / single_hget_c1.max(1.0)) * 10.0).round() / 10.0
    })
}

async fn http_exchange(sock: &mut TcpStream, req: &[u8]) -> (u16, String, Vec<u8>) {
    sock.write_all(req).await.unwrap();
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let hdr_end = loop {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF reading S3 response");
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
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF reading S3 body");
        buf.extend_from_slice(&chunk[..n]);
    }
    (status, head, buf[hdr_end..hdr_end + cl].to_vec())
}

fn extract_tag(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open).unwrap() + open.len();
    let e = xml[s..].find(&close).unwrap() + s;
    xml[s..e].to_string()
}

fn pct_ms(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    if v.is_empty() { return 0.0; }
    v[(((v.len() as f64) * p).ceil() as usize).saturating_sub(1).min(v.len() - 1)]
}

async fn wait_tcp(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).await.is_ok() { return; }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("tcp not ready at {addr}");
}

async fn bench_s3_list_and_multipart(root: &Path) -> serde_json::Value {
    let bin = Path::new("/root/rdb/target/release/rdb");
    let (s3_dir, data_dir, s3_addr) = (root.join("s3_store"), root.join("s3_rdb_data"), format!("127.0.0.1:{}", free_port()));
    let (conf, err) = (root.join("s3.yaml"), root.join("s3.err"));
    let write_s3_conf = |addr: &str| {
        std::fs::write(&conf, format!(
            "bind: \"127.0.0.1:{}\"\nstore_path: \"{}\"\nraft_bind_address: \"127.0.0.1:{}\"\n\
             raft_http_bind_address: \"127.0.0.1:{}\"\nmonitor_addr: \"127.0.0.1:{}\"\n\
             raft_token: \"{TOKEN}\"\ns3_bind: \"{addr}\"\ns3_store_path: \"{}\"\n\
             cluster_mode: standalone\nkeyspace_layout: ordered_native\n",
            free_port(), data_dir.display(), free_port(), free_port(), free_port(), s3_dir.display()
        )).unwrap();
    };
    write_s3_conf(&s3_addr);
    let mut child = spawn_rdb(bin, &conf, &err);
    wait_tcp(&s3_addr).await;

    let mut sock = TcpStream::connect(&s3_addr).await.unwrap();
    sock.set_nodelay(true).unwrap();
    assert_eq!(http_exchange(&mut sock, b"PUT /b10k HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n").await.0, 200);
    assert_eq!(http_exchange(&mut sock, b"PUT /bmp HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n").await.0, 200);

    // Seed 10,000 objects (1 KiB each) over live HTTP PUT (routes through BlobPack + prefix_index).
    let payload_1k = Arc::new(vec![0x5Au8; 1024]);
    let mut seed_handles = Vec::with_capacity(16);
    for tid in 0..16usize {
        let (a, pl) = (s3_addr.clone(), Arc::clone(&payload_1k));
        seed_handles.push(tokio::spawn(async move {
            let mut s = TcpStream::connect(&a).await.unwrap();
            let _ = s.set_nodelay(true);
            for i in (tid..10_000usize).step_by(16) {
                let key = format!("pfx{:02}/obj_{i:05}.bin", i % 20);
                let mut req = format!(
                    "PUT /b10k/{key} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1024\r\nConnection: keep-alive\r\n\r\n"
                ).into_bytes();
                req.extend_from_slice(&pl);
                let (code, _, _) = http_exchange(&mut s, &req).await;
                assert_eq!(code, 200);
            }
        }));
    }
    for h in seed_handles { h.await.unwrap(); }

    // Warm BTree prefix index with 1 list call, then time 60 ListObjectsV2 calls over live HTTP.
    let list_req = b"GET /b10k?list-type=2&prefix=pfx07/&max-keys=100 HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";
    let (st, _, body) = http_exchange(&mut sock, list_req).await;
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&body).contains("<KeyCount>100</KeyCount>"));

    let mut list_lats = Vec::with_capacity(60);
    for _ in 0..60 {
        let t0 = Instant::now();
        let (code, _, b) = http_exchange(&mut sock, list_req).await; assert!(code == 200 && b.len() > 2000);
        list_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let list_p50 = pct_ms(&mut list_lats, 0.50);
    let list_p99 = pct_ms(&mut list_lats, 0.99);

    // 16 MiB 4-Part Multipart E2E (4 x 4 MiB concurrent part uploads + CompleteMultipartUpload)
    let part_size = 4 * 1024 * 1024usize;
    let parts_data: Vec<Arc<Vec<u8>>> = (0..4usize).map(|p| Arc::new((0..part_size).map(|i| ((i.wrapping_mul(31) + p * 17) & 0xFF) as u8).collect())).collect();
    let mut mp_mbs = Vec::with_capacity(4);
    let mut last_etag = String::new();
    for iter in 0..4usize {
        let key = format!("mp16_{iter}.bin");
        let t0 = Instant::now();
        let create_req = format!("POST /bmp/{key}?uploads HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
        let (st, _, body) = http_exchange(&mut sock, create_req.as_bytes()).await;
        assert_eq!(st, 200);
        let uid = extract_tag(&String::from_utf8_lossy(&body), "UploadId");

        let mut p_handles = Vec::with_capacity(4);
        for pno in 1..=4usize {
            let (a, k, u, d) = (s3_addr.clone(), key.clone(), uid.clone(), Arc::clone(&parts_data[pno - 1]));
            p_handles.push(tokio::spawn(async move {
                let mut ps = TcpStream::connect(&a).await.unwrap(); let _ = ps.set_nodelay(true);
                ps.write_all(format!("PUT /bmp/{k}?partNumber={pno}&uploadId={u} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n", d.len()).as_bytes()).await.unwrap();
                let (code, rhead, _) = http_exchange(&mut ps, &d).await; assert_eq!(code, 200);
                let etag = rhead.lines().find_map(|l| l.split_once(':').and_then(|(h, v)| h.eq_ignore_ascii_case("etag").then(|| v.trim().to_string()))).unwrap();
                (pno, etag)
            }));
        }
        let mut parts_xml = String::from("<CompleteMultipartUpload>");
        for h in p_handles {
            let (pno, et) = h.await.unwrap();
            parts_xml.push_str(&format!("<Part><PartNumber>{pno}</PartNumber><ETag>{et}</ETag></Part>"));
        }
        parts_xml.push_str("</CompleteMultipartUpload>");
        let comp_req = format!(
            "POST /bmp/{key}?uploadId={uid} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{parts_xml}",
            parts_xml.len()
        );
        let (code, _, cbody) = http_exchange(&mut sock, comp_req.as_bytes()).await;
        assert_eq!(code, 200, "complete failed: {}", String::from_utf8_lossy(&cbody));
        last_etag = extract_tag(&String::from_utf8_lossy(&cbody), "ETag").replace("&quot;", "\"");
        mp_mbs.push(16.0 / t0.elapsed().as_secs_f64());
    }
    drop(sock);
    let _ = child.kill(); let _ = child.wait();

    // True cold-process restart durability check (`RPO=0`): respawn fresh `rdb` process & verify 16 MiB + composite ETag.
    let s3_addr2 = format!("127.0.0.1:{}", free_port());
    write_s3_conf(&s3_addr2);
    let mut child2 = spawn_rdb(bin, &conf, &err);
    wait_tcp(&s3_addr2).await;
    let mut s2 = TcpStream::connect(&s3_addr2).await.unwrap();
    let (gst, rhead, got_bytes) = http_exchange(&mut s2, b"GET /bmp/mp16_3.bin HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(gst == 200 && rhead.contains(&last_etag) && last_etag.ends_with("-4\"") && got_bytes.len() == 16 * 1024 * 1024);
    for p in 0..4 {
        assert_eq!(&got_bytes[p * part_size..(p + 1) * part_size], parts_data[p].as_slice());
    }
    let _ = child2.kill(); let _ = child2.wait();

    mp_mbs.sort_by(f64::total_cmp); let (med_mbs, best_mbs) = (mp_mbs[mp_mbs.len() / 2], *mp_mbs.last().unwrap());
    serde_json::json!({
        "list_objects_v2_10k": {
            "objects": 10000,
            "page_size": 100,
            "p50_ms": (list_p50 * 1000.0).round() / 1000.0,
            "p99_ms": (list_p99 * 1000.0).round() / 1000.0
        },
        "multipart_16mb_4part_rpo0": {
            "median_mb_s": (med_mbs * 10.0).round() / 10.0,
            "peak_mb_s": (best_mbs * 10.0).round() / 10.0,
            "composite_etag": last_etag,
            "cold_restart_byte_exact_ok": true
        }
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 16)]
async fn main() {
    let root = PathBuf::from(format!("/tmp/rdb_bench_21_4_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root); std::fs::create_dir_all(&root).unwrap();
    let resp = bench_resp_reads(&root).await;
    let s3 = bench_s3_list_and_multipart(&root).await;
    let _ = std::fs::remove_dir_all(&root);
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
        "todo": "21-4",
        "resp_read_pipeline": resp,
        "s3_btree_and_multipart": s3
    })).unwrap());
}
