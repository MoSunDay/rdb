"""12-4 Physical Storage Amplification (SQLite 3 WAL / MySQL 8 InnoDB / Redis 6 AOF vs ORkv)
+ 3 Real App End-to-End Benchmarks (code-grapher / xianmeng / opencoder: rdb vs SQLite 3 WAL).
Pure functional (0 class), isolated /tmp dirs, 100% auto-cleaned on exit.
"""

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
import tempfile
import time
import pymysql
import redis

from deep_apps_report import render_executive_report
from deep_apps_sqlite_workloads import bench_sqlite_3apps


def pct_stats(lats, elapsed_s, ops):
    if not lats:
        return {"ops": ops, "ops_per_s": 0.0, "p50_ms": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "p999_ms": 0.0, "max_ms": 0.0}
    s = sorted(lats)
    def at(p):
        idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
        return round(s[idx], 3)
    return {
        "ops": ops, "elapsed_s": round(elapsed_s, 3),
        "ops_per_s": round(ops / max(elapsed_s, 1e-9), 1),
        "p50_ms": at(0.50), "p95_ms": at(0.95), "p99_ms": at(0.99), "p999_ms": at(0.999), "max_ms": round(s[-1], 3),
    }


def free_port():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def dir_size_bytes(path):
    total = 0
    for r, _, files in os.walk(path):
        for f in files:
            try:
                total += os.path.getsize(os.path.join(r, f))
            except OSError:
                pass
    return total


def read_rss_hwm_mib(pid):
    rss, hwm = 0.0, 0.0
    try:
        for line in open(f"/proc/{pid}/status"):
            if line.startswith("VmRSS:"):
                rss = round(int(line.split()[1]) / 1024.0, 1)
            elif line.startswith("VmHWM:"):
                hwm = round(int(line.split()[1]) / 1024.0, 1)
    except Exception:
        pass
    return rss, hwm


