//! Round-9 (Initiative 33) unified 20x+ Release benchmark (`33-4`, SyncMode::Full RPO=0).
//! Strictly panic-free error propagation (`0 unwrap/expect`); real disk `fdatasync` on every write.

#[path = "../round9_es_amqp.rs"]
mod es_amqp;

use std::sync::Arc;
use std::time::{Duration, Instant};

use es_amqp::{mk_tmp, open_shared_at, BenchRes};
use rdb::s3::object as s3_obj;
use rdb::sql::exec::{self as sql_exec, ExecOutcome, SqlSession};
use rdb::sql::hrana::{
    baton::{checkout_pinned_session, create_runtime},
    exec::{run_pipeline_in_db, run_pipeline_pinned, PipelineOutcome, StreamStmtCache},
    proto::{HranaValue, PipelineReq, StmtReq, StreamReq, StreamResult},
};
use rdb::sql::parse::parse_statement;
use rdb::sql::pg::{serve as pg_serve, wire::md5_password_hash};
use rdb::state::Shared;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

fn r1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn r2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }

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
        s3_obj::put_packed(&store, "bkt", &k, &payload, "\"e\"", "application/octet-stream").map_err(|e| e.to_string())?;
        ser_keys.push(k);
    }
    let t_ser = Instant::now();
    for k in &ser_keys {
        if !s3_obj::delete_checked(&store, "bkt", k).map_err(|e| e.to_string())? {
            return Err("serial delete miss".into());
        }
    }
    let ser_ks = (ser_n as f64) / t_ser.elapsed().as_secs_f64().max(1e-9);

    let (rounds, batch_n) = (3usize, 1000usize);
    let mut batches = Vec::with_capacity(rounds);
    for r in 0..rounds {
        let mut keys = Vec::with_capacity(batch_n);
        for i in 0..batch_n {
            let k = format!("bat/r{r}/k{i:04}.bin");
            s3_obj::put_packed(&store, "bkt", &k, &payload, "\"e\"", "application/octet-stream").map_err(|e| e.to_string())?;
            keys.push(k);
        }
        batches.push(keys);
    }
    let t_bat = Instant::now();
    for keys in &batches {
        let res = s3_obj::delete_batch_checked(&store, "bkt", keys);
        if res.len() != batch_n || !res.iter().all(|r| matches!(r, Ok(true))) {
            return Err("s3 batch delete integrity failed".into());
        }
    }
    let bat_ks = ((rounds * batch_n) as f64) / t_bat.elapsed().as_secs_f64().max(1e-9);
    let clean = s3_obj::list(&store, "bkt", "", "", 16).map_err(|e| e.to_string())?.objects.is_empty();
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok((ser_ks, bat_ks, bat_ks / ser_ks.max(1e-9), clean))
}

