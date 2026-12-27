//! RocksMQ, 3-node ExtentRuntime AMQP/Kafka, PGWire 100-op pipeline & 50k-row SQL PK-IN
//! suites for `bench_30_4_round8_20x` (`30-4`, SyncMode::Full RPO=0, 0 unwrap/expect).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rdb::amqp::{
    broker_store::StoredMessage,
    codec::BasicProperties,
    extent_bridge::{try_extent_persist_one, try_extent_persist_one_async},
};
use rdb::conf::Config;
use rdb::extent::{
    local_store::open_local_extent_store,
    repl_server::{start_extent_server, stop_extent_server},
    runtime::{
        get_or_open_kafka_partition, start_extent_runtime, stop_extent_runtime, ExtentRuntimeConfig,
    },
    types::{ExtentConfig, SyncMode},
};
use rdb::kafka::extent_log::{kafka_extent_fetch, kafka_extent_produce_coalesced_owned};
use rdb::kafka::record::{build_batch, BatchRecord};
use rdb::rocksmq::{
    api as rmq_api, batch as rmq_batch,
    consume_wait::consume as rmq_consume,
    query::Query as RmqQuery,
};
use rdb::sql::exec::{self as sql_exec, ExecOutcome, SqlSession};
use rdb::sql::parse::parse_statement;
use rdb::sql::pg::{serve as pg_serve, wire::md5_password_hash};
use rdb::state::{attach_extent_runtime, detach_extent_runtime, stub_raft, Mode, Shared};
use rdb::storage_port::{
    self,
    keyspace::{KeyspaceLayout, CF_KV},
    orkv_adapter::OrkvHandle,
    StoragePort,
};
use rdb::store;
use serde_json::{json, Value as J};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

pub(crate) type BenchRes<T> = Result<T, String>;