def kill_proc(p):
    if p and p.poll() is None:
        try:
            os.kill(p.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    if p:
        try:
            p.wait(timeout=5)
        except Exception:
            pass


def bench_sqlite_storage_and_cold(root):
    d = Path(root) / "sqlite_longevity"
    d.mkdir(parents=True, exist_ok=True)
    db_path = d / "store.db"
    conn = sqlite3.connect(str(db_path))
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA synchronous=OFF")
    conn.execute("CREATE TABLE kv (k TEXT PRIMARY KEY, v BLOB NOT NULL)")

    total_rows, batch_sz = 1_000_000, 1_000
    val_a, val_b = os.urandom(128), os.urandom(128)
    ts_windows = []
    t0 = time.perf_counter()
    for win in range(10):
        wlats, wt0 = [], time.perf_counter()
        for b in range(100_000 // batch_sz):
            base = win * 100_000 + b * batch_sz
            rows = [(f"row:{base+j:012d}", val_a) for j in range(batch_sz)]
            s0 = time.perf_counter()
            conn.executemany("INSERT INTO kv VALUES (?, ?)", rows)
            conn.commit()
            wlats.append((time.perf_counter() - s0) * 1000.0)
        st = pct_stats(wlats, time.perf_counter() - wt0, 100_000)
        ts_windows.append({"window": f"ins_{(win+1)*100}k", "ops_per_s": st["ops_per_s"], "p99_ms": st["p99_ms"], "p999_ms": st["p999_ms"]})
    ins_s = time.perf_counter() - t0

    # 50% Update + 50% Delete churn
    for b in range(500_000 // batch_sz):
        base = b * batch_sz
        conn.executemany("UPDATE kv SET v=? WHERE k=?", [(val_b, f"row:{base+j:012d}") for j in range(batch_sz)])
        conn.commit()
    conn.execute("DELETE FROM kv WHERE k >= 'row:000000500000'")
    conn.commit()
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    disk_before = dir_size_bytes(d)

    gc_t0 = time.perf_counter()
    conn.execute("VACUUM")
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    gc_ms = round((time.perf_counter() - gc_t0) * 1000.0, 2)
    disk_after = dir_size_bytes(d)
    conn.close()
    shutil.rmtree(d, ignore_errors=True)

    live_logical = 500_000 * (16 + 128)
    reclaim = round(((disk_before - disk_after) / max(disk_before, 1)) * 100.0, 2)

    # Cold-restart curve (100MB / 500MB / 2GB)
    cold = {}
    for label, mb in [("100MB", 100), ("500MB", 500), ("2GB", 2048)]:
        cd = Path(root) / f"sqlite_cold_{label}"
        cd.mkdir(parents=True, exist_ok=True)
        cp = cd / "cold.db"
        c = sqlite3.connect(str(cp))
        c.execute("PRAGMA journal_mode=WAL")
        c.execute("PRAGMA synchronous=OFF")
        c.execute("CREATE TABLE kv (k TEXT PRIMARY KEY, v BLOB NOT NULL)")
        rows_n = (mb * 1024 * 1024) // 4096
        blob = os.urandom(4080)
        tl = time.perf_counter()
        for off in range(0, rows_n, 500):
            end = min(rows_n, off + 500)
            c.executemany("INSERT INTO kv VALUES (?, ?)", [(f"c:{i:010d}", blob) for i in range(off, end)])
            c.commit()
        c.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        c.close()
        load_s = round(time.perf_counter() - tl, 2)
        dbytes = dir_size_bytes(cd)

        to = time.perf_counter()
        c2 = sqlite3.connect(str(cp))
        open_ms = round((time.perf_counter() - to) * 1000.0, 2)
        tr = time.perf_counter()
        got = c2.execute("SELECT v FROM kv WHERE k=?", (f"c:{rows_n//2:010d}",)).fetchone()
        assert got is not None
        first_rd_ms = round((time.perf_counter() - tr) * 1000.0, 2)
        c2.close()
        shutil.rmtree(cd, ignore_errors=True)
        cold[label] = {
            "target_mib": mb, "rows": rows_n, "load_s": load_s, "disk_bytes": dbytes,
            "space_amplification": round(dbytes / (rows_n * 4096), 2),
            "cold_open_ms": open_ms, "first_read_ms": first_rd_ms,
        }

    return {
        "rows_inserted": total_rows, "live_rows_final": 500_000,
        "insert_rows_per_s": round(total_rows / ins_s, 1),
        "disk_bytes_before_gc": disk_before, "disk_bytes_after_gc": disk_after,
        "space_amplification_before_gc": round(disk_before / live_logical, 2),
        "space_amplification_after_gc": round(disk_after / live_logical, 2),
        "gc_reclaim_pct": reclaim, "gc_vacuum_ms": gc_ms,
        "compaction_p999_timeseries": ts_windows, "cold_restart_curve": cold,
    }


def bench_mysql8_storage_profile(root):
    d = Path(root) / "mysql8_longevity"
    data, tmp = d / "data", d / "tmp"
    data.mkdir(parents=True, exist_ok=True)
    tmp.mkdir(parents=True, exist_ok=True)
    port, sock = free_port(), str(d / "mysql.sock")
    subprocess.run(
        ["mysqld", "--no-defaults", "--initialize-insecure", "--user=root", f"--datadir={data}", f"--tmpdir={tmp}"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    proc = subprocess.Popen(
        ["mysqld", "--no-defaults", "--user=root", f"--datadir={data}", f"--tmpdir={tmp}",
         f"--socket={sock}", f"--port={port}", "--bind-address=127.0.0.1",
         "--innodb_flush_log_at_trx_commit=2", "--innodb_buffer_pool_size=256M", "--skip-log-bin"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        dl = time.time() + 30.0
        conn = None
        while time.time() < dl:
            try:
                conn = pymysql.connect(host="127.0.0.1", port=port, user="root", autocommit=False)
                break
            except Exception:
                time.sleep(0.2)
        assert conn is not None
        cur = conn.cursor()
        cur.execute("CREATE DATABASE lon")
        cur.execute("USE lon")
        cur.execute("CREATE TABLE kv (k VARCHAR(24) PRIMARY KEY, v VARBINARY(160) NOT NULL) ENGINE=InnoDB")
        conn.commit()

        # 200,000 rows + 50% update + 50% delete churn -> InnoDB SA & OPTIMIZE TABLE reclaim
        n_rows, bsz = 200_000, 1_000
        val_a, val_b = os.urandom(128), os.urandom(128)
        t0 = time.perf_counter()
        for off in range(0, n_rows, bsz):
            cur.executemany("INSERT INTO kv VALUES (%s, %s)", [(f"row:{off+j:012d}", val_a) for j in range(bsz)])
            conn.commit()
        ins_s = time.perf_counter() - t0
        for off in range(0, n_rows // 2, bsz):
            cur.executemany("UPDATE kv SET v=%s WHERE k=%s", [(val_b, f"row:{off+j:012d}") for j in range(bsz)])
            conn.commit()
        cur.execute("DELETE FROM kv WHERE k >= 'row:000000100000'")
        conn.commit()
        disk_before = dir_size_bytes(data / "lon")
        gc_t0 = time.perf_counter()
        cur.execute("OPTIMIZE TABLE kv")
        cur.fetchall()
        gc_ms = round((time.perf_counter() - gc_t0) * 1000.0, 2)
        disk_after = dir_size_bytes(data / "lon")
        rss, hwm = read_rss_hwm_mib(proc.pid)
        conn.close()
        live_logical = (n_rows // 2) * (16 + 128)
        return {
            "rows_inserted": n_rows, "live_rows_final": n_rows // 2,
            "insert_rows_per_s": round(n_rows / ins_s, 1),
            "disk_bytes_before_gc": disk_before, "disk_bytes_after_gc": disk_after,
            "space_amplification_before_gc": round(disk_before / live_logical, 2),
            "space_amplification_after_gc": round(disk_after / live_logical, 2),
            "gc_reclaim_pct": round(((disk_before - disk_after) / max(disk_before, 1)) * 100.0, 2),
            "gc_optimize_ms": gc_ms, "rss_mib": rss, "peak_rss_hwm_mib": hwm,
        }
    finally:
        kill_proc(proc)
        shutil.rmtree(d, ignore_errors=True)


def bench_redis6_aof_storage_profile(root):
    d = Path(root) / "redis6_longevity"
    d.mkdir(parents=True, exist_ok=True)
    port = free_port()
    proc = subprocess.Popen(
        ["redis-server", "--port", str(port), "--bind", "127.0.0.1", "--dir", str(d),
         "--save", "", "--appendonly", "yes", "--appendfsync", "everysec", "--auto-aof-rewrite-percentage", "0"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        r = None
        for _ in range(50):
            try:
                r = redis.Redis(host="127.0.0.1", port=port, socket_timeout=5.0)
                if r.ping():
                    break
            except Exception:
                time.sleep(0.1)
        n_rows, bsz = 200_000, 1_000
        val_a, val_b = "A" * 128, "B" * 128
        t0 = time.perf_counter()
        for off in range(0, n_rows, bsz):
            pipe = r.pipeline(transaction=False)
            for j in range(bsz):
                pipe.set(f"row:{off+j:012d}", val_a)
            pipe.execute()
        ins_s = time.perf_counter() - t0
        for off in range(0, n_rows // 2, bsz):
            pipe = r.pipeline(transaction=False)
            for j in range(bsz):
                pipe.set(f"row:{off+j:012d}", val_b)
            pipe.execute()
        for off in range(n_rows // 2, n_rows, bsz):
            pipe = r.pipeline(transaction=False)
            for j in range(bsz):
                pipe.delete(f"row:{off+j:012d}")
            pipe.execute()
        disk_before = dir_size_bytes(d)
        gc_t0 = time.perf_counter()
        r.bgrewriteaof()
        while r.info("persistence").get("aof_rewrite_in_progress", 0):
            time.sleep(0.05)
        gc_ms = round((time.perf_counter() - gc_t0) * 1000.0, 2)
        disk_after = dir_size_bytes(d)
        rss, hwm = read_rss_hwm_mib(proc.pid)
        r.close()
        live_logical = (n_rows // 2) * (16 + 128)
        return {
            "rows_inserted": n_rows, "live_rows_final": n_rows // 2,
            "insert_rows_per_s": round(n_rows / ins_s, 1),
            "disk_bytes_before_gc": disk_before, "disk_bytes_after_gc": disk_after,
            "space_amplification_before_gc": round(disk_before / live_logical, 2),
            "space_amplification_after_gc": round(disk_after / live_logical, 2),
            "gc_reclaim_pct": round(((disk_before - disk_after) / max(disk_before, 1)) * 100.0, 2),
            "gc_bgrewrite_ms": gc_ms, "rss_mib": rss, "peak_rss_hwm_mib": hwm,
        }
    finally:
        kill_proc(proc)
        shutil.rmtree(d, ignore_errors=True)


def main():
    out_json = sys.argv[1] if len(sys.argv) > 1 else "/tmp/12-4-storage-apps-final-benchmark.json"
    out_md = sys.argv[2] if len(sys.argv) > 2 else "/tmp/12-4-deep-comparison-executive-report.md"
    rs_bin = "/root/rdb/target/release/examples/deep_storage_longevity"
    root = tempfile.mkdtemp(prefix="rdb-deep-12-4-")
    try:
        print("[12-4] 1/5: ORkv physical longevity (1M + 50%U/50%D WA/SA/GC) + 100MB/500MB/2GB cold-restart + rdb 3-apps...", flush=True)
        rs_json = os.path.join(root, "rs_12_4.json")
        subprocess.run([rs_bin, rs_json], check=True)
        rs_data = json.load(open(rs_json))

        print("[12-4] 2/5: SQLite 3.37.2 WAL storage longevity + 100MB/500MB/2GB cold-restart...", flush=True)
        sq_store = bench_sqlite_storage_and_cold(root)
        print("[12-4] 3/5: MySQL 8.0.44 InnoDB storage profile + OPTIMIZE TABLE...", flush=True)
        my_store = bench_mysql8_storage_profile(root)
        print("[12-4] 4/5: Redis 6.0.16 AOF storage profile + BGREWRITEAOF...", flush=True)
        rd_store = bench_redis6_aof_storage_profile(root)
        print("[12-4] 5/5: SQLite 3.37.2 WAL 3-App Workloads (code-grapher / xianmeng 64c / opencoder 16c)...", flush=True)
        sq_apps = bench_sqlite_3apps(root)

        report = {
            "meta": {"host": socket.gethostname(), "isolation": "100% /tmp isolated dirs, zero live data touched"},
            "storage_physical_profile": {
                "orkv": rs_data["orkv_physical_longevity"],
                "sqlite3_wal": sq_store,
                "mysql8_innodb": my_store,
                "redis6_aof": rd_store,
            },
            "cold_restart_curve": {
                "orkv": rs_data["orkv_cold_restart_curve"],
                "sqlite3_wal": sq_store["cold_restart_curve"],
            },
            "three_apps_e2e": {
                "rdb_embedded": rs_data["rdb_embedded_3apps"],
                "sqlite3_wal": sq_apps,
            },
        }
        Path(out_json).write_text(json.dumps(report, indent=2))
        Path(out_md).write_text(render_executive_report(report))
        print(f"WROTE {out_json} and {out_md}", flush=True)
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