async fn bench_hrana_dml() -> BenchRes<(f64, f64, f64, f64, bool)> {
    let dir = mk_tmp("hrana-dml")?;
    let sh = open_shared_at(&dir, "")?;
    let mut sess = SqlSession::default();
    sql_run(&sh, &mut sess, "CREATE TABLE h_dml (id INT PRIMARY KEY, v INT NOT NULL)").await?;
    let rt = create_runtime(32, Duration::from_secs(60));

    let ser_n = 80i64;
    let mut sb: Option<String> = None;
    let t_ser = Instant::now();
    for i in 1..=ser_n {
        let req = PipelineReq {
            baton: sb.take(),
            requests: vec![StreamReq::Execute {
                stmt: StmtReq {
                    sql: Some("INSERT INTO h_dml VALUES (?, ?)".into()),
                    args: vec![HranaValue::Integer { value: i }, HranaValue::Integer { value: i }],
                    want_rows: Some(false), ..Default::default()
                },
            }],
        };
        let PipelineOutcome::Ok(resp) = run_pipeline_in_db(&sh, &rt, req, "127.0.0.1", None).await else {
            return Err("serial hrana pipeline failed".into());
        };
        if !matches!(resp.results.first(), Some(StreamResult::Ok { .. })) {
            return Err("serial hrana stmt err".into());
        }
        sb = resp.baton;
    }
    let ser_ops = (ser_n as f64) / t_ser.elapsed().as_secs_f64().max(1e-9);

    let (rounds, per_r) = (10i64, 100i64);
    let mut baton: Option<String> = None;
    let t_bat = Instant::now();
    for r in 0..rounds {
        let reqs: Vec<StreamReq> = (0..per_r).map(|j| {
            let id = 10_000 + r * per_r + j;
            StreamReq::Execute {
                stmt: StmtReq {
                    sql: Some("INSERT INTO h_dml VALUES (?, ?)".into()),
                    args: vec![HranaValue::Integer { value: id }, HranaValue::Integer { value: id }],
                    want_rows: Some(false), ..Default::default()
                },
            }
        }).collect();
        let PipelineOutcome::Ok(resp) = run_pipeline_in_db(&sh, &rt, PipelineReq { baton: baton.take(), requests: reqs }, "127.0.0.1", None).await else {
            return Err("batch hrana pipeline failed".into());
        };
        if resp.results.len() != per_r as usize || !resp.results.iter().all(|x| matches!(x, StreamResult::Ok { .. })) {
            return Err("batch hrana stmt err".into());
        }
        baton = resp.baton;
    }
    let bat_ops = ((rounds * per_r) as f64) / t_bat.elapsed().as_secs_f64().max(1e-9);

    let mut pinned = checkout_pinned_session(&sh.sql_ts, &rt, "127.0.0.1", None).map_err(|e| e.message)?;
    let mut cache: Option<StreamStmtCache> = None;
    let t_pin = Instant::now();
    for r in 0..rounds {
        let reqs: Vec<StreamReq> = (0..per_r).map(|j| {
            let id = 20_000 + r * per_r + j;
            StreamReq::Execute {
                stmt: StmtReq {
                    sql: Some("INSERT INTO h_dml VALUES (?, ?)".into()),
                    args: vec![HranaValue::Integer { value: id }, HranaValue::Integer { value: id }],
                    want_rows: Some(false), ..Default::default()
                },
            }
        }).collect();
        let ps = pinned.session.as_mut().ok_or("pinned missing")?;
        let (_, res) = run_pipeline_pinned(&sh, ps, PipelineReq { baton: None, requests: reqs }, &mut cache).await;
        if res.len() != per_r as usize || !res.iter().all(|x| matches!(x, StreamResult::Ok { .. })) {
            return Err("pinned hrana stmt err".into());
        }
    }
    let pin_ops = ((rounds * per_r) as f64) / t_pin.elapsed().as_secs_f64().max(1e-9);
    drop(pinned);
    drop(sh);
    let sh2 = open_shared_at(&dir, "")?;
    let mut s2 = SqlSession::default();
    let ExecOutcome::Rows { rows, .. } = sql_run(&sh2, &mut s2, "SELECT COUNT(*) FROM h_dml").await? else {
        return Err("hrana reopen count missing".into());
    };
    let expected = ser_n + rounds * per_r * 2;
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
    bp.extend_from_slice(&0i16.to_be_bytes()); bp.extend_from_slice(&2i16.to_be_bytes());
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

async fn bench_pg_tcp_dml() -> BenchRes<(f64, f64, f64, bool)> {
    let pw = "bench-pg-33-4-ephemeral";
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

    let mut sp = 196_608u32.to_be_bytes().to_vec();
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
        let s = i.to_string();
        let mut msg = pg_bind_exec_2("ins", &s, &s);
        msg.extend_from_slice(&pg_frame(b'S', &[]));
        wh.write_all(&msg).await.map_err(|e| e.to_string())?;
        loop {
            let tag = pg_read_tag(&mut rd, &mut fbuf).await?;
            if tag == b'E' { return Err("pg serial err".into()); }
            if tag == b'Z' { break; }
        }
    }
    let ser_ops = (ser_n as f64) / t_ser.elapsed().as_secs_f64().max(1e-9);

    let (rounds, per_r) = (10i64, 100i64);
    let t_bat = Instant::now();
    for r in 0..rounds {
        let mut pipe = Vec::with_capacity(per_r as usize * 48);
        for j in 0..per_r {
            let id = (10_000 + r * per_r + j).to_string();
            pipe.extend_from_slice(&pg_bind_exec_2("ins", &id, &id));
        }
        pipe.extend_from_slice(&pg_frame(b'S', &[]));
        wh.write_all(&pipe).await.map_err(|e| e.to_string())?;
        let mut cc = 0i64;
        loop {
            let tag = pg_read_tag(&mut rd, &mut fbuf).await?;
            if tag == b'E' { return Err("pg pipe err".into()); }
            if tag == b'C' { cc += 1; }
            if tag == b'Z' { break; }
        }
        if cc != per_r { return Err(format!("pg cc mismatch: {cc}")); }
    }
    let bat_ops = ((rounds * per_r) as f64) / t_bat.elapsed().as_secs_f64().max(1e-9);
    let _ = wh.write_all(&pg_frame(b'X', &[])).await;
    drop((wh, rd));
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
        return Err("pg reopen count missing".into());
    };
    let expected = ser_n + rounds * per_r;
    let rpo0 = format!("{:?}", rows[0]) == format!("[Int({expected})]");
    drop(sh2);
    let _ = std::fs::remove_dir_all(&dir);
    Ok((ser_ops, bat_ops, bat_ops / ser_ops.max(1e-9), rpo0))
}