fn rmq_b64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(A[((n >> 18) & 63) as usize] as char);
        out.push(A[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { A[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { A[(n & 63) as usize] as char } else { '=' });
    }
    out
}

pub(crate) fn mk_tmp(tag: &str) -> BenchRes<PathBuf> {
    let dir = std::env::temp_dir().join(format!("rdb-bench-30-4-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {tag}: {e}"))?;
    Ok(dir)
}

fn open_shared(tag: &str, pg_pw: &str) -> BenchRes<(PathBuf, Arc<Shared>)> {
    let dir = mk_tmp(tag)?;
    let conf = Config {
        bind: "127.0.0.1:0".into(),
        store_path: dir.to_string_lossy().into_owned(),
        pg_password: pg_pw.into(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let st = store::open(&dir.join("store").to_string_lossy())?;
    if store::open_sync_mode(&st) != store::SyncMode::Full {
        return Err("store must run in SyncMode::Full".into());
    }
    let sh = Arc::new(Shared {
        mode: Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(stub_raft(&conf))),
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
    Ok((dir, sh))
}

pub(crate) async fn bench_rocksmq_and_extent_mq() -> BenchRes<(f64, f64, f64, f64, f64, f64, f64, f64, usize)> {
    let (d_ser, sh_ser) = open_shared("rmq-ser", "")?;
    let (d_fst, sh_fst) = open_shared("rmq-fst", "")?;
    let items: Vec<J> = (0..100).map(|i| json!({"channel": "bch", "body": rmq_b64(format!("msg-{i:04}").as_bytes())})).collect();
    let raw_items = serde_json::to_vec(&items).map_err(|e| e.to_string())?;
    let _ = rmq_batch::produce_batch(&sh_fst, &raw_items).await; // warm
    let t_ps = Instant::now();
    for i in 0..100usize {
        let q = RmqQuery::of(vec![("channel".into(), "bch".into())]);
        let r = rmq_api::produce(&sh_ser, &q, format!("msg-{i:04}").as_bytes()).await;
        if r.status != 200 { return Err(format!("serial produce status {}", r.status)); }
    }
    let ser_prod_s = 100.0 / t_ps.elapsed().as_secs_f64().max(1e-9);
    let t_pf = Instant::now();
    for _ in 0..12 {
        let r = rmq_batch::produce_batch(&sh_fst, &raw_items).await;
        if r.status != 200 { return Err(format!("batch produce status {}", r.status)); }
    }
    let fst_prod_s = 1200.0 / t_pf.elapsed().as_secs_f64().max(1e-9);

    async fn take_ids(sh: &Shared) -> BenchRes<Vec<String>> {
        let q = RmqQuery::of(vec![("channel".into(), "bch".into()), ("group".into(), "bg".into()), ("n".into(), "100".into())]);
        let r = rmq_consume(sh, &q).await;
        let v: J = serde_json::from_slice(&r.body).map_err(|e| e.to_string())?;
        let arr = v["msgs"].as_array().ok_or_else(|| "missing msgs".to_string())?;
        Ok(arr.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect())
    }
    let ser_ids = take_ids(&sh_ser).await?;
    let t_as = Instant::now();
    for id in &ser_ids {
        let q = RmqQuery::of(vec![("channel".into(), "bch".into()), ("group".into(), "bg".into()), ("id".into(), id.clone())]);
        let r = rmq_api::ack(&sh_ser, &q).await;
        if r.status != 200 { return Err(format!("serial ack status {}", r.status)); }
    }
    let ser_ack_s = (ser_ids.len() as f64) / t_as.elapsed().as_secs_f64().max(1e-9);
    let mut ack_payloads = Vec::with_capacity(12);
    for _ in 0..12 {
        let ids = take_ids(&sh_fst).await?;
        let arr: Vec<J> = ids.iter().map(|id| json!({"channel": "bch", "group": "bg", "id": id})).collect();
        ack_payloads.push(serde_json::to_vec(&arr).map_err(|e| e.to_string())?);
    }
    let t_af = Instant::now();
    for raw in &ack_payloads {
        let r = rmq_batch::ack_batch(&sh_fst, raw).await;
        if r.status != 200 { return Err(format!("batch ack status {}", r.status)); }
    }
    let fst_ack_s = 1200.0 / t_af.elapsed().as_secs_f64().max(1e-9);
    let _ = std::fs::remove_dir_all(&d_ser);
    let _ = std::fs::remove_dir_all(&d_fst);

    // 3-node SyncMode::Full ExtentRuntime: 16c AMQP async-direct & Kafka coalesced (64 KiB payloads)
    let ext_root = mk_tmp("ext-mq")?;
    let ecfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: false, pool_lanes: 4, ..ExtentConfig::default() };
    let p2_st = open_local_extent_store(&ext_root.join("p2"), ecfg.clone()).map_err(|e| e.to_string())?;
    let p3_st = open_local_extent_store(&ext_root.join("p3"), ecfg.clone()).map_err(|e| e.to_string())?;
    let srv2 = start_extent_server("127.0.0.1:0", p2_st, ecfg.clone()).await.map_err(|e| e.to_string())?;
    let srv3 = start_extent_server("127.0.0.1:0", p3_st, ecfg.clone()).await.map_err(|e| e.to_string())?;
    let st1 = Arc::new(store::open(&ext_root.join("n1-store").to_string_lossy())?);
    let port1 = Arc::new(StoragePort::Orkv(OrkvHandle::ViaStore(Arc::clone(&st1))));
    let ert = start_extent_runtime(&ext_root.join("n1"), Arc::clone(&port1), ExtentRuntimeConfig {
        bind: "127.0.0.1:0".into(), node_id: 1,
        peers: vec![format!("2={}@r2", srv2.local_addr), format!("3={}@r3", srv3.local_addr)],
        ec_scheme: None, gc_interval_ms: 0, cold_ec_min_bytes: 16 << 20, replication_factor: 3,
    }).await.map_err(|e| e.to_string())?;
    attach_extent_runtime(&st1, Arc::clone(&ert));

    let msg64 = StoredMessage {
        log_offset: None, exchange: String::new(), routing_key: "q64".into(),
        props: BasicProperties { delivery_mode: Some(2), ..Default::default() },
        body: vec![0x5Au8; 64 * 1024], redelivered: false, enqueued_ms: 1_700_000_000_000, expires_ms: None,
    };
    let _ = try_extent_persist_one_async(&port1, "/", "q64", &msg64).await;
    let _ = try_extent_persist_one(&port1, "/", "q64", &msg64);
    let (workers, per_w) = (16usize, 16usize);
    let t_amq = Instant::now();
    let mut jsa = tokio::task::JoinSet::new();
    for _ in 0..workers {
        let (p, m) = (Arc::clone(&port1), msg64.clone());
        jsa.spawn(async move {
            for _ in 0..per_w {
                let res = try_extent_persist_one_async(&p, "/", "q64", &m).await;
                if !matches!(res, Some(Ok(_))) { return Err("amqp async failed".to_string()); }
            }
            Ok::<(), String>(())
        });
    }
    while let Some(r) = jsa.join_next().await { r.map_err(|e| e.to_string())??; }
    let amqp_mb_s = ((workers * per_w * 64) as f64 / 1024.0) / t_amq.elapsed().as_secs_f64().max(1e-9);

    let kp = get_or_open_kafka_partition(&ert, "k64", 0).map_err(|e| e.to_string())?;
    let kb64 = build_batch(0, 1_700_000_000_000, &[BatchRecord {
        key: Some(b"k"), value: Some(&vec![0x3Cu8; 64 * 1024]), timestamp_delta: 0, headers: vec![],
    }]);
    let _ = kafka_extent_produce_coalesced_owned(&kp, kb64.clone()).await.map_err(|(_, m)| m)?;
    let t_kfk = Instant::now();
    let mut jsk = tokio::task::JoinSet::new();
    for _ in 0..workers {
        let (p, b) = (Arc::clone(&kp), kb64.clone());
        jsk.spawn(async move {
            for _ in 0..per_w {
                let _ = kafka_extent_produce_coalesced_owned(&p, b.clone()).await.map_err(|(_, m)| m)?;
            }
            Ok::<(), String>(())
        });
    }
    while let Some(r) = jsk.join_next().await { r.map_err(|e| e.to_string())??; }
    let kafka_mb_s = ((workers * per_w * kb64.len()) as f64 / (1024.0 * 1024.0)) / t_kfk.elapsed().as_secs_f64().max(1e-9);
    let fr = kafka_extent_fetch(&kp, 0, 2 << 20).await;
    if fr.error != 0 || fr.batches.is_empty() { return Err("kafka extent fetch failed".into()); }
    let kv_leak = storage_port::kv_scan_prefix(&port1, CF_KV, b"", 16).map_err(|e| e.to_string())?.len();
    detach_extent_runtime(&st1);
    stop_extent_runtime(&ert);
    stop_extent_server(&srv2);
    stop_extent_server(&srv3);
    let _ = std::fs::remove_dir_all(&ext_root);
    Ok((ser_prod_s, fst_prod_s, fst_prod_s / ser_prod_s.max(1e-9), ser_ack_s, fst_ack_s, fst_ack_s / ser_ack_s.max(1e-9), amqp_mb_s, kafka_mb_s, kv_leak))
}

fn pg_frame(tag: u8, pay: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + pay.len());
    out.push(tag);
    out.extend_from_slice(&((pay.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(pay);
    out
}

fn pg_bind_exec(stmt: &str, id: &str) -> Vec<u8> {
    let mut bp = vec![0u8];
    bp.extend_from_slice(stmt.as_bytes()); bp.push(0);
    bp.extend_from_slice(&0i16.to_be_bytes()); bp.extend_from_slice(&1i16.to_be_bytes());
    bp.extend_from_slice(&(id.len() as i32).to_be_bytes()); bp.extend_from_slice(id.as_bytes());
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

async fn sql_run(sh: &Arc<Shared>, sess: &mut SqlSession, sql: &str) -> BenchRes<ExecOutcome> {
    let stmt = parse_statement(sql).map_err(|e| e.msg)?;
    sql_exec::execute(sh, sess, stmt).await.map_err(|e| e.msg)
}

pub(crate) async fn bench_pg_and_sql_in() -> BenchRes<(f64, f64, f64, f64, f64, f64, f64, f64, f64)> {
    // 1. PGWire 100-op Extended pipeline over real TCP
    let pw = "bench-pg-30-4-ephemeral";
    let (pg_dir, pg_sh) = open_shared("pg-pipe", pw)?;
    let mut psess = SqlSession::default();
    sql_run(&pg_sh, &mut psess, "CREATE TABLE pg_t (id INT PRIMARY KEY, name VARCHAR(32), v INT)").await?;
    let vals: Vec<String> = (1..=200).map(|i| format!("({i}, 'u{i}', {i})")).collect();
    sql_run(&pg_sh, &mut psess, &format!("INSERT INTO pg_t VALUES {}", vals.join(","))).await?;
    let listener = pg_serve::bind("127.0.0.1:0")?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let srv = tokio::spawn(pg_serve::serve(listener, Arc::clone(&pg_sh)));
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
    let mut parse_p = b"q1\0SELECT * FROM pg_t WHERE id = $1\0\0\0".to_vec();
    let mut init = pg_frame(b'P', &parse_p);
    parse_p.clear();
    for i in 1..=5 { init.extend_from_slice(&pg_bind_exec("q1", &i.to_string())); }
    init.extend_from_slice(&pg_frame(b'S', &[]));
    wh.write_all(&init).await.map_err(|e| e.to_string())?;
    while pg_read_tag(&mut rd, &mut fbuf).await? != b'Z' {}

    let t_ps = Instant::now();
    for i in 0..300usize {
        let mut m = pg_bind_exec("q1", &((i % 200) + 1).to_string());
        m.extend_from_slice(&pg_frame(b'S', &[]));
        wh.write_all(&m).await.map_err(|e| e.to_string())?;
        while pg_read_tag(&mut rd, &mut fbuf).await? != b'Z' {}
    }
    let pg_seq_ops = 300.0 / t_ps.elapsed().as_secs_f64().max(1e-9);
    let mut preq = Vec::with_capacity(4200);
    for i in 0..100usize { preq.extend_from_slice(&pg_bind_exec("q1", &((i % 200) + 1).to_string())); }
    preq.extend_from_slice(&pg_frame(b'S', &[]));
    let t_pp = Instant::now();
    for _ in 0..80 {
        wh.write_all(&preq).await.map_err(|e| e.to_string())?;
        let mut cc = 0usize;
        loop {
            let t = pg_read_tag(&mut rd, &mut fbuf).await?;
            if t == b'C' { cc += 1; }
            if t == b'Z' { break; }
        }
        if cc != 100 { return Err(format!("pg pipeline count mismatch {cc}")); }
    }
    let pg_pipe_ops = 8000.0 / t_pp.elapsed().as_secs_f64().max(1e-9);
    srv.abort();
    let _ = std::fs::remove_dir_all(&pg_dir);

    // 2. 50,000-row table 500-key UPDATE IN & DELETE IN (SyncMode::Full RPO=0)
    let (sq_dir, sq_sh) = open_shared("sql-in", "")?;
    let mut ss = SqlSession::default();
    sql_run(&sq_sh, &mut ss, "CREATE TABLE t50k (id INT PRIMARY KEY, cat INT, payload VARCHAR(64), val INT)").await?;
    sql_run(&sq_sh, &mut ss, "CREATE INDEX idx_t50k_cat ON t50k (cat)").await?;
    sql_run(&sq_sh, &mut ss, "BEGIN").await?;
    let mut start = 1usize;
    while start <= 50_000 {
        let end = (start + 999).min(50_000);
        let vs: Vec<String> = (start..=end).map(|id| format!("({id}, {}, 'p_{id:06}', {id})", id % 100)).collect();
        sql_run(&sq_sh, &mut ss, &format!("INSERT INTO t50k VALUES {}", vs.join(","))).await?;
        start = end + 1;
    }
    sql_run(&sq_sh, &mut ss, "COMMIT").await?;
    let mk_in = |lo: usize| -> String { (lo..lo + 500).map(|k| k.to_string()).collect::<Vec<_>>().join(",") };
    let (l1, l2) = (mk_in(1), mk_in(1001));
    let t_us = Instant::now();
    if sql_run(&sq_sh, &mut ss, &format!("UPDATE t50k SET val = val + 1 WHERE (id + 0) IN ({l1})")).await? != ExecOutcome::Affected(500) {
        return Err("update scan affected mismatch".into());
    }
    let upd_scan_ms = t_us.elapsed().as_secs_f64() * 1000.0;
    let t_uf = Instant::now();
    if sql_run(&sq_sh, &mut ss, &format!("UPDATE t50k SET val = val + 1 WHERE id IN ({l2})")).await? != ExecOutcome::Affected(500) {
        return Err("update fast affected mismatch".into());
    }
    let upd_fast_ms = t_uf.elapsed().as_secs_f64() * 1000.0;
    let t_ds = Instant::now();
    if sql_run(&sq_sh, &mut ss, &format!("DELETE FROM t50k WHERE (id + 0) IN ({l1})")).await? != ExecOutcome::Affected(500) {
        return Err("delete scan affected mismatch".into());
    }
    let del_scan_ms = t_ds.elapsed().as_secs_f64() * 1000.0;
    let t_df = Instant::now();
    if sql_run(&sq_sh, &mut ss, &format!("DELETE FROM t50k WHERE id IN ({l2})")).await? != ExecOutcome::Affected(500) {
        return Err("delete fast affected mismatch".into());
    }
    let del_fast_ms = t_df.elapsed().as_secs_f64() * 1000.0;
    let _ = std::fs::remove_dir_all(&sq_dir);
    Ok((
        pg_seq_ops, pg_pipe_ops, pg_pipe_ops / pg_seq_ops.max(1e-9),
        500.0 / (del_fast_ms / 1000.0), del_scan_ms / del_fast_ms.max(1e-6), del_scan_ms,
        500.0 / (upd_fast_ms / 1000.0), upd_scan_ms / upd_fast_ms.max(1e-6), upd_scan_ms,
    ))
}

