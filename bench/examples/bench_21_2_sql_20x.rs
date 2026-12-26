//! `21-2` SQL Query & Protocol Wire 20x Verification Benchmark (`RPO=0` `SyncMode::Full`):
//! 1. Live `target/release/rdb` PGWire v3 `c=16` & `c=1` point lookups + secondary-index lookup;
//! 2. Live `target/release/rdb` + `target/release/rdb-bench` `mysql-write c16` & `mysql-mixed c16` (`RPO=0`);
//! 3. `code-grapher` `repos_list` (100k symbols + 100k edges `GROUP BY repo_id`) via HTAP dense counter.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdb::embedded::{EmbeddedDb, EmbeddedOpts, SyncMode as EmbSync};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const TOKEN: &str = "bench-21-2-tok";

fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7,12,17,22,7,12,17,22,7,12,17,22,7,12,17,22,5,9,14,20,5,9,14,20,5,9,14,20,5,9,14,20,
        4,11,16,23,4,11,16,23,4,11,16,23,4,11,16,23,6,10,15,21,6,10,15,21,6,10,15,21,6,10,15,21,
    ];
    const K: [u32; 64] = [
        0xd76aa478,0xe8c7b756,0x242070db,0xc1bdceee,0xf57c0faf,0x4787c62a,0xa8304613,0xfd469501,
        0x698098d8,0x8b44f7af,0xffff5bb1,0x895cd7be,0x6b901122,0xfd987193,0xa679438e,0x49b40821,
        0xf61e2562,0xc040b340,0x265e5a51,0xe9b6c7aa,0xd62f105d,0x02441453,0xd8a1e681,0xe7d3fbc8,
        0x21e1cde6,0xc33707d6,0xf4d50d87,0x455a14ed,0xa9e3e905,0xfcefa3f8,0x676f02d9,0x8d2a4c8a,
        0xfffa3942,0x8771f681,0x6d9d6122,0xfde5380c,0xa4beea44,0x4bdecfa9,0xf6bb4b60,0xbebfbc70,
        0x289b7ec6,0xeaa127fa,0xd4ef3085,0x04881d05,0xd9d4d039,0xe6db99e5,0x1fa27cf8,0xc4ac5665,
        0xf4292244,0x432aff97,0xab9423a7,0xfc93a039,0x655b59c3,0x8f0ccc92,0xffeff47d,0x85845dd1,
        0x6fa87e4f,0xfe2ce6e0,0xa3014314,0x4e0811a1,0xf7537e82,0xbd3af235,0x2ad7d2bb,0xeb86d391,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 { msg.push(0); }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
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
    let mut out = String::with_capacity(32);
    for w in [a0, b0, c0, d0] { for b in w.to_le_bytes() { let _ = write!(out, "{b:02x}"); } }
    out
}

fn pct_ms(samples: &mut [f64], p: f64) -> f64 {
    if samples.is_empty() { return 0.0; }
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[((((samples.len() - 1) as f64) * p).round() as usize).min(samples.len() - 1)]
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
    let f = std::fs::File::create(err).unwrap();
    Command::new(bin)
        .args(["-config", conf.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::from(f))
        .spawn()
        .expect("spawn rdb")
}

async fn wait_tcp(addr: &str) {
    for _ in 0..150 {
        if TcpStream::connect(addr).await.is_ok() { return; }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("timeout waiting for {addr}");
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
            "--clients", &clients.to_string(), "--duration", &dur.to_string(),
            "--rows", "10000",
        ])
        .output()
        .expect("run rdb-bench");
    assert!(out.status.success(), "rdb-bench {workload} failed: {}", String::from_utf8_lossy(&out.stderr));
    let txt = String::from_utf8(out.stdout).unwrap();
    serde_json::json!({
        "ops_per_sec": parse_kv_f64(&txt, "ops/s="),
        "p50_ms": parse_kv_f64(&txt, "p50="),
        "p99_ms": parse_kv_f64(&txt, "p99="),
        "errors": parse_kv_f64(&txt, "errors=") as u64,
        "raw": txt.trim(),
    })
}