fn parse_out_arg() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--json" || a == "--json-out" { return args.next(); }
        if let Some(p) = a.strip_prefix("--json=").or_else(|| a.strip_prefix("--json-out=")) {
            return Some(p.to_string());
        }
    }
    None
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let es = es_amqp::bench_es_bulk_update_and_mget().await?;
    let amqp = es_amqp::bench_amqp_tx_dlx_and_extent().await?;
    let (s3_ser, s3_bat, s3_sp, s3_clean) = bench_s3_blob_pack_delete()?;
    let (h_ser, h_bat, h_sp, h_pin, h_rpo0) = bench_hrana_dml().await?;
    let (pg_ser, pg_bat, pg_sp, pg_rpo0) = bench_pg_tcp_dml().await?;
    let all_ok = es.parity_ok && amqp.integrity_ok && s3_clean && h_rpo0 && pg_rpo0;

    let report = json!({
        "todo": "33-4",
        "sync_mode": "SyncMode::Full (real fdatasync, RPO=0)",
        "baselines": {
            "es_bulk_update_serial_docs_s": r1(es.upd_ser_dps),
            "es_mget_500_cold_serial_ms": r2(es.mget_cold_ser_ms),
            "es_mget_500_warm_serial_ms": r2(es.mget_warm_ser_ms),
            "amqp_tx_commit_serial_msgs_s": r1(amqp.tx_ser_mps),
            "amqp_nack_dlx_serial_msgs_s": r1(amqp.dlx_ser_mps),
            "s3_blob_pack_delete_serial_keys_s": r1(s3_ser),
            "hrana_dml_serial_ops_s": r1(h_ser),
            "pgwire_tcp_dml_serial_ops_s": r1(pg_ser)
        },
        "round9_metrics": {
            "es_bulk_update_100_docs_s": r1(es.upd_bat_dps),
            "es_bulk_update_speedup": r2(es.upd_speedup),
            "es_bulk_update_text_docs_s": r1(es.upd_txt_dps),
            "es_bulk_update_text_speedup": r2(es.upd_txt_speedup),
            "es_mget_500_cold_ms": r2(es.mget_cold_fst_ms),
            "es_mget_500_cold_docs_s": r1(es.mget_cold_dps),
            "es_mget_500_cold_speedup": r2(es.mget_cold_speedup),
            "es_mget_500_warm_ms": r2(es.mget_warm_fst_ms),
            "es_mget_500_warm_docs_s": r1(es.mget_warm_dps),
            "es_mget_500_warm_speedup": r2(es.mget_warm_speedup),
            "amqp_tx_commit_100_msgs_s": r1(amqp.tx_bat_mps),
            "amqp_tx_commit_speedup": r2(amqp.tx_speedup),
            "amqp_nack_dlx_100_msgs_s": r1(amqp.dlx_bat_mps),
            "amqp_nack_dlx_speedup": r2(amqp.dlx_speedup),
            "extent_3node_amqp_tx_msgs_s": r1(amqp.ext_tx_mps),
            "extent_3node_amqp_dlx_msgs_s": r1(amqp.ext_dlx_mps),
            "extent_cf_kv_payload_leak_keys": amqp.ext_cf_kv_keys as f64,
            "s3_blob_pack_delete_1k_keys_s": r1(s3_bat),
            "s3_blob_pack_delete_speedup": r2(s3_sp),
            "hrana_dml_pipeline_100_ops_s": r1(h_bat),
            "hrana_dml_pipeline_speedup": r2(h_sp),
            "uds_pinned_dml_100_ops_s": r1(h_pin),
            "uds_pinned_dml_speedup": r2(h_pin / h_ser.max(1e-9)),
            "pgwire_tcp_dml_100_ops_s": r1(pg_bat),
            "pgwire_tcp_dml_speedup": r2(pg_sp),
            "round9_all_integrity_ok": if all_ok { 1.0 } else { 0.0 }
        },
        "ok": all_ok
    });
    let rendered = serde_json::to_string_pretty(&report)?;
    if let Some(out_path) = parse_out_arg() {
        if let Some(parent) = std::path::Path::new(&out_path).parent() {
            if !parent.as_os_str().is_empty() { std::fs::create_dir_all(parent)?; }
        }
        std::fs::write(&out_path, format!("{rendered}\n"))?;
    }
    println!("{rendered}");
    if !all_ok { return Err("round9 integrity check failed".into()); }
    Ok(())
}
