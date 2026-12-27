//! Release `SyncMode::Full` real-`fdatasync` benchmark for `33-3`:
//! 1. S3 Standalone `BlobPack` 1,000-key `DeleteObjects` (`>= 50k keys/s & >= 50x`);
//! 2. Hrana `/v3/pipeline` & UDS `RDBB` pinned 100-stmt DML pipeline (`>= 25k ops/s & >= 25x`);
//! 3. PGWire Extended TCP 100-op DML write pipeline (`>= 25k ops/s & >= 25x`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rdb::conf::Config;
use rdb::s3::object as s3_obj;
use rdb::sql::exec::{self as sql_exec, ExecOutcome, SqlSession};
use rdb::sql::hrana::{
    baton::{checkout_pinned_session, create_runtime},
    exec::{run_pipeline_in_db, run_pipeline_pinned, PipelineOutcome, StreamStmtCache},
    proto::{HranaValue, PipelineReq, StmtReq, StreamReq, StreamResult},
};
use rdb::sql::parse::parse_statement;
use rdb::sql::pg::{serve as pg_serve, wire::md5_password_hash};
use rdb::state::{stub_raft, Mode, Shared};
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::store;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

type BenchRes<T> = Result<T, String>;

fn r1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn r2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }

fn mk_tmp(tag: &str) -> BenchRes<PathBuf> {
    let dir = std::env::temp_dir().join(format!("rdb-bench-33-3-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {tag}: {e}"))?;
    Ok(dir)
}

