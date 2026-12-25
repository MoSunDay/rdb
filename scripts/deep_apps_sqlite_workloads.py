"""Pure-functional (0 class) SQLite 3.37.2 WAL 3-App Workloads for 12-4."""

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import sqlite3
import time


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


def bench_sqlite_3apps(root):
    # 1. code-grapher (14 repos, 100k symbols + 100k edges = 200k rows)
    cg_db = Path(root) / "app_cg_sqlite.db"
    c = sqlite3.connect(str(cg_db))
    c.execute("PRAGMA journal_mode=WAL")
    c.execute("PRAGMA synchronous=OFF")
    for ddl in [
        "CREATE TABLE repos (id INTEGER PRIMARY KEY, name TEXT NOT NULL, root_path TEXT NOT NULL)",
        "CREATE TABLE symbols (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, file_path TEXT NOT NULL, line_no INTEGER NOT NULL)",
        "CREATE INDEX idx_sym_repo ON symbols (repo_id)",
        "CREATE INDEX idx_sym_name ON symbols (name)",
        "CREATE TABLE edges (id INTEGER PRIMARY KEY, repo_id INTEGER NOT NULL, src_id INTEGER NOT NULL, dst_id INTEGER NOT NULL, kind TEXT NOT NULL)",
        "CREATE INDEX idx_edge_src ON edges (src_id)",
        "CREATE INDEX idx_edge_repo ON edges (repo_id)",
    ]:
        c.execute(ddl)
    c.executemany("INSERT INTO repos VALUES (?, ?, ?)", [(r, f"repo_{r:02d}", f"/src/repo_{r:02d}") for r in range(1, 15)])
    c.commit()

    t_idx = time.perf_counter()
    for ch in range(0, 100_000, 200):
        c.executemany("INSERT INTO symbols VALUES (?,?,?,?,?,?)",
                      [(i+1, (i % 14)+1, f"fn_sym_{i+1:06d}", "function", f"src/m_{i%50}.rs", i % 400) for i in range(ch, ch+200)])
        c.commit()
    for ch in range(0, 100_000, 200):
        c.executemany("INSERT INTO edges VALUES (?,?,?,?,?)",
                      [(i+1, (i % 14)+1, (i % 100_000)+1, ((i*7+13) % 100_000)+1, "calls") for i in range(ch, ch+200)])
        c.commit()
    idx_s = time.perf_counter() - t_idx

    rlats, t_rl = [], time.perf_counter()
    for _ in range(30):
        s0 = time.perf_counter()
        assert len(c.execute("SELECT repo_id, COUNT(*) FROM symbols GROUP BY repo_id").fetchall()) == 14
        assert len(c.execute("SELECT repo_id, COUNT(*) FROM edges GROUP BY repo_id").fetchall()) == 14
        rlats.append((time.perf_counter() - s0) * 1000.0)
    repos_list = pct_stats(rlats, time.perf_counter() - t_rl, 30)

    slats, t_sr = [], time.perf_counter()
    for i in range(200):
        tgt = f"fn_sym_{(i*499)%100_000+1:06d}"
        s0 = time.perf_counter()
        assert len(c.execute("SELECT id, repo_id, file_path FROM symbols WHERE name=?", (tgt,)).fetchall()) == 1
        slats.append((time.perf_counter() - s0) * 1000.0)
    sym_search = pct_stats(slats, time.perf_counter() - t_sr, 200)

    blats, t_bfs = [], time.perf_counter()
    for i in range(50):
        s0 = time.perf_counter()
        frontier = [(i * 197) % 100_000 + 1]
        for _ in range(3):
            if not frontier:
                break
            f32 = frontier[:32]
            qs = ",".join("?" for _ in f32)
            frontier = [r[0] for r in c.execute(f"SELECT dst_id FROM edges WHERE src_id IN ({qs})", f32).fetchall()]
        blats.append((time.perf_counter() - s0) * 1000.0)
    bfs_3hop = pct_stats(blats, time.perf_counter() - t_bfs, 50)

    t_del = time.perf_counter()
    c.execute("DELETE FROM edges WHERE repo_id=14")
    c.execute("DELETE FROM symbols WHERE repo_id=14")
    c.execute("DELETE FROM repos WHERE id=14")
    c.commit()
    cascade_ms = round((time.perf_counter() - t_del) * 1000.0, 2)
    c.close()

    # 2. xianmeng 64-concurrency ACID conservation on SQLite WAL
    xm_db = Path(root) / "app_xm_sqlite.db"
    cx = sqlite3.connect(str(xm_db))
    cx.execute("PRAGMA journal_mode=WAL")
    cx.execute("PRAGMA synchronous=NORMAL")
    cx.execute("CREATE TABLE players (id INTEGER PRIMARY KEY, gold INTEGER NOT NULL, xp INTEGER NOT NULL)")
    cx.execute("CREATE TABLE ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, buyer INTEGER NOT NULL, seller INTEGER NOT NULL, amt INTEGER NOT NULL)")
    cx.executemany("INSERT INTO players VALUES (?, 10000, 0)", [(i,) for i in range(1, 257)])
    cx.commit()
    cx.close()

    def xm_worker(w):
        cw = sqlite3.connect(str(xm_db), timeout=30.0)
        cw.execute("PRAGMA busy_timeout=30000")
        cw.execute("PRAGMA synchronous=NORMAL")
        lats = []
        for k in range(40):
            p1, p2, amt = ((w*4 + (k%2)) % 256) + 1, ((w*4 + 2 + (k%2)) % 256) + 1, ((k%5)+1)*10
            s0 = time.perf_counter()
            for _ in range(20):
                try:
                    cw.execute("BEGIN IMMEDIATE")
                    cw.execute("UPDATE players SET gold=gold-?, xp=xp+5 WHERE id=?", (amt, p1))
                    cw.execute("UPDATE players SET gold=gold+?, xp=xp+5 WHERE id=?", (amt, p2))
                    cw.execute("INSERT INTO ledger (buyer, seller, amt) VALUES (?,?,?)", (p1, p2, amt))
                    cw.commit()
                    break
                except sqlite3.OperationalError:
                    cw.rollback()
                    time.sleep(0.002)
            lats.append((time.perf_counter() - s0) * 1000.0)
        cw.close()
        return lats

    tx0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=64) as pool:
        xm_lats = [x for sub in pool.map(xm_worker, range(64)) for x in sub]
    xm_el = time.perf_counter() - tx0
    cv = sqlite3.connect(str(xm_db))
    gold_ok = cv.execute("SELECT SUM(gold) FROM players").fetchone()[0] == 256 * 10_000
    cv.close()
    xm_st = pct_stats(xm_lats, xm_el, 64 * 40)
    xm_st["concurrency"], xm_st["gold_conservation_ok"] = 64, gold_ok

    # 3. opencoder 16-concurrency TUI+Server session writes + cold reopen
    oc_db = Path(root) / "app_oc_sqlite.db"
    co = sqlite3.connect(str(oc_db))
    co.execute("PRAGMA journal_mode=WAL")
    co.execute("PRAGMA synchronous=FULL")
    co.execute("CREATE TABLE sessions (id INTEGER PRIMARY KEY, title TEXT NOT NULL, updated_ms INTEGER NOT NULL)")
    co.execute("CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id INTEGER NOT NULL, role TEXT NOT NULL, body TEXT NOT NULL)")
    co.execute("CREATE TABLE checkpoints (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id INTEGER NOT NULL, snap_hash TEXT NOT NULL)")
    co.executemany("INSERT INTO sessions VALUES (?, ?, 1000)", [(i, f"sess_{i}") for i in range(1, 17)])
    co.commit()
    co.close()

    def oc_worker(w):
        cw = sqlite3.connect(str(oc_db), timeout=30.0)
        cw.execute("PRAGMA busy_timeout=30000")
        cw.execute("PRAGMA synchronous=FULL")
        sid, lats = w + 1, []
        for k in range(40):
            s0 = time.perf_counter()
            for _ in range(20):
                try:
                    cw.execute("BEGIN IMMEDIATE")
                    cw.execute("INSERT INTO messages (session_id, role, body) VALUES (?,?,?)", (sid, "assistant", f"payload_msg_{w}_{k}"))
                    if k % 5 == 0:
                        cw.execute("INSERT INTO checkpoints (session_id, snap_hash) VALUES (?,?)", (sid, f"sha_{w}_{k}"))
                    cw.execute("UPDATE sessions SET updated_ms=? WHERE id=?", (2000 + k, sid))
                    cw.commit()
                    break
                except sqlite3.OperationalError:
                    cw.rollback()
                    time.sleep(0.002)
            lats.append((time.perf_counter() - s0) * 1000.0)
        cw.close()
        return lats

    to0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=16) as pool:
        oc_lats = [x for sub in pool.map(oc_worker, range(16)) for x in sub]
    oc_el = time.perf_counter() - to0
    tr0 = time.perf_counter()
    cr = sqlite3.connect(str(oc_db))
    got_msgs = cr.execute("SELECT COUNT(*) FROM messages").fetchone()[0]
    cr.close()
    oc_st = pct_stats(oc_lats, oc_el, 16 * 40)
    oc_st.update({"concurrency": 16, "messages_recovered": got_msgs, "rpo_zero": got_msgs == 16 * 40, "cold_reopen_ms": round((time.perf_counter() - tr0) * 1000.0, 2)})

    return {
        "code_grapher": {
            "rows_indexed": 200_000, "batch_200_index_s": round(idx_s, 3), "batch_200_rows_per_s": round(200_000 / idx_s, 1),
            "repos_list": repos_list, "symbols_search": sym_search, "bfs_3hop": bfs_3hop, "cascade_delete_1repo_ms": cascade_ms,
        },
        "xianmeng_64c": xm_st, "opencoder_16c": oc_st,
    }
