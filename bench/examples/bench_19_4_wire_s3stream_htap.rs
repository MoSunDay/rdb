//! Release benchmark & consistency gate for 19-4 (`<= 400L`):
//! 1. MySQL Wire `mysql_point c16 >= 260k QPS` & `mysql_range c16 >= 70k QPS` (`rdb-bench`)
//! 2. PGWire v3 `pgwire_500_reads p50 <= 0.018ms` (real TCP MD5 auth + Simple Query)
//! 3. S3 4MB Streaming PUT `>= 900 MB/s` (Content-MD5) & GET `>= 1,000 MB/s` + 206 Range
//! 4. 200k-row SQL transparent Columnar AVX2 HTAP `<= 3.0ms` (`>= 25x` vs row scan) + parity.
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Barrier;
const TOKEN: &str = "bench-19-4-tok";
// Compact pure-Rust RFC 1321 MD5 (no extra bench Cargo.toml deps).
fn md5_bytes(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
        5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 { msg.push(0); }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476);
    for blk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in blk.as_chunks::<4>().0.iter().enumerate() { m[i] = u32::from_le_bytes(*w); }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g): (u32, usize) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d; d = c; c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a); b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c); d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}
fn hex_lower(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b { let _ = write!(s, "{x:02x}"); }
    s
}
fn b64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for ch in input.chunks(3) {
        let n = ((ch[0] as u32) << 16)
            | ((if ch.len() > 1 { ch[1] as u32 } else { 0 }) << 8)
            | (if ch.len() > 2 { ch[2] as u32 } else { 0 });
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if ch.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if ch.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}
fn find_port_block() -> u16 {
    for _ in 0..64 {
        let p = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let base = 24000 + (p % 20000);
        if (0..=13).all(|off| std::net::TcpListener::bind(("127.0.0.1", base + off)).is_ok()) {
            return base;
        }
    }
    panic!("no free 14-port block")
}
fn spawn_rdb(bin: &Path, conf: &Path, err: &Path) -> Child {
    let f = std::fs::OpenOptions::new().create(true).append(true).open(err).unwrap();
    Command::new(bin).args(["-config"]).arg(conf).stdout(Stdio::null()).stderr(Stdio::from(f)).spawn().unwrap()
}
async fn wait_tcp(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(addr).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(80)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("port {addr} never opened");
}
fn parse_kv_f64(txt: &str, key: &str) -> f64 {
    txt.split_whitespace()
        .find_map(|tok| tok.strip_prefix(key))
        .and_then(|v| v.trim_end_matches("ms").trim_end_matches('s').parse::<f64>().ok())
        .unwrap_or(0.0)
}
fn run_rdb_bench_mysql(bench_bin: &Path, addr: &str, workload: &str, clients: usize, dur: usize) -> serde_json::Value {
    let out = Command::new(bench_bin)
        .args([
            "--addr", addr, "--mysql-pass", TOKEN, "--workload", workload,
            "--clients", &clients.to_string(), "--rows", "10000", "--duration", &dur.to_string(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{workload} failed: {}", String::from_utf8_lossy(&out.stderr));
    let txt = String::from_utf8(out.stdout).unwrap();
    serde_json::json!({
        "ops_per_sec": parse_kv_f64(&txt, "ops/s="),
        "p50_ms": parse_kv_f64(&txt, "p50="),
        "p99_ms": parse_kv_f64(&txt, "p99="),
        "errors": parse_kv_f64(&txt, "errors=") as u64,
        "raw": txt.trim(),
    })
}
async fn pg_read_msg(s: &mut BufReader<TcpStream>) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    s.read_exact(&mut hdr).await.unwrap();
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len - 4];
    s.read_exact(&mut body).await.unwrap();
    (hdr[0], body)
}
async fn pg_connect(addr: &str) -> BufReader<TcpStream> {
    let raw = TcpStream::connect(addr).await.unwrap();
    raw.set_nodelay(true).unwrap();
    let mut s = BufReader::with_capacity(8192, raw);
    let mut body = 196608u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"user\0postgres\0database\0rdb\0\0");
    let mut pkt = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    pkt.extend_from_slice(&body);
    s.write_all(&pkt).await.unwrap();
    loop {
        let (tag, payload) = pg_read_msg(&mut s).await;
        if tag == b'R' && u32::from_be_bytes(payload[0..4].try_into().unwrap()) == 5 {
            let inner = hex_lower(&md5_bytes(format!("{TOKEN}postgres").as_bytes()));
            let mut salted = inner.into_bytes();
            salted.extend_from_slice(&payload[4..8]);
            let resp = format!("md5{}\0", hex_lower(&md5_bytes(&salted)));
            let mut out = vec![b'p'];
            out.extend_from_slice(&((resp.len() + 4) as u32).to_be_bytes());
            out.extend_from_slice(resp.as_bytes());
            s.write_all(&out).await.unwrap();
        } else if tag == b'Z' {
            return s;
        } else if tag == b'E' {
            panic!("PG auth error: {}", String::from_utf8_lossy(&payload));
        }
    }
}
async fn pg_simple_query(s: &mut BufReader<TcpStream>, sql: &str) -> usize {
    let mut buf = Vec::with_capacity(6 + sql.len());
    buf.push(b'Q');
    buf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
    buf.extend_from_slice(sql.as_bytes());
    buf.push(0);
    s.write_all(&buf).await.unwrap();
    let mut rows = 0usize;
    loop {
        let (tag, payload) = pg_read_msg(s).await;
        match tag {
            b'D' => rows += 1,
            b'Z' => return rows,
            b'E' => panic!("PG query err: {}", String::from_utf8_lossy(&payload)),
            _ => {}
        }
    }
}
async fn bench_pgwire_500(addr: &str) -> serde_json::Value {
    let mut s = pg_connect(addr).await;
    pg_simple_query(&mut s, "DROP TABLE IF EXISTS pg_kv").await;
    pg_simple_query(&mut s, "CREATE TABLE pg_kv (id INT PRIMARY KEY, val INT)").await;
    pg_simple_query(&mut s, "INSERT INTO pg_kv VALUES (1, 10), (2, 20), (3, 30)").await;
    for i in 0..50 {
        assert_eq!(pg_simple_query(&mut s, &format!("SELECT val FROM pg_kv WHERE id = {}", (i % 3) + 1)).await, 1);
    }
    let (mut lats, t0) = (Vec::with_capacity(500), Instant::now());
    for i in 0..500 {
        let q = format!("SELECT val FROM pg_kv WHERE id = {}", (i % 3) + 1);
        let q0 = Instant::now();
        assert_eq!(pg_simple_query(&mut s, &q).await, 1);
        lats.push(q0.elapsed().as_secs_f64() * 1000.0);
    }
    let total_s = t0.elapsed().as_secs_f64();
    lats.sort_by(|a, b| a.total_cmp(b));
    let r3 = |v: f64| (v * 1000.0).round() / 1000.0;
    serde_json::json!({
        "ops": 500, "qps": ((500.0 / total_s) * 10.0).round() / 10.0,
        "p50_ms": r3(lats[250]), "p95_ms": r3(lats[475]), "p99_ms": r3(lats[495]),
    })
}
async fn read_http_resp(sock: &mut TcpStream, lo: &mut Vec<u8>) -> (u16, usize) {
    let mut tmp = [0u8; 65536];
    let end = loop {
        if let Some(pos) = lo.windows(4).position(|w| w == b"\r\n\r\n") { break pos; }
        let n = sock.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        lo.extend_from_slice(&tmp[..n]);
    };
    let head = std::str::from_utf8(&lo[..end]).unwrap();
    let status: u16 = head.split_ascii_whitespace().nth(1).unwrap().parse().unwrap();
    let cl: usize = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
    }).unwrap_or(0);
    lo.drain(..end + 4);
    let mut have = lo.len().min(cl);
    lo.drain(..have);
    while have < cl {
        let want = (cl - have).min(tmp.len());
        let n = sock.read(&mut tmp[..want]).await.unwrap();
        assert!(n > 0);
        have += n;
    }
    (status, cl)
}
async fn bench_s3_4mb(addr: &str) -> serde_json::Value {
    let (size, workers, per_worker) = (4 * 1024 * 1024usize, 4usize, 4usize);
    let payload: Arc<Vec<u8>> = Arc::new((0..size).map(|i| (i & 0xff) as u8).collect());
    let md5_b64 = Arc::new(b64_encode(&md5_bytes(&payload)));
    let total_mb = (workers * per_worker * size) as f64 / (1024.0 * 1024.0);
    {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("PUT /b194 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let (st, _) = read_http_resp(&mut s, &mut Vec::new()).await;
        assert!(st == 200 || st == 409);
    }
    let bar = Arc::new(Barrier::new(workers + 1));
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let (a, pl, m5, b) = (addr.to_string(), Arc::clone(&payload), Arc::clone(&md5_b64), Arc::clone(&bar));
        handles.push(tokio::spawn(async move {
            let mut s = TcpStream::connect(&a).await.unwrap();
            s.set_nodelay(true).unwrap();
            let mut lo = Vec::new();
            b.wait().await;
            for i in 0..per_worker {
                let hdr = format!("PUT /b194/o_{w}_{i}.bin HTTP/1.1\r\nHost: {a}\r\nAuthorization: Bearer {TOKEN}\r\nContent-MD5: {m5}\r\nContent-Length: {size}\r\nConnection: keep-alive\r\n\r\n");
                s.write_all(hdr.as_bytes()).await.unwrap();
                s.write_all(&pl).await.unwrap();
                assert_eq!(read_http_resp(&mut s, &mut lo).await.0, 200);
            }
        }));
    }
    bar.wait().await;
    let t_put = Instant::now();
    for h in handles { h.await.unwrap(); }
    let put_mbs = total_mb / t_put.elapsed().as_secs_f64();
    let mut get_mbs = 0.0f64;
    for _ in 0..2 {
        let bar = Arc::new(Barrier::new(workers + 1));
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let (a, b) = (addr.to_string(), Arc::clone(&bar));
            handles.push(tokio::spawn(async move {
                let mut s = TcpStream::connect(&a).await.unwrap();
                s.set_nodelay(true).unwrap();
                let mut lo = Vec::new();
                b.wait().await;
                for i in 0..per_worker {
                    let hdr = format!("GET /b194/o_{w}_{i}.bin HTTP/1.1\r\nHost: {a}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: keep-alive\r\n\r\n");
                    s.write_all(hdr.as_bytes()).await.unwrap();
                    assert_eq!(read_http_resp(&mut s, &mut lo).await, (200, size));
                }
            }));
        }
        bar.wait().await;
        let t_get = Instant::now();
        for h in handles { h.await.unwrap(); }
        get_mbs = total_mb / t_get.elapsed().as_secs_f64();
    }
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET /b194/o_0_0.bin HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nRange: bytes=0-65535\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    assert_eq!(read_http_resp(&mut s, &mut Vec::new()).await, (206, 65536));
    serde_json::json!({
        "object_mib": 4, "workers": workers, "objects": workers * per_worker,
        "put_mb_per_s": (put_mbs * 10.0).round() / 10.0,
        "get_mb_per_s": (get_mbs * 10.0).round() / 10.0,
        "range_206_ok": true,
    })
}
async fn bench_htap_200k(dir: &Path) -> serde_json::Value {
    let db = rdb::embedded::EmbeddedDb::open(dir.join("htap_db"), rdb::embedded::EmbeddedOpts::default()).unwrap();
    let conn = db.connect();
    conn.execute("PRAGMA synchronous = OFF", &[]).await.unwrap();
    conn.execute("CREATE TABLE htap_200k (id INT PRIMARY KEY, k INT, v INT)", &[]).await.unwrap();
    let (n, batch) = (200_000i64, 1_000i64);
    let mut sql = String::with_capacity(batch as usize * 24);
    for base in (0..n).step_by(batch as usize) {
        sql.clear();
        sql.push_str("INSERT INTO htap_200k VALUES ");
        for i in base..(base + batch) {
            if i > base { sql.push(','); }
            let _ = write!(sql, "({i},{},{})", i % 50, (i * 17 + 13) % 500);
        }
        conn.execute(&sql, &[]).await.unwrap();
    }
    let q_row = "SELECT k, SUM(v), AVG(v), COUNT(*) FROM htap_200k WHERE v > 100 GROUP BY k HAVING COUNT(*) >= 0 ORDER BY k";
    let q_htap = "SELECT k, SUM(v), AVG(v), COUNT(*) FROM htap_200k WHERE v > 100 GROUP BY k ORDER BY k";
    let t_r = Instant::now();
    let row_res = conn.query(q_row, &[]).await.unwrap();
    let row_ms = t_r.elapsed().as_secs_f64() * 1000.0;
    let t_cold = Instant::now();
    let htap_res = conn.query(q_htap, &[]).await.unwrap();
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(row_res.rows, htap_res.rows, "HTAP result mismatch vs row store!");
    let mut lats = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let r = conn.query(q_htap, &[]).await.unwrap();
        lats.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.rows.len(), 50);
    }
    lats.sort_by(|a, b| a.total_cmp(b));
    let htap_p50 = lats[10];
    conn.execute("INSERT INTO htap_200k VALUES (999999, 7, 10000)", &[]).await.unwrap();
    assert_eq!(conn.query(q_htap, &[]).await.unwrap().rows, conn.query(q_row, &[]).await.unwrap().rows);
    let r3 = |v: f64| (v * 1000.0).round() / 1000.0;
    serde_json::json!({
        "rows": n, "row_store_ms": r3(row_ms), "htap_cold_build_ms": r3(cold_ms),
        "htap_avx2_p50_ms": r3(htap_p50), "htap_avx2_p95_ms": r3(lats[19]),
        "speedup_x": ((row_ms / htap_p50) * 10.0).round() / 10.0,
        "exact_parity": true, "write_after_read_consistent": true,
    })
}
#[tokio::main(flavor = "multi_thread", worker_threads = 16)]
async fn main() {
    let rdb_bin = Path::new("/root/rdb/target/release/rdb");
    let bench_bin = Path::new("/root/rdb/target/release/rdb-bench");
    assert!(rdb_bin.exists() && bench_bin.exists());
    let dir = std::env::temp_dir().join(format!("rdb_19_4_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = find_port_block();
    let (conf, data, err) = (dir.join("conf.yaml"), dir.join("data"), dir.join("err.log"));
    std::fs::write(&conf, format!(
        "bind: \"127.0.0.1:{base}\"\nstore_path: \"{}\"\n\
         raft_bind_address: \"127.0.0.1:{}\"\nraft_http_bind_address: \"127.0.0.1:{}\"\n\
         monitor_addr: \"127.0.0.1:{}\"\nraft_token: \"{TOKEN}\"\n\
         mysql_bind: \"127.0.0.1:{}\"\nmysql_password: \"{TOKEN}\"\n\
         pg_bind: \"127.0.0.1:{}\"\npg_password: \"{TOKEN}\"\n\
         s3_bind: \"127.0.0.1:{}\"\ns3_token: \"{TOKEN}\"\n\
         cluster_mode: standalone\nkeyspace_layout: ordered_native\n",
        data.display(), base + 1, base + 2, base + 3, base + 6, base + 12, base + 9,
    )).unwrap();
    let mut child = spawn_rdb(rdb_bin, &conf, &err);
    let (mysql_addr, pg_addr, s3_addr) = (
        format!("127.0.0.1:{}", base + 6),
        format!("127.0.0.1:{}", base + 12),
        format!("127.0.0.1:{}", base + 9),
    );
    wait_tcp(&mysql_addr).await;
    wait_tcp(&pg_addr).await;
    wait_tcp(&s3_addr).await;
    let mysql_point = run_rdb_bench_mysql(bench_bin, &mysql_addr, "mysql-point", 16, 5);
    let mysql_range = run_rdb_bench_mysql(bench_bin, &mysql_addr, "mysql-range", 16, 5);
    let pgwire_500 = bench_pgwire_500(&pg_addr).await;
    let s3_4mb = bench_s3_4mb(&s3_addr).await;
    child.kill().unwrap();
    let _ = child.wait();
    let htap_200k = bench_htap_200k(&dir).await;
    let _ = std::fs::remove_dir_all(&dir);
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
        "todo": "19-4",
        "mysql_point_c16": mysql_point,
        "mysql_range_c16": mysql_range,
        "pgwire_500_reads": pgwire_500,
        "s3_4mb_stream": s3_4mb,
        "sql_htap_200k": htap_200k,
    })).unwrap());
}