fn open_shared_at(dir: &Path, pg_pw: &str) -> BenchRes<Arc<Shared>> {
    let conf = Config {
        bind: "127.0.0.1:0".into(),
        store_path: dir.to_string_lossy().into_owned(),
        pg_password: pg_pw.into(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let st_raw = store::open(&dir.join("store").to_string_lossy())?;
    if store::open_sync_mode(&st_raw) != store::SyncMode::Full {
        return Err("store must run in SyncMode::Full".into());
    }
    let st = Arc::new(st_raw);
    let mut raft = stub_raft(&conf);
    raft.local_sink = Some(Arc::clone(&st));
    let sh = Arc::new(Shared {
        mode: Mode::Normal,
        store: st,
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(raft)),
        monitor: Arc::new(rdb::monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
        conf,
    });
    rdb::state::hydrate_local_catalog(&sh);
    Ok(sh)
}

async fn sql_run(sh: &Arc<Shared>, sess: &mut SqlSession, sql: &str) -> BenchRes<ExecOutcome> {
    let stmt = parse_statement(sql).map_err(|e| e.msg)?;
    sql_exec::execute(sh, sess, stmt).await.map_err(|e| e.msg)
}

fn bench_s3_blob_pack_delete() -> BenchRes<(f64, f64, f64, bool)> {
    let dir = mk_tmp("s3-del")?;
    let store = s3_obj::open(&dir).map_err(|e| e.to_string())?;
    s3_obj::create_bucket(&store, "bkt").map_err(|e| e.to_string())?;

    let payload = [0x42u8; 64];
    let ser_n = 80usize;
    let mut ser_keys = Vec::with_capacity(ser_n);
    for i in 0..ser_n {
        let k = format!("ser/k{i:04}.bin");
        s3_obj::put_packed(&store, "bkt", &k, &payload, "\"e\"", "application/octet-stream")
            .map_err(|e| e.to_string())?;
        ser_keys.push(k);
    }
    let t_ser = Instant::now();
    for k in &ser_keys {
        if !s3_obj::delete_checked(&store, "bkt", k).map_err(|e| e.to_string())? {
            return Err("serial delete miss".into());
        }
    }
    let ser_ks = (ser_n as f64) / t_ser.elapsed().as_secs_f64().max(1e-9);

    let rounds = 3usize;
    let batch_n = 1000usize;
    let mut all_batches: Vec<Vec<String>> = Vec::with_capacity(rounds);
    for r in 0..rounds {
        let mut keys = Vec::with_capacity(batch_n);
        for i in 0..batch_n {
            let k = format!("bat/r{r}/k{i:04}.bin");
            s3_obj::put_packed(&store, "bkt", &k, &payload, "\"e\"", "application/octet-stream")
                .map_err(|e| e.to_string())?;
            keys.push(k);
        }
        all_batches.push(keys);
    }
    let t_bat = Instant::now();
    for keys in &all_batches {
        let res = s3_obj::delete_batch_checked(&store, "bkt", keys);
        if res.len() != batch_n || !res.iter().all(|r| matches!(r, Ok(true))) {
            return Err("batch delete integrity failed".into());
        }
    }
    let bat_ks = ((rounds * batch_n) as f64) / t_bat.elapsed().as_secs_f64().max(1e-9);
    let page = s3_obj::list(&store, "bkt", "", "", 16).map_err(|e| e.to_string())?;
    let clean = page.objects.is_empty();
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok((ser_ks, bat_ks, bat_ks / ser_ks.max(1e-9), clean))
}

async fn bench_hrana_dml_pipeline() -> BenchRes<(f64, f64, f64, f64, bool)> {
    let dir = mk_tmp("hrana-dml")?;
    let sh = open_shared_at(&dir, "")?;
    let mut sess = SqlSession::default();
    sql_run(&sh, &mut sess, "CREATE TABLE h_dml (id INT PRIMARY KEY, v INT NOT NULL)").await?;
    let rt = create_runtime(32, Duration::from_secs(60));

    let ser_n = 80i64;
    let mut ser_baton: Option<String> = None;
    let t_ser = Instant::now();
    for i in 1..=ser_n {
        let req = PipelineReq {
            baton: ser_baton.take(),
            requests: vec![StreamReq::Execute {
                stmt: StmtReq {
                    sql: Some("INSERT INTO h_dml VALUES (?, ?)".into()),
                    args: vec![HranaValue::Integer { value: i }, HranaValue::Integer { value: i }],
                    want_rows: Some(false),
                    ..Default::default()
                },
            }],
        };
        let PipelineOutcome::Ok(resp) = run_pipeline_in_db(&sh, &rt, req, "127.0.0.1", None).await else {
            return Err("serial hrana pipeline failed".into());
        };
        if !matches!(resp.results.first(), Some(StreamResult::Ok { .. })) {
            return Err("serial hrana stmt error".into());
        }
        ser_baton = resp.baton;
    }
    let ser_ops = (ser_n as f64) / t_ser.elapsed().as_secs_f64().max(1e-9);

    let rounds = 10i64;
    let per_round = 100i64;
    let mut baton: Option<String> = None;
    let t_bat = Instant::now();
    for r in 0..rounds {
        let mut reqs = Vec::with_capacity(per_round as usize);
        for j in 0..per_round {
            let id = 10_000 + r * per_round + j;
            reqs.push(StreamReq::Execute {
                stmt: StmtReq {
                    sql: Some("INSERT INTO h_dml VALUES (?, ?)".into()),
                    args: vec![HranaValue::Integer { value: id }, HranaValue::Integer { value: id }],
                    want_rows: Some(false),
                    ..Default::default()
                },
            });
        }
        let PipelineOutcome::Ok(resp) = run_pipeline_in_db(&sh, &rt, PipelineReq { baton: baton.take(), requests: reqs }, "127.0.0.1", None).await else {
            return Err("batch hrana pipeline failed".into());
        };
        if resp.results.len() != per_round as usize || !resp.results.iter().all(|x| matches!(x, StreamResult::Ok { .. })) {
            return Err("batch hrana stmt error".into());
        }
        baton = resp.baton;
    }
    let bat_ops = ((rounds * per_round) as f64) / t_bat.elapsed().as_secs_f64().max(1e-9);

    // UDS RDBB pinned session 100-stmt DML pipeline
    let mut pinned = checkout_pinned_session(&sh.sql_ts, &rt, "127.0.0.1", None).map_err(|e| e.message)?;
    let mut cache: Option<StreamStmtCache> = None;
    let t_pin = Instant::now();
    for r in 0..rounds {
        let mut reqs = Vec::with_capacity(per_round as usize);
        for j in 0..per_round {
            let id = 20_000 + r * per_round + j;
            reqs.push(StreamReq::Execute {
                stmt: StmtReq {
                    sql: Some("INSERT INTO h_dml VALUES (?, ?)".into()),
                    args: vec![HranaValue::Integer { value: id }, HranaValue::Integer { value: id }],
                    want_rows: Some(false),
                    ..Default::default()
                },
            });
        }
        let ps = pinned.session.as_mut().ok_or("pinned session missing")?;
        let (_, res) = run_pipeline_pinned(&sh, ps, PipelineReq { baton: None, requests: reqs }, &mut cache).await;
        if res.len() != per_round as usize || !res.iter().all(|x| matches!(x, StreamResult::Ok { .. })) {
            return Err("pinned hrana stmt error".into());
        }
    }
    let pin_ops = ((rounds * per_round) as f64) / t_pin.elapsed().as_secs_f64().max(1e-9);
    drop(pinned);

    // Cold reopen RPO=0 check
    drop(sh);
    let sh2 = open_shared_at(&dir, "")?;
    let mut s2 = SqlSession::default();
    let ExecOutcome::Rows { rows, .. } = sql_run(&sh2, &mut s2, "SELECT COUNT(*) FROM h_dml").await? else {
        return Err("expected count row".into());
    };
    let expected = ser_n + rounds * per_round * 2;
    let rpo0 = format!("{:?}", rows[0]) == format!("[Int({expected})]");
    drop(sh2);
    let _ = std::fs::remove_dir_all(&dir);
    Ok((ser_ops, bat_ops, bat_ops / ser_ops.max(1e-9), pin_ops, rpo0))
}

fn pg_frame(tag: u8, pay: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + pay.len());
    out.push(tag);
    out.extend_from_slice(&((pay.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(pay);
    out
}

fn pg_bind_exec_2(stmt: &str, a: &str, b: &str) -> Vec<u8> {
    let mut bp = vec![0u8];
    bp.extend_from_slice(stmt.as_bytes()); bp.push(0);
    bp.extend_from_slice(&0i16.to_be_bytes());
    bp.extend_from_slice(&2i16.to_be_bytes());
    bp.extend_from_slice(&(a.len() as i32).to_be_bytes()); bp.extend_from_slice(a.as_bytes());
    bp.extend_from_slice(&(b.len() as i32).to_be_bytes()); bp.extend_from_slice(b.as_bytes());
    bp.extend_from_slice(&0i16.to_be_bytes());
    let mut out = pg_frame(b'B', &bp);
    out.extend_from_slice(&pg_frame(b'E', &[0, 0, 0, 0, 0]));
    out
}

async fn pg_read_tag(r: &mut BufReader<tokio::net::tcp::OwnedReadHalf>, buf: &mut Vec<u8>) -> BenchRes<u8> {
    let mut hdr = [0u8; 5];
    r.read_exact(&mut hdr).await.map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    buf.resize(len.saturating_sub(4), 0);
    r.read_exact(buf).await.map_err(|e| e.to_string())?;
    Ok(hdr[0])
}

async fn bench_pg_dml_pipeline() -> BenchRes<(f64, f64, f64, bool)> {
    let pw = "bench-pg-33-3-ephemeral";
    let dir = mk_tmp("pg-dml")?;
    let sh = open_shared_at(&dir, pw)?;
    let mut sess = SqlSession::default();
    sql_run(&sh, &mut sess, "CREATE TABLE pg_dml (id INT PRIMARY KEY, v INT NOT NULL)").await?;

    let listener = pg_serve::bind("127.0.0.1:0")?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let srv = tokio::spawn(pg_serve::serve(listener, Arc::clone(&sh)));

    let sock = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let _ = sock.set_nodelay(true);
    let (rh, mut wh) = sock.into_split();
    let mut rd = BufReader::with_capacity(64 * 1024, rh);
    let mut fbuf = Vec::with_capacity(256);

    let mut sp = Vec::new();
    sp.extend_from_slice(&196_608u32.to_be_bytes());
    sp.extend_from_slice(b"user\0postgres\0database\0rdb\0\0");
    let mut sframe = ((sp.len() + 4) as u32).to_be_bytes().to_vec();
    sframe.extend_from_slice(&sp);
    wh.write_all(&sframe).await.map_err(|e| e.to_string())?;
    loop {
        let tag = pg_read_tag(&mut rd, &mut fbuf).await?;
        if tag == b'R' && fbuf.len() == 8 && u32::from_be_bytes([fbuf[0], fbuf[1], fbuf[2], fbuf[3]]) == 5 {
            let mut pb = md5_password_hash("postgres", pw, [fbuf[4], fbuf[5], fbuf[6], fbuf[7]]).into_bytes();
            pb.push(0);
            wh.write_all(&pg_frame(b'p', &pb)).await.map_err(|e| e.to_string())?;
        } else if tag == b'Z' { break; }
    }

    let mut init = pg_frame(b'P', b"ins\0INSERT INTO pg_dml VALUES ($1, $2)\0\0\0");
    init.extend_from_slice(&pg_frame(b'S', &[]));
    wh.write_all(&init).await.map_err(|e| e.to_string())?;
    while pg_read_tag(&mut rd, &mut fbuf).await? != b'Z' {}

    let ser_n = 80i64;
    let t_ser = Instant::now();
    for i in 1..=ser_n {
        let is = i.to_string();
        let mut msg = pg_bind_exec_2("ins", &is, &is);
        msg.extend_from_slice(&pg_frame(b'S', &[]));
        wh.write_all(&msg).await.map_err(|e| e.to_string())?;
        loop {
            let tag = pg_read_tag(&mut rd, &mut fbuf).await?;
            if tag == b'E' { return Err(format!("pg serial err: {}", String::from_utf8_lossy(&fbuf))); }
            if tag == b'Z' { break; }
        }
    }
    let ser_ops = (ser_n as f64) / t_ser.elapsed().as_secs_f64().max(1e-9);

    let rounds = 10i64;
    let per_round = 100i64;
    let t_bat = Instant::now();
    for r in 0..rounds {
        let mut pipe = Vec::with_capacity(per_round as usize * 48);
        for j in 0..per_round {
            let id = (10_000 + r * per_round + j).to_string();
            pipe.extend_from_slice(&pg_bind_exec_2("ins", &id, &id));
        }
        pipe.extend_from_slice(&pg_frame(b'S', &[]));
        wh.write_all(&pipe).await.map_err(|e| e.to_string())?;
        let mut cc = 0i64;
        loop {
            let tag = pg_read_tag(&mut rd, &mut fbuf).await?;
            if tag == b'E' { return Err(format!("pg pipe err: {}", String::from_utf8_lossy(&fbuf))); }
            if tag == b'C' { cc += 1; }
            if tag == b'Z' { break; }
        }
        if cc != per_round { return Err(format!("expected {per_round} CommandComplete, got {cc}")); }
    }
    let bat_ops = ((rounds * per_round) as f64) / t_bat.elapsed().as_secs_f64().max(1e-9);
    let _ = wh.write_all(&pg_frame(b'X', &[])).await;
    drop(wh);
    drop(rd);
    srv.abort();
    let _ = srv.await;
    for _ in 0..50 {
        if Arc::strong_count(&sh) <= 1 { break; }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(sh);

    let sh2 = open_shared_at(&dir, pw)?;
    let mut s2 = SqlSession::default();
    let ExecOutcome::Rows { rows, .. } = sql_run(&sh2, &mut s2, "SELECT COUNT(*) FROM pg_dml").await? else {
        return Err("expected pg count".into());
    };
    let expected = ser_n + rounds * per_round;
    let rpo0 = format!("{:?}", rows[0]) == format!("[Int({expected})]");
    drop(sh2);
    let _ = std::fs::remove_dir_all(&dir);
    Ok((ser_ops, bat_ops, bat_ops / ser_ops.max(1e-9), rpo0))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (s3_ser, s3_bat, s3_sp, s3_clean) = bench_s3_blob_pack_delete()?;
    let (h_ser, h_bat, h_sp, h_pin, h_rpo0) = bench_hrana_dml_pipeline().await?;
    let (pg_ser, pg_bat, pg_sp, pg_rpo0) = bench_pg_dml_pipeline().await?;

    let report = json!({
        "todo": "33-3",
        "sync_mode": "Full (real fdatasync, RPO=0)",
        "s3_blob_pack_delete_1k": {
            "serial_keys_per_sec": r1(s3_ser),
            "batch_keys_per_sec": r1(s3_bat),
            "speedup": r2(s3_sp),
            "bucket_empty_after_delete": s3_clean,
            "gate_ok": s3_bat >= 50_000.0 && s3_sp >= 50.0 && s3_clean
        },
        "hrana_100_dml_pipeline": {
            "serial_ops_per_sec": r1(h_ser),
            "batch_ops_per_sec": r1(h_bat),
            "speedup": r2(h_sp),
            "uds_pinned_ops_per_sec": r1(h_pin),
            "uds_pinned_speedup": r2(h_pin / h_ser.max(1e-9)),
            "cold_reopen_rpo0": h_rpo0,
            "gate_ok": h_bat >= 25_000.0 && h_sp >= 25.0 && h_rpo0
        },
        "pgwire_tcp_100_dml_pipeline": {
            "serial_ops_per_sec": r1(pg_ser),
            "batch_ops_per_sec": r1(pg_bat),
            "speedup": r2(pg_sp),
            "cold_reopen_rpo0": pg_rpo0,
            "gate_ok": pg_bat >= 25_000.0 && pg_sp >= 25.0 && pg_rpo0
        }
    });
    let out = serde_json::to_string_pretty(&report)?;
    println!("{out}");
    std::fs::create_dir_all("evidence")?;
    std::fs::write("evidence/33-3-s3-hrana-pg-dml-perf.json", &out)?;
    if !(s3_bat >= 50_000.0 && s3_sp >= 50.0 && s3_clean
        && h_bat >= 25_000.0 && h_sp >= 25.0 && h_rpo0
        && pg_bat >= 25_000.0 && pg_sp >= 25.0 && pg_rpo0)
    {
        return Err("33-3 perf gate failed".into());
    }
    Ok(())
}