async fn pg_read_frame(s: &mut BufReader<TcpStream>, rbuf: &mut Vec<u8>) -> u8 {
    let mut h = [0u8; 5];
    s.read_exact(&mut h).await.unwrap();
    let mlen = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize - 4;
    rbuf.resize(mlen, 0);
    if mlen > 0 { s.read_exact(rbuf).await.unwrap(); }
    h[0]
}

async fn pg_connect(addr: &str) -> BufReader<TcpStream> {
    let s = TcpStream::connect(addr).await.unwrap();
    s.set_nodelay(true).unwrap();
    let mut s = BufReader::with_capacity(8192, s);
    let mut body = 196_608u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"user\0postgres\0database\0rdb\0\0");
    s.get_mut().write_all(&((body.len() + 4) as u32).to_be_bytes()).await.unwrap();
    s.get_mut().write_all(&body).await.unwrap();
    let (mut salt, mut pl) = ([0u8; 4], Vec::new());
    loop {
        let tag = pg_read_frame(&mut s, &mut pl).await;
        if tag == b'R' && pl.len() >= 8 && u32::from_be_bytes([pl[0], pl[1], pl[2], pl[3]]) == 5 {
            salt.copy_from_slice(&pl[4..8]); break;
        }
    }
    let mut inner = md5_hex(format!("{TOKEN}postgres").as_bytes()).into_bytes();
    inner.extend_from_slice(&salt);
    let pw = format!("md5{}\0", md5_hex(&inner));
    let mut pmsg = vec![b'p'];
    pmsg.extend_from_slice(&((pw.len() + 4) as u32).to_be_bytes());
    pmsg.extend_from_slice(pw.as_bytes());
    s.get_mut().write_all(&pmsg).await.unwrap();
    loop {
        let tag = pg_read_frame(&mut s, &mut pl).await;
        if tag == b'Z' { break; }
        assert_ne!(tag, b'E', "pg auth failed: {}", String::from_utf8_lossy(&pl));
    }
    s
}

async fn pg_query_reused(s: &mut BufReader<TcpStream>, sql: &str, wbuf: &mut Vec<u8>, rbuf: &mut Vec<u8>) -> usize {
    wbuf.clear();
    wbuf.push(b'Q');
    wbuf.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
    wbuf.extend_from_slice(sql.as_bytes());
    wbuf.push(0);
    s.get_mut().write_all(wbuf).await.unwrap();
    let mut rows = 0usize;
    loop {
        let tag = pg_read_frame(s, rbuf).await;
        if tag == b'D' { rows += 1; }
        if tag == b'E' { panic!("pg query err: {}", String::from_utf8_lossy(rbuf)); }
        if tag == b'Z' { return rows; }
    }
}

async fn pg_ext_pk_query(s: &mut BufReader<TcpStream>, sql: &str, param: &str, wbuf: &mut Vec<u8>, rbuf: &mut Vec<u8>) -> usize {
    wbuf.clear();
    // Parse (unnamed stmt)
    let p_len = 4 + 1 + sql.len() + 1 + 2;
    wbuf.push(b'P'); wbuf.extend_from_slice(&(p_len as u32).to_be_bytes());
    wbuf.push(0); wbuf.extend_from_slice(sql.as_bytes()); wbuf.push(0); wbuf.extend_from_slice(&0u16.to_be_bytes());
    // Bind (unnamed portal, 1 text param)
    let b_len = 4 + 1 + 1 + 2 + 2 + 4 + param.len() + 2;
    wbuf.push(b'B'); wbuf.extend_from_slice(&(b_len as u32).to_be_bytes());
    wbuf.extend_from_slice(&[0, 0, 0, 0, 0, 1]);
    wbuf.extend_from_slice(&(param.len() as i32).to_be_bytes());
    wbuf.extend_from_slice(param.as_bytes()); wbuf.extend_from_slice(&0u16.to_be_bytes());
    // Execute + Sync
    wbuf.push(b'E'); wbuf.extend_from_slice(&9u32.to_be_bytes()); wbuf.push(0); wbuf.extend_from_slice(&0u32.to_be_bytes());
    wbuf.extend_from_slice(&[b'S', 0, 0, 0, 4]);
    s.get_mut().write_all(wbuf).await.unwrap();
    let mut rows = 0usize;
    loop {
        let tag = pg_read_frame(s, rbuf).await;
        if tag == b'D' { rows += 1; }
        if tag == b'E' { panic!("pg ext err: {}", String::from_utf8_lossy(rbuf)); }
        if tag == b'Z' { return rows; }
    }
}

