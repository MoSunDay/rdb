#!/usr/bin/env python3
"""Pure-functional (0 class) deep SQL head-to-head benchmark orchestrator (12-1):
rdb (ORkv) vs native MySQL 8.0.44 vs SQLite 3.37.2 (WAL) vs Turso (MVCC),
plus 5-protocol overhead breakdown (Embedded/MySQL/PGWire/Hrana/SQLite-Proxy C-ABI)."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import time
import pymysql

from deep_sql_protocols import bench_rdb_protocols
from deep_sql_report import render_markdown_report


def free_port_block():
    for base in range(44100, 49000, 20):
        socks = []
        ok = True
        for off in (0, 1, 2, 3, 10, 11, 12, 13):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.bind(("127.0.0.1", base + off))
                socks.append(s)
            except OSError:
                ok = False
                break
        for s in socks:
            s.close()
        if ok:
            return base
    raise RuntimeError("no free port block found")


def pct_stats(lats_ms, elapsed_s, ops, errors=0):
    s = sorted(lats_ms)
    def at(p):
        if not s:
            return 0.0
        idx = min(len(s) - 1, int(len(s) * p / 100.0))
        return round(s[idx], 3)
    return {
        "ops": ops,
        "errors": errors,
        "elapsed_s": round(elapsed_s, 3),
        "tps": round(ops / elapsed_s, 1) if elapsed_s > 0 else 0.0,
        "p50_ms": at(50),
        "p95_ms": at(95),
        "p99_ms": at(99),
        "p999_ms": at(99.9),
        "max_ms": at(100),
    }


def stop_proc(proc):
    if proc and proc.poll() is None:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def start_isolated_mysqld(work_dir, port, flush_trx):
    data_dir = work_dir / f"mysql_data_f{flush_trx}"
    sock_path = work_dir / f"mysql_f{flush_trx}.sock"
    shutil.rmtree(data_dir, ignore_errors=True)
    data_dir.mkdir(parents=True)
    subprocess.run(
        ["/usr/sbin/mysqld", "--no-defaults", "--initialize-insecure", "--user=root", f"--datadir={data_dir}"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    proc = subprocess.Popen(
        [
            "/usr/sbin/mysqld", "--no-defaults", "--user=root",
            f"--datadir={data_dir}", f"--socket={sock_path}",
            "--bind-address=127.0.0.1", f"--port={port}",
            "--mysqlx=0", "--innodb-buffer-pool-size=512M",
            f"--innodb-flush-log-at-trx-commit={flush_trx}",
            "--skip-log-bin", "--max-connections=200",
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    deadline = time.time() + 20.0
    while time.time() < deadline:
        try:
            c = pymysql.connect(host="127.0.0.1", port=port, user="root", password="", autocommit=True)
            c.cursor().execute("CREATE DATABASE IF NOT EXISTS bench")
            c.close()
            return proc
        except Exception:
            time.sleep(0.15)
    stop_proc(proc)
    raise RuntimeError(f"isolated mysqld on port {port} failed to start")


def seed_mysql(port):
    c = pymysql.connect(host="127.0.0.1", port=port, user="root", password="", database="bench", autocommit=False)
    cur = c.cursor()
    for ddl in (
        "CREATE TABLE warehouses (w_id INT PRIMARY KEY, w_name VARCHAR(32), w_ytd INT) ENGINE=InnoDB",
        "CREATE TABLE districts (d_id INT PRIMARY KEY, d_w_id INT, d_name VARCHAR(32), d_next_o_id INT) ENGINE=InnoDB",
        "CREATE TABLE stock (s_id INT PRIMARY KEY, s_w_id INT, s_qty INT) ENGINE=InnoDB",
        "CREATE TABLE orders (o_id INT PRIMARY KEY, o_w_id INT, o_d_id INT, o_amount INT, o_status VARCHAR(16)) ENGINE=InnoDB",
        "CREATE INDEX idx_orders_wd ON orders (o_w_id, o_d_id)",
        "CREATE TABLE events (id INT PRIMARY KEY, tenant_id INT, score INT, doc JSON) ENGINE=InnoDB",
        "CREATE INDEX idx_ev_ts ON events (tenant_id, score)",
    ):
        cur.execute(ddl)
    cur.executemany("INSERT INTO warehouses VALUES (%s, %s, %s)", [(w, f"wh_{w}", 100000) for w in range(1, 17)])
    cur.executemany("INSERT INTO districts VALUES (%s, %s, %s, %s)", [(d, (d - 1) % 16 + 1, f"d_{d}", 1000) for d in range(1, 65)])
    cur.executemany("INSERT INTO stock VALUES (%s, %s, %s)", [(s, (s - 1) % 16 + 1, 5000) for s in range(1, 257)])
    cur.executemany(
        "INSERT INTO orders VALUES (%s, %s, %s, %s, %s)",
        [(i, (i % 16) + 1, (i % 64) + 1, (i % 500) + 10, "PAID" if i % 3 == 0 else "NEW") for i in range(1, 5001)],
    )
    cur.executemany(
        "INSERT INTO events VALUES (%s, %s, %s, %s)",
        [(i, i % 10, i % 100, json.dumps({"tier": "pro" if i % 4 == 0 else "std", "score": i % 100, "tags": ["a", f"t{i % 5}"]})) for i in range(1, 5001)],
    )
    c.commit()
    c.close()


def bench_mysql_tpcc(port, flush_trx):
    out = {}
    base_oid = [100000]
    for conc in (1, 8, 32, 64):
        per_w = 60 if (flush_trx == 1 and conc == 1) else (20 if flush_trx == 1 else (120 if conc == 1 else 40))
        t0 = time.perf_counter()
        def worker(wid):
            conn = pymysql.connect(host="127.0.0.1", port=port, user="root", password="", database="bench", autocommit=False)
            cur = conn.cursor()
            lats, ok, errs = [], 0, 0
            for i in range(per_w):
                s0 = time.perf_counter()
                w, d, s = (wid + i) % 16 + 1, (wid % 64) + 1, (wid * 3 + i) % 256 + 1
                oid = base_oid[0] + wid * 10000 + i
                try:
                    cur.execute("UPDATE stock SET s_qty = s_qty - 1 WHERE s_id = %s", (s,))
                    cur.execute("UPDATE districts SET d_next_o_id = d_next_o_id + 1 WHERE d_id = %s", (d,))
                    cur.execute("UPDATE warehouses SET w_ytd = w_ytd + 50 WHERE w_id = %s", (w,))
                    cur.execute("INSERT INTO orders VALUES (%s, %s, %s, 50, 'NEW')", (oid, w, d))
                    conn.commit()
                    ok += 1
                    lats.append((time.perf_counter() - s0) * 1000.0)
                except Exception:
                    conn.rollback()
                    errs += 1
            conn.close()
            return lats, ok, errs
        with ThreadPoolExecutor(max_workers=conc) as pool:
            parts = list(pool.map(worker, range(conc)))
        base_oid[0] += 1_000_000
        all_l = [x for p in parts for x in p[0]]
        out[f"c{conc}"] = pct_stats(all_l, time.perf_counter() - t0, sum(p[1] for p in parts), sum(p[2] for p in parts))
    return out


def bench_mysql_queries(port):
    c = pymysql.connect(host="127.0.0.1", port=port, user="root", password="", database="bench", autocommit=True)
    cur = c.cursor()
    q_complex = (
        "WITH paid AS (SELECT o_w_id, o_d_id, o_amount FROM orders WHERE o_status = 'PAID') "
        "SELECT w.w_name, d.d_name, COUNT(*) AS cnt, SUM(p.o_amount) AS total_amt "
        "FROM paid p JOIN warehouses w ON p.o_w_id = w.w_id JOIN districts d ON p.o_d_id = d.d_id "
        "WHERE p.o_amount > (SELECT AVG(o_amount) FROM orders) "
        "GROUP BY w.w_name, d.d_name HAVING COUNT(*) >= 3 ORDER BY total_amt DESC LIMIT 10"
    )
    clats, t0 = [], time.perf_counter()
    for _ in range(20):
        s0 = time.perf_counter()
        cur.execute(q_complex)
        assert cur.fetchall()
        clats.append((time.perf_counter() - s0) * 1000.0)
    jlats, t1 = [], time.perf_counter()
    for _ in range(20):
        s0 = time.perf_counter()
        cur.execute("SELECT JSON_UNQUOTE(JSON_EXTRACT(doc, '$.tier')) AS t, COUNT(*), SUM(score) FROM events WHERE tenant_id = 3 AND score >= 50 GROUP BY t")
        assert cur.fetchall()
        jlats.append((time.perf_counter() - s0) * 1000.0)
    ilats, t2 = [], time.perf_counter()
    for _ in range(50):
        s0 = time.perf_counter()
        cur.execute("SELECT id, score FROM events WHERE tenant_id = 3 AND score >= 80")
        assert cur.fetchall()
        ilats.append((time.perf_counter() - s0) * 1000.0)
    c.close()
    return {
        "complex_3way_join_cte_subquery": pct_stats(clats, time.perf_counter() - t0, 20),
        "json_extract_group_by": pct_stats(jlats, time.perf_counter() - t1, 20),
        "composite_index_range": pct_stats(ilats, time.perf_counter() - t2, 50),
    }


def bench_sqlite_wal(work_dir, sync_level):
    db_path = work_dir / f"sqlite_wal_{sync_level.lower()}.db"
    if db_path.exists():
        db_path.unlink()
    c = sqlite3.connect(str(db_path), timeout=15.0)
    c.execute("PRAGMA journal_mode = WAL")
    c.execute(f"PRAGMA synchronous = {sync_level}")
    for ddl in (
        "CREATE TABLE warehouses (w_id INT PRIMARY KEY, w_name TEXT, w_ytd INT)",
        "CREATE TABLE districts (d_id INT PRIMARY KEY, d_w_id INT, d_name TEXT, d_next_o_id INT)",
        "CREATE TABLE stock (s_id INT PRIMARY KEY, s_w_id INT, s_qty INT)",
        "CREATE TABLE orders (o_id INT PRIMARY KEY, o_w_id INT, o_d_id INT, o_amount INT, o_status TEXT)",
        "CREATE INDEX idx_orders_wd ON orders (o_w_id, o_d_id)",
        "CREATE TABLE events (id INT PRIMARY KEY, tenant_id INT, score INT, doc TEXT)",
        "CREATE INDEX idx_ev_ts ON events (tenant_id, score)",
    ):
        c.execute(ddl)
    c.executemany("INSERT INTO warehouses VALUES (?, ?, ?)", [(w, f"wh_{w}", 100000) for w in range(1, 17)])
    c.executemany("INSERT INTO districts VALUES (?, ?, ?, ?)", [(d, (d - 1) % 16 + 1, f"d_{d}", 1000) for d in range(1, 65)])
    c.executemany("INSERT INTO stock VALUES (?, ?, ?)", [(s, (s - 1) % 16 + 1, 5000) for s in range(1, 257)])
    c.executemany("INSERT INTO orders VALUES (?, ?, ?, ?, ?)", [(i, (i % 16) + 1, (i % 64) + 1, (i % 500) + 10, "PAID" if i % 3 == 0 else "NEW") for i in range(1, 5001)])
    c.executemany("INSERT INTO events VALUES (?, ?, ?, ?)", [(i, i % 10, i % 100, json.dumps({"tier": "pro" if i % 4 == 0 else "std", "score": i % 100, "tags": ["a", f"t{i % 5}"]})) for i in range(1, 5001)])
    c.commit()

    q_complex = (
        "WITH paid AS (SELECT o_w_id, o_d_id, o_amount FROM orders WHERE o_status = 'PAID') "
        "SELECT w.w_name, d.d_name, COUNT(*) AS cnt, SUM(p.o_amount) AS total_amt "
        "FROM paid p JOIN warehouses w ON p.o_w_id = w.w_id JOIN districts d ON p.o_d_id = d.d_id "
        "WHERE p.o_amount > (SELECT AVG(o_amount) FROM orders) "
        "GROUP BY w.w_name, d.d_name HAVING COUNT(*) >= 3 ORDER BY total_amt DESC LIMIT 10"
    )
    clats, t0 = [], time.perf_counter()
    for _ in range(20):
        s0 = time.perf_counter()
        assert c.execute(q_complex).fetchall()
        clats.append((time.perf_counter() - s0) * 1000.0)
    jlats, t1 = [], time.perf_counter()
    for _ in range(20):
        s0 = time.perf_counter()
        assert c.execute("SELECT json_extract(doc, '$.tier') AS t, COUNT(*), SUM(score) FROM events WHERE tenant_id = 3 AND score >= 50 GROUP BY t").fetchall()
        jlats.append((time.perf_counter() - s0) * 1000.0)
    ilats, t2 = [], time.perf_counter()
    for _ in range(50):
        s0 = time.perf_counter()
        assert c.execute("SELECT id, score FROM events WHERE tenant_id = 3 AND score >= 80").fetchall()
        ilats.append((time.perf_counter() - s0) * 1000.0)
    c.close()

    tpcc = {}
    base_oid = [100000]
    for conc in (1, 8, 32, 64):
        per_w = 60 if (sync_level == "FULL" and conc == 1) else (20 if sync_level == "FULL" else (150 if conc == 1 else 30))
        t_c = time.perf_counter()
        def worker(wid):
            conn = sqlite3.connect(str(db_path), timeout=15.0, isolation_level=None)
            conn.execute(f"PRAGMA synchronous = {sync_level}")
            conn.execute("PRAGMA busy_timeout = 10000")
            lats, ok, errs = [], 0, 0
            for i in range(per_w):
                s0 = time.perf_counter()
                w, d, s = (wid + i) % 16 + 1, (wid % 64) + 1, (wid * 3 + i) % 256 + 1
                oid = base_oid[0] + wid * 10000 + i
                try:
                    conn.execute("BEGIN IMMEDIATE")
                    conn.execute("UPDATE stock SET s_qty = s_qty - 1 WHERE s_id = ?", (s,))
                    conn.execute("UPDATE districts SET d_next_o_id = d_next_o_id + 1 WHERE d_id = ?", (d,))
                    conn.execute("UPDATE warehouses SET w_ytd = w_ytd + 50 WHERE w_id = ?", (w,))
                    conn.execute("INSERT INTO orders VALUES (?, ?, ?, 50, 'NEW')", (oid, w, d))
                    conn.execute("COMMIT")
                    ok += 1
                    lats.append((time.perf_counter() - s0) * 1000.0)
                except Exception:
                    try:
                        conn.execute("ROLLBACK")
                    except Exception:
                        pass
                    errs += 1
            conn.close()
            return lats, ok, errs
        with ThreadPoolExecutor(max_workers=conc) as pool:
            parts = list(pool.map(worker, range(conc)))
        base_oid[0] += 1_000_000
        tpcc[f"c{conc}"] = pct_stats([x for p in parts for x in p[0]], time.perf_counter() - t_c, sum(p[1] for p in parts), sum(p[2] for p in parts))
    return {
        "tpcc_4table_acid": tpcc,
        "complex_3way_join_cte_subquery": pct_stats(clats, time.perf_counter() - t0, 20),
        "json_extract_group_by": pct_stats(jlats, time.perf_counter() - t1, 20),
        "composite_index_range": pct_stats(ilats, time.perf_counter() - t2, 50),
    }


def main():
    out_json = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("/tmp/12-1-sql-deep-vs-mysql8-sqlite-turso.json")
    out_md = Path(sys.argv[2]) if len(sys.argv) > 2 else Path("/tmp/12-1-sql-deep-report.md")
    work = Path(f"/tmp/rdb-deep-sql-{os.getpid()}")
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    procs = []
    try:
        # 1. Rust rdb ORkv + Turso MVCC suite
        rust_bin = Path("/root/rdb/target/release/examples/deep_sql_cmp")
        rust_raw = subprocess.check_output([str(rust_bin)], text=True)
        rust_data = json.loads(rust_raw)

        # 2. Isolated MySQL 8.0.44 (flush=1 FULL & flush=2 NORMAL)
        p_m1, p_m2 = free_port_block(), free_port_block() + 20
        pm1 = start_isolated_mysqld(work, p_m1, 1)
        procs.append(pm1)
        seed_mysql(p_m1)
        mysql_full_tpcc = bench_mysql_tpcc(p_m1, 1)
        mysql_queries = bench_mysql_queries(p_m1)
        stop_proc(pm1)

        pm2 = start_isolated_mysqld(work, p_m2, 2)
        procs.append(pm2)
        seed_mysql(p_m2)
        mysql_norm_tpcc = bench_mysql_tpcc(p_m2, 2)
        stop_proc(pm2)

        # 3. SQLite 3.37.2 WAL (FULL & NORMAL)
        sqlite_full = bench_sqlite_wal(work, "FULL")
        sqlite_norm = bench_sqlite_wal(work, "NORMAL")

        # 4. rdb 5-protocol overhead breakdown
        p_rdb = free_port_block() + 40
        protocols = bench_rdb_protocols(work, p_rdb, "bench-12-1-token", pct_stats, stop_proc)
        protocols["embedded_direct_500_reads"] = rust_data["rdb_orkv_embedded"]["protocol_embedded_point_read"]

        report = {
            "todo": "12-1",
            "host_hardware": {"cpu": "13th Gen Intel Core i5-13500H (16 threads)", "ram_gib": 62},
            "sync_disclosure": {
                "rdb_full": "ORkv SyncMode::Full (GroupCommitSync fsync)",
                "rdb_normal": "ORkv SyncMode::Normal (PeriodicMs(100))",
                "mysql8_full": "MySQL 8.0.44 InnoDB innodb_flush_log_at_trx_commit=1 (fsync per commit)",
                "mysql8_normal": "MySQL 8.0.44 InnoDB innodb_flush_log_at_trx_commit=2 (OS cache + 1s flush)",
                "sqlite3_full": "SQLite 3.37.2 WAL PRAGMA synchronous=FULL",
                "sqlite3_normal": "SQLite 3.37.2 WAL PRAGMA synchronous=NORMAL",
                "turso_mvcc": "Turso 0.9.0-pre.2 PRAGMA journal_mode=mvcc",
            },
            "rdb_orkv": rust_data["rdb_orkv_embedded"],
            "mysql_8_0_44": {
                "tpcc_4table_acid_full_fsync": mysql_full_tpcc,
                "tpcc_4table_acid_normal_flush2": mysql_norm_tpcc,
                "queries": mysql_queries,
            },
            "sqlite_3_37_2_wal": {"full": sqlite_full, "normal": sqlite_norm},
            "turso_mvcc": rust_data["turso_mvcc"],
            "htap_row_vs_columnar": rust_data["htap_row_vs_columnar"],
            "rdb_5_protocols_overhead": protocols,
        }
        out_json.write_text(json.dumps(report, indent=2))
        out_md.write_text(render_markdown_report(report))
        print(f"WROTE {out_json} and {out_md}")
    finally:
        for p in procs:
            stop_proc(p)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
