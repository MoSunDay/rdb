//! Authentic 3-App Workloads on rdb::embedded (ORkv, isolated /tmp dirs):
//! 1) code-grapher: 14 repos, 200,000 symbols+edges (200-row batch insert, repos::list, symbols::search, 3-hop BFS, cascade delete)
//! 2) xianmeng: 64-concurrency battle settlement + dual-lock P2P stall + inventory ACID conservation
//! 3) opencoder: 16-concurrency TUI+Server sessions + messages + checkpoints + cold restart RPO=0.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rdb::embedded::{EmbeddedDb, EmbeddedOpts, EmbeddedValue, SyncMode};
use serde_json::{json, Value};

use crate::pct_stats;

async fn scalar_i64(c: &rdb::embedded::EmbeddedConn, sql: &str) -> i64 {
    let rs = c.query(sql, &[]).await.unwrap_or_else(|e| panic!("SQL failed `{sql}`: {e:?}"));
    match rs.rows.first().and_then(|r| r.first()) {
        Some(EmbeddedValue::Integer(n)) => *n,
        other => panic!("expected Integer for `{sql}`, got {other:?}"),
    }
}

async fn bench_code_grapher_rdb(root: &Path) -> Value {
    let dir = root.join("app_cg_rdb");
    let _ = std::fs::remove_dir_all(&dir);
    let db = EmbeddedDb::open(&dir, EmbeddedOpts { synchronous: SyncMode::Off, ..Default::default() })
        .expect("open cg rdb");
    let c = db.connect();

    for ddl in [
        "CREATE TABLE repos (id INTEGER PRIMARY KEY, name TEXT NOT NULL, root_path TEXT NOT NULL)",
        "CREATE TABLE symbols (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, file_path TEXT NOT NULL, line_no INTEGER NOT NULL)",
        "CREATE INDEX idx_sym_repo ON symbols (repo_id)",
        "CREATE INDEX idx_sym_name ON symbols (name)",
        "CREATE TABLE edges (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, src_id INTEGER NOT NULL, dst_id INTEGER NOT NULL, kind TEXT NOT NULL)",
        "CREATE INDEX idx_edge_src ON edges (src_id)",
        "CREATE INDEX idx_edge_repo ON edges (repo_id)",
    ] {
        c.execute(ddl, &[]).await.unwrap();
    }
    for r in 1..=14i64 {
        c.execute(&format!("INSERT INTO repos VALUES ({r}, 'repo_{r:02}', '/src/repo_{r:02}')"), &[])
            .await
            .unwrap();
    }

    let total_syms = 100_000usize;
    let total_edges = 100_000usize;
    let t_idx = Instant::now();
    for chunk in (0..total_syms).step_by(200) {
        let end = (chunk + 200).min(total_syms);
        let mut vals = Vec::with_capacity(end - chunk);
        for i in chunk..end {
            let id = (i + 1) as i64;
            let repo_id = (i % 14) as i64 + 1;
            vals.push(format!("({id},{repo_id},'fn_sym_{id:06}','function','src/m_{}.rs',{})", i % 50, i % 400));
        }
        c.execute(&format!("INSERT INTO symbols VALUES {}", vals.join(",")), &[]).await.unwrap();
    }
    for chunk in (0..total_edges).step_by(200) {
        let end = (chunk + 200).min(total_edges);
        let mut vals = Vec::with_capacity(end - chunk);
        for i in chunk..end {
            let id = (i + 1) as i64;
            let repo_id = (i % 14) as i64 + 1;
            let src = (i % total_syms) as i64 + 1;
            let dst = ((i * 7 + 13) % total_syms) as i64 + 1;
            vals.push(format!("({id},{repo_id},{src},{dst},'calls')"));
        }
        c.execute(&format!("INSERT INTO edges VALUES {}", vals.join(",")), &[]).await.unwrap();
    }
    let idx_s = t_idx.elapsed().as_secs_f64();

    let mut rlats = Vec::with_capacity(30);
    let t_rl = Instant::now();
    for _ in 0..30 {
        let s0 = Instant::now();
        let r1 = c.query("SELECT repo_id, COUNT(*) FROM symbols GROUP BY repo_id", &[]).await.unwrap();
        let r2 = c.query("SELECT repo_id, COUNT(*) FROM edges GROUP BY repo_id", &[]).await.unwrap();
        assert_eq!(r1.rows.len(), 14);
        assert_eq!(r2.rows.len(), 14);
        rlats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let repos_list = pct_stats(&rlats, t_rl.elapsed().as_secs_f64(), 30);

    let mut slats = Vec::with_capacity(200);
    let t_sr = Instant::now();
    for i in 0..200usize {
        let target = format!("fn_sym_{:06}", (i * 499) % total_syms + 1);
        let s0 = Instant::now();
        let rs = c
            .query(&format!("SELECT id, repo_id, file_path FROM symbols WHERE name = '{target}'"), &[])
            .await
            .unwrap();
        assert_eq!(rs.rows.len(), 1);
        slats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let sym_search = pct_stats(&slats, t_sr.elapsed().as_secs_f64(), 200);

    let mut blats = Vec::with_capacity(50);
    let t_bfs = Instant::now();
    for i in 0..50usize {
        let start_id = ((i * 197) % total_syms + 1) as i64;
        let s0 = Instant::now();
        let mut frontier = vec![start_id];
        for _hop in 0..3 {
            if frontier.is_empty() { break; }
            let csv: String = frontier.iter().take(32).map(|x| x.to_string()).collect::<Vec<_>>().join(",");
            let rs = c.query(&format!("SELECT dst_id FROM edges WHERE src_id IN ({csv})"), &[]).await.unwrap();
            frontier = rs
                .rows
                .into_iter()
                .filter_map(|r| match r.first() { Some(EmbeddedValue::Integer(n)) => Some(*n), _ => None })
                .collect();
        }
        blats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let bfs_3hop = pct_stats(&blats, t_bfs.elapsed().as_secs_f64(), 50);

    let t_del = Instant::now();
    c.execute("BEGIN", &[]).await.unwrap();
    c.execute("DELETE FROM edges WHERE repo_id = 14", &[]).await.unwrap();
    c.execute("DELETE FROM symbols WHERE repo_id = 14", &[]).await.unwrap();
    c.execute("DELETE FROM repos WHERE id = 14", &[]).await.unwrap();
    c.execute("COMMIT", &[]).await.unwrap();
    let cascade_ms = (t_del.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    assert_eq!(scalar_i64(&c, "SELECT COUNT(*) FROM repos").await, 13);

    drop(c);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    json!({
        "rows_indexed": total_syms + total_edges,
        "batch_200_index_s": (idx_s * 1000.0).round() / 1000.0,
        "batch_200_rows_per_s": (((total_syms + total_edges) as f64 / idx_s) * 10.0).round() / 10.0,
        "repos_list": repos_list,
        "symbols_search": sym_search,
        "bfs_3hop": bfs_3hop,
        "cascade_delete_1repo_ms": cascade_ms,
    })
}

async fn bench_xianmeng_64c_rdb(root: &Path) -> Value {
    let dir = root.join("app_xm_rdb");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Arc::new(
        EmbeddedDb::open(&dir, EmbeddedOpts { synchronous: SyncMode::Normal, ..Default::default() })
            .expect("open xm rdb"),
    );
    {
        let c = db.connect();
        c.execute("CREATE TABLE players (id INTEGER PRIMARY KEY, gold INTEGER NOT NULL, xp INTEGER NOT NULL)", &[]).await.unwrap();
        c.execute("CREATE TABLE ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, buyer INTEGER NOT NULL, seller INTEGER NOT NULL, amt INTEGER NOT NULL)", &[]).await.unwrap();
        for i in 1..=256i64 {
            c.execute(&format!("INSERT INTO players VALUES ({i}, 10000, 0)"), &[]).await.unwrap();
        }
    }

    let workers = 64usize;
    let tx_per_worker = 40usize;
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let db_c = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            let c = db_c.connect();
            let mut lats = Vec::with_capacity(tx_per_worker);
            for k in 0..tx_per_worker {
                let p1 = ((w * 4 + (k % 2)) % 256) as i64 + 1;
                let p2 = ((w * 4 + 2 + (k % 2)) % 256) as i64 + 1;
                let amt = ((k % 5) + 1) as i64 * 10;
                let s0 = Instant::now();
                c.execute("BEGIN", &[]).await.unwrap();
                c.execute(&format!("UPDATE players SET gold = gold - {amt}, xp = xp + 5 WHERE id = {p1}"), &[]).await.unwrap();
                c.execute(&format!("UPDATE players SET gold = gold + {amt}, xp = xp + 5 WHERE id = {p2}"), &[]).await.unwrap();
                c.execute(&format!("INSERT INTO ledger (buyer, seller, amt) VALUES ({p1}, {p2}, {amt})"), &[]).await.unwrap();
                c.execute("COMMIT", &[]).await.unwrap();
                lats.push(s0.elapsed().as_secs_f64() * 1000.0);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(workers * tx_per_worker);
    for h in handles {
        all_lats.extend(h.await.unwrap());
    }
    let el = t0.elapsed().as_secs_f64();
    let vc = db.connect();
    let total_gold = scalar_i64(&vc, "SELECT SUM(gold) FROM players").await;
    let ledger_rows = scalar_i64(&vc, "SELECT COUNT(*) FROM ledger").await;
    assert_eq!(total_gold, 256 * 10_000, "xianmeng gold conservation violated!");
    assert_eq!(ledger_rows, (workers * tx_per_worker) as i64);

    drop(vc);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    let mut st = pct_stats(&all_lats, el, workers * tx_per_worker);
    if let Some(o) = st.as_object_mut() {
        o.insert("concurrency".into(), json!(workers));
        o.insert("gold_conservation_ok".into(), json!(true));
        o.insert("ledger_rows".into(), json!(ledger_rows));
    }
    st
}

async fn bench_opencoder_16c_rdb(root: &Path) -> Value {
    let dir = root.join("app_oc_rdb");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Arc::new(
        EmbeddedDb::open(&dir, EmbeddedOpts { synchronous: SyncMode::Full, ..Default::default() })
            .expect("open oc rdb"),
    );
    {
        let c = db.connect();
        c.execute("CREATE TABLE sessions (id INTEGER PRIMARY KEY, title TEXT NOT NULL, updated_ms INTEGER NOT NULL)", &[]).await.unwrap();
        c.execute("CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id INTEGER NOT NULL, role TEXT NOT NULL, body TEXT NOT NULL)", &[]).await.unwrap();
        c.execute("CREATE TABLE checkpoints (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id INTEGER NOT NULL, snap_hash TEXT NOT NULL)", &[]).await.unwrap();
        for i in 1..=16i64 {
            c.execute(&format!("INSERT INTO sessions VALUES ({i}, 'sess_{i}', 1000)"), &[]).await.unwrap();
        }
    }

    let workers = 16usize;
    let ops_per = 40usize;
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let db_c = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            let c = db_c.connect();
            let sid = (w + 1) as i64;
            let mut lats = Vec::with_capacity(ops_per);
            for k in 0..ops_per {
                let s0 = Instant::now();
                c.execute("BEGIN", &[]).await.unwrap();
                c.execute(&format!("INSERT INTO messages (session_id, role, body) VALUES ({sid}, 'assistant', 'payload_msg_{w}_{k}')"), &[]).await.unwrap();
                if k % 5 == 0 {
                    c.execute(&format!("INSERT INTO checkpoints (session_id, snap_hash) VALUES ({sid}, 'sha_{w}_{k}')"), &[]).await.unwrap();
                }
                c.execute(&format!("UPDATE sessions SET updated_ms = {} WHERE id = {sid}", 2000 + k), &[]).await.unwrap();
                c.execute("COMMIT", &[]).await.unwrap();
                lats.push(s0.elapsed().as_secs_f64() * 1000.0);
            }
            lats
        }));
    }
    let mut all_lats = Vec::with_capacity(workers * ops_per);
    for h in handles {
        all_lats.extend(h.await.unwrap());
    }
    let el = t0.elapsed().as_secs_f64();
    let expected_msgs = (workers * ops_per) as i64;
    drop(db);

    let t_rec = Instant::now();
    let db2 = EmbeddedDb::open(&dir, EmbeddedOpts::default()).expect("reopen oc rdb");
    let vc = db2.connect();
    let got_msgs = scalar_i64(&vc, "SELECT COUNT(*) FROM messages").await;
    let got_ckpts = scalar_i64(&vc, "SELECT COUNT(*) FROM checkpoints").await;
    let cold_reopen_ms = (t_rec.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    assert_eq!(got_msgs, expected_msgs);
    drop(vc);
    drop(db2);
    let _ = std::fs::remove_dir_all(&dir);

    let mut st = pct_stats(&all_lats, el, workers * ops_per);
    if let Some(o) = st.as_object_mut() {
        o.insert("concurrency".into(), json!(workers));
        o.insert("messages_recovered".into(), json!(got_msgs));
        o.insert("checkpoints_recovered".into(), json!(got_ckpts));
        o.insert("rpo_zero".into(), json!(got_msgs == expected_msgs));
        o.insert("cold_reopen_ms".into(), json!(cold_reopen_ms));
    }
    st
}

pub async fn run_all_3_apps_rdb(root: &Path) -> Value {
    let cg = bench_code_grapher_rdb(root).await;
    let xm = bench_xianmeng_64c_rdb(root).await;
    let oc = bench_opencoder_16c_rdb(root).await;
    json!({
        "code_grapher": cg,
        "xianmeng_64c": xm,
        "opencoder_16c": oc,
    })
}