fn measure_fs_fdatasync_p50_ms(root: &Path) -> f64 {
    use std::io::Write;
    let p = root.join("fsync_probe.bin");
    let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&p).unwrap();
    let payload = [0xABu8; 4096];
    let mut lats = Vec::with_capacity(80);
    for _ in 0..80 {
        let t0 = Instant::now();
        f.write_all(&payload).unwrap();
        f.sync_data().unwrap();
        lats.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let _ = std::fs::remove_file(&p);
    (pct_ms(&mut lats, 0.50) * 1000.0).round() / 1000.0
}

async fn bench_pg_live(addr: &str) -> serde_json::Value {
    let mut admin = pg_connect(addr).await;
    let (mut wb, mut rb) = (Vec::with_capacity(256), Vec::with_capacity(512));
    pg_query_reused(&mut admin, "DROP TABLE IF EXISTS pg_point", &mut wb, &mut rb).await;
    pg_query_reused(&mut admin, "CREATE TABLE pg_point (pk BIGINT PRIMARY KEY, c1 VARCHAR(64), c2 BIGINT, c3 DOUBLE)", &mut wb, &mut rb).await;
    pg_query_reused(&mut admin, "CREATE INDEX idx_pgp_c2 ON pg_point (c2)", &mut wb, &mut rb).await;
    for chunk in (0..4000usize).step_by(200) {
        let vs: Vec<String> = (chunk..chunk + 200).map(|i| {
            let pk = (i + 1) as i64;
            format!("({pk}, 'val_{pk:05}', {}, {}.5)", pk % 500, pk)
        }).collect();
        pg_query_reused(&mut admin, &format!("INSERT INTO pg_point VALUES {}", vs.join(",")), &mut wb, &mut rb).await;
    }
    let idx_rows = pg_query_reused(&mut admin, "SELECT * FROM pg_point WHERE c2 = 42", &mut wb, &mut rb).await;
    assert_eq!(idx_rows, 8);
    // Verify PG Extended Query (Parse + Bind + Execute + Sync) fast path over TCP.
    let ext_rows = pg_ext_pk_query(&mut admin, "SELECT * FROM pg_point WHERE pk = $1", "42", &mut wb, &mut rb).await;
    assert_eq!(ext_rows, 1);
    let queries: Arc<Vec<String>> = Arc::new((1..=4000usize).map(|pk| format!("SELECT * FROM pg_point WHERE pk = {pk}")).collect());
    for i in 0..8 {
        assert_eq!(pg_query_reused(&mut admin, &queries[i], &mut wb, &mut rb).await, 1);
    }
    let mut c1_lats = Vec::with_capacity(500);
    for i in 0..500usize {
        let t0 = Instant::now();
        assert_eq!(pg_query_reused(&mut admin, &queries[(i * 31) % 4000], &mut wb, &mut rb).await, 1);
        c1_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let c1_p50 = pct_ms(&mut c1_lats, 0.50);

    let stop = Arc::new(AtomicBool::new(false));
    let (t_start, mut handles) = (Instant::now(), Vec::new());
    for cid in 0..16usize {
        let (a, st, qs) = (addr.to_string(), Arc::clone(&stop), Arc::clone(&queries));
        handles.push(tokio::spawn(async move {
            let mut sock = pg_connect(&a).await;
            let (mut w, mut r, mut ops, mut lats) = (Vec::with_capacity(128), Vec::with_capacity(512), 0u64, Vec::with_capacity(4096));
            while !st.load(Ordering::Relaxed) {
                let idx = ((cid as u64 * 997 + ops * 31) % 4000) as usize;
                let t0 = Instant::now();
                assert_eq!(pg_query_reused(&mut sock, &qs[idx], &mut w, &mut r).await, 1);
                if ops % 16 == 0 { lats.push(t0.elapsed().as_secs_f64() * 1000.0); }
                ops += 1;
            }
            (ops, lats)
        }));
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    stop.store(true, Ordering::Relaxed);
    let (mut total_ops, mut all_lats) = (0u64, Vec::new());
    for h in handles { let (o, l) = h.await.unwrap(); total_ops += o; all_lats.extend(l); }
    let qps = total_ops as f64 / t_start.elapsed().as_secs_f64();
    let (p50, p99) = (pct_ms(&mut all_lats, 0.50), pct_ms(&mut all_lats, 0.99));
    serde_json::json!({
        "clients": 16, "ops": total_ops, "qps": (qps * 10.0).round() / 10.0,
        "c1_p50_ms": (c1_p50 * 10000.0).round() / 10000.0,
        "c16_p50_ms": (p50 * 10000.0).round() / 10000.0,
        "c16_p99_ms": (p99 * 10000.0).round() / 10000.0,
        "sec_idx_rows_verified": idx_rows,
        "extended_pk_verified": ext_rows == 1
    })
}

async fn bench_repos_list(root: &Path) -> serde_json::Value {
    let dir = root.join("cg_repos_list");
    let _ = std::fs::remove_dir_all(&dir);
    let db = EmbeddedDb::open(&dir, EmbeddedOpts { synchronous: EmbSync::Off, ..Default::default() }).unwrap();
    let c = db.connect();
    for ddl in [
        "CREATE TABLE symbols (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, file_path TEXT NOT NULL, line_no INTEGER NOT NULL)",
        "CREATE INDEX idx_sym_repo ON symbols (repo_id)",
        "CREATE TABLE edges (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, src_id INTEGER NOT NULL, dst_id INTEGER NOT NULL, kind TEXT NOT NULL)",
        "CREATE INDEX idx_edge_repo ON edges (repo_id)",
    ] { c.execute(ddl, &[]).await.unwrap(); }
    let n = 100_000usize;
    for chunk in (0..n).step_by(500) {
        let end = (chunk + 500).min(n);
        let (mut sv, mut ev) = (Vec::with_capacity(end - chunk), Vec::with_capacity(end - chunk));
        for i in chunk..end {
            let (id, rid) = ((i + 1) as i64, (i % 14) as i64 + 1);
            sv.push(format!("({id},{rid},'fn_sym_{id:06}','function','src/m_{}.rs',{})", i % 50, i % 400));
            ev.push(format!("({id},{rid},{id},{},'calls')", ((i * 7 + 13) % n) + 1));
        }
        c.execute(&format!("INSERT INTO symbols VALUES {}", sv.join(",")), &[]).await.unwrap();
        c.execute(&format!("INSERT INTO edges VALUES {}", ev.join(",")), &[]).await.unwrap();
    }
    let t_cold = Instant::now();
    let r1 = c.query("SELECT repo_id, COUNT(*) FROM symbols GROUP BY repo_id", &[]).await.unwrap();
    let r2 = c.query("SELECT repo_id, COUNT(*) FROM edges GROUP BY repo_id", &[]).await.unwrap();
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    assert_eq!((r1.rows.len(), r2.rows.len()), (14, 14));
    let mut lats = Vec::with_capacity(40);
    for _ in 0..40 {
        let t0 = Instant::now();
        let a = c.query("SELECT repo_id, COUNT(*) FROM symbols GROUP BY repo_id", &[]).await.unwrap();
        let b = c.query("SELECT repo_id, COUNT(*) FROM edges GROUP BY repo_id", &[]).await.unwrap();
        assert_eq!((a.rows.len(), b.rows.len()), (14, 14));
        lats.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let (p50, p99) = (pct_ms(&mut lats, 0.50), pct_ms(&mut lats, 0.99));
    drop(c); drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    serde_json::json!({
        "rows_total": 200_000, "baseline_19_1_p50_ms": 6.901,
        "cold_build_ms": (cold_ms * 100.0).round() / 100.0,
        "warm_p50_ms": (p50 * 1000.0).round() / 1000.0, "warm_p99_ms": (p99 * 1000.0).round() / 1000.0,
        "speedup_x": ((6.901 / p50.max(1e-6)) * 10.0).round() / 10.0
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 16)]
async fn main() {
    let rdb_bin = Path::new("/root/rdb/target/release/rdb");
    let bench_bin = Path::new("/root/rdb/target/release/rdb-bench");
    assert!(rdb_bin.exists() && bench_bin.exists());
    let root = PathBuf::from(format!("/tmp/rdb_bench_21_2_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let base = find_port_block();
    let (conf, data, err) = (root.join("conf.yaml"), root.join("data"), root.join("err.log"));
    std::fs::write(&conf, format!(
        "bind: \"127.0.0.1:{base}\"\nstore_path: \"{}\"\n\
         raft_bind_address: \"127.0.0.1:{}\"\nraft_http_bind_address: \"127.0.0.1:{}\"\n\
         monitor_addr: \"127.0.0.1:{}\"\nraft_token: \"{TOKEN}\"\n\
         mysql_bind: \"127.0.0.1:{}\"\nmysql_password: \"{TOKEN}\"\n\
         pg_bind: \"127.0.0.1:{}\"\npg_password: \"{TOKEN}\"\n\
         cluster_mode: standalone\nkeyspace_layout: ordered_native\n",
        data.display(), base + 1, base + 2, base + 3, base + 6, base + 12,
    )).unwrap();
    let mut child = spawn_rdb(rdb_bin, &conf, &err);
    let (mysql_addr, pg_addr) = (format!("127.0.0.1:{}", base + 6), format!("127.0.0.1:{}", base + 12));
    wait_tcp(&mysql_addr).await;
    wait_tcp(&pg_addr).await;

    let pg = bench_pg_live(&pg_addr).await;
    let mysql_point = run_rdb_bench_mysql(bench_bin, &mysql_addr, "mysql-point", 16, 4);
    let mysql_mixed_c16 = run_rdb_bench_mysql(bench_bin, &mysql_addr, "mysql-mixed", 16, 5);
    let mysql_mixed_c32 = run_rdb_bench_mysql(bench_bin, &mysql_addr, "mysql-mixed", 32, 5);
    let mysql_write_c16 = run_rdb_bench_mysql(bench_bin, &mysql_addr, "mysql-write", 16, 5);
    let mysql_write_c32 = run_rdb_bench_mysql(bench_bin, &mysql_addr, "mysql-write", 32, 5);
    let _ = child.kill();
    let _ = child.wait();

    let fs_fdatasync_p50_ms = measure_fs_fdatasync_p50_ms(&root);
    let repos = bench_repos_list(&root).await;
    let _ = std::fs::remove_dir_all(&root);
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
        "todo": "21-2",
        "host_fs_fdatasync_p50_ms": fs_fdatasync_p50_ms,
        "code_grapher_repos_list": repos,
        "pgwire_point_c16": pg,
        "mysql_point_c16": mysql_point,
        "mysql_mixed_c16_rpo0": mysql_mixed_c16,
        "mysql_mixed_c32_rpo0": mysql_mixed_c32,
        "mysql_write_c16_rpo0": mysql_write_c16,
        "mysql_write_c32_rpo0": mysql_write_c32,
    })).unwrap());
}
