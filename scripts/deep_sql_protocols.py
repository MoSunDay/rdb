"""Pure-functional (0 class) rdb 5-protocol overhead benchmark helper (12-1)."""

import concurrent.futures
import ctypes
import hashlib
import http.client
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import time
import urllib.request
import pymysql


def pgwire_connect(port, token):
    s = socket.create_connection(("127.0.0.1", port), timeout=5.0)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    body = b"\x00\x03\x00\x00user\x00root\x00database\x00rdb\x00\x00"
    s.sendall(struct.pack("!I", len(body) + 4) + body)
    def recv_exact(n):
        buf = bytearray()
        while len(buf) < n:
            ch = s.recv(n - len(buf))
            if not ch:
                raise RuntimeError("pgwire eof")
            buf.extend(ch)
        return bytes(buf)
    while True:
        tag = recv_exact(1)
        ln = struct.unpack("!I", recv_exact(4))[0]
        payload = recv_exact(ln - 4)
        if tag == b"R":
            auth = struct.unpack("!I", payload[:4])[0]
            if auth == 3:
                pw = token.encode() + b"\x00"
                s.sendall(b"p" + struct.pack("!I", len(pw) + 4) + pw)
            elif auth == 5:
                salt = payload[4:8]
                h1 = hashlib.md5((token + "root").encode()).hexdigest().encode()
                h2 = b"md5" + hashlib.md5(h1 + salt).hexdigest().encode() + b"\x00"
                s.sendall(b"p" + struct.pack("!I", len(h2) + 4) + h2)
        elif tag == b"E":
            raise RuntimeError(f"pgwire error: {payload!r}")
        elif tag == b"Z":
            return s, recv_exact


def pgwire_query(s, recv_exact, sql):
    q = sql.encode() + b"\x00"
    s.sendall(b"Q" + struct.pack("!I", len(q) + 4) + q)
    while True:
        tag = recv_exact(1)
        ln = struct.unpack("!I", recv_exact(4))[0]
        _ = recv_exact(ln - 4)
        if tag == b"Z":
            return


def bench_rdb_protocols(work_dir, base_port, token, pct_stats, stop_proc):
    rdb_bin = Path("/root/rdb/target/release/rdb")
    so_path = Path("/root/rdb/target/release/librdb_sqlite_proxy.so")
    srv_dir = work_dir / "rdb_proto_srv"
    uds_dir = work_dir / "rdb_proto_uds"
    srv_dir.mkdir(parents=True)
    uds_dir.mkdir(parents=True)
    proc = subprocess.Popen(
        [str(rdb_bin), "standalone", "--dir", str(srv_dir), "--unix-socket-dir", str(uds_dir), "--host", "127.0.0.1", "--port", str(base_port), "--token", token, "--storage-backend", "orkv", "--disable-legacy-raft"],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    hrana_port, mysql_port, pg_port = base_port + 11, base_port + 5, base_port + 12
    deadline = time.time() + 15.0
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{hrana_port}/health", timeout=1.0) as r:
                if r.status == 200:
                    break
        except Exception:
            time.sleep(0.1)
    try:
        # Seed 2,000 rows via MySQL Wire
        mc = pymysql.connect(host="127.0.0.1", port=mysql_port, user="root", password=token, database="rdb", autocommit=True)
        mcur = mc.cursor()
        mcur.execute("CREATE TABLE proto_kv (id INT PRIMARY KEY, val INT)")
        mcur.execute("BEGIN")
        for i in range(1, 2001):
            mcur.execute(f"INSERT INTO proto_kv VALUES ({i}, {i * 10})")
        mcur.execute("COMMIT")

        # 1. MySQL Wire (500 point reads)
        mlats, t0 = [], time.perf_counter()
        for i in range(1, 501):
            s0 = time.perf_counter()
            mcur.execute(f"SELECT val FROM proto_kv WHERE id = {(i % 2000) + 1}")
            assert mcur.fetchone()
            mlats.append((time.perf_counter() - s0) * 1000.0)
        mc.close()

        # 2. PGWire (500 point reads)
        ps, precv = pgwire_connect(pg_port, token)
        plats, t1 = [], time.perf_counter()
        for i in range(1, 501):
            s0 = time.perf_counter()
            pgwire_query(ps, precv, f"SELECT val FROM proto_kv WHERE id = {(i % 2000) + 1}")
            plats.append((time.perf_counter() - s0) * 1000.0)
        ps.close()

        # 3. Hrana HTTP/1.1 Keep-Alive (500 single + 50x10 Pipeline)
        hc = http.client.HTTPConnection("127.0.0.1", hrana_port, timeout=10)
        hdrs = {"Authorization": f"Bearer {token}", "Content-Type": "application/json", "Connection": "keep-alive"}
        hlats, t2 = [], time.perf_counter()
        baton = None
        for i in range(1, 501):
            s0 = time.perf_counter()
            body = json.dumps({"baton": baton, "requests": [{"type": "execute", "stmt": {"sql": f"SELECT val FROM proto_kv WHERE id = {(i % 2000) + 1}"}}]})
            hc.request("POST", "/v2/pipeline", body=body, headers=hdrs)
            resp = json.loads(hc.getresponse().read())
            baton = resp.get("baton")
            hlats.append((time.perf_counter() - s0) * 1000.0)
        pl_lats, t3 = [], time.perf_counter()
        for b in range(50):
            s0 = time.perf_counter()
            reqs = [{"type": "execute", "stmt": {"sql": f"SELECT val FROM proto_kv WHERE id = {((b * 10 + j) % 2000) + 1}"}} for j in range(10)]
            hc.request("POST", "/v2/pipeline", body=json.dumps({"baton": baton, "requests": reqs}), headers=hdrs)
            resp = json.loads(hc.getresponse().read())
            baton = resp.get("baton")
            pl_lats.append((time.perf_counter() - s0) * 1000.0 / 10.0)
        if baton:
            hc.request("POST", "/v2/pipeline", body=json.dumps({"baton": baton, "requests": [{"type": "close"}]}), headers=hdrs)
            hc.getresponse().read()
        hc.close()

        # 4. rdb-sqlite-proxy C-ABI (ctypes.CDLL, 200 point reads on isolated proxy file)
        os.environ["RDB_SQLITE_SERVER"] = f"http://127.0.0.1:{hrana_port}"
        os.environ["RDB_AUTH_TOKEN"] = token
        lib = ctypes.CDLL(str(so_path))
        lib.sqlite3_open_v2.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p), ctypes.c_int, ctypes.c_char_p]
        lib.sqlite3_exec.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
        lib.sqlite3_prepare_v2.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int, ctypes.POINTER(ctypes.c_void_p), ctypes.POINTER(ctypes.c_char_p)]
        lib.sqlite3_bind_int.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int]
        lib.sqlite3_step.argtypes = [ctypes.c_void_p]
        lib.sqlite3_reset.argtypes = [ctypes.c_void_p]
        lib.sqlite3_finalize.argtypes = [ctypes.c_void_p]
        lib.sqlite3_close_v2.argtypes = [ctypes.c_void_p]
        pdb = ctypes.c_void_p()
        pfile = work_dir / "proto_cabi.db"
        assert lib.sqlite3_open_v2(str(pfile).encode(), ctypes.byref(pdb), 6, None) == 0
        assert lib.sqlite3_exec(pdb, b"CREATE TABLE kv (id INT PRIMARY KEY, val INT); INSERT INTO kv VALUES (1, 10), (2, 20), (3, 30);", None, None, None) == 0
        st = ctypes.c_void_p()
        assert lib.sqlite3_prepare_v2(pdb, b"SELECT val FROM kv WHERE id = ?", -1, ctypes.byref(st), None) == 0
        clats_p, t4 = [], time.perf_counter()
        for i in range(1, 201):
            s0 = time.perf_counter()
            lib.sqlite3_bind_int(st, 1, (i % 3) + 1)
            assert lib.sqlite3_step(st) == 100
            lib.sqlite3_reset(st)
            clats_p.append((time.perf_counter() - s0) * 1000.0)
        lib.sqlite3_finalize(st)
        lib.sqlite3_close_v2(pdb)

        # 5. rdb-sqlite-proxy C-ABI over UDS (`unix://`) pooled Keep-Alive + auto-pipeline (`15-5`)
        uds_sock = uds_dir / "rdb.sock"
        os.environ["RDB_SQLITE_SERVER"] = f"unix://{uds_sock}"
        pdb_u = ctypes.c_void_p()
        ufile = work_dir / "proto_cabi_uds.db"
        assert lib.sqlite3_open_v2(str(ufile).encode(), ctypes.byref(pdb_u), 6, None) == 0
        assert lib.sqlite3_exec(pdb_u, b"CREATE TABLE kvu (id INT PRIMARY KEY, val INT); INSERT INTO kvu VALUES (1, 10), (2, 20), (3, 30);", None, None, None) == 0
        stu = ctypes.c_void_p()
        assert lib.sqlite3_prepare_v2(pdb_u, b"SELECT val FROM kvu WHERE id = ?", -1, ctypes.byref(stu), None) == 0
        ulats, t5 = [], time.perf_counter()
        for i in range(1, 201):
            s0 = time.perf_counter()
            lib.sqlite3_bind_int(stu, 1, (i % 3) + 1)
            assert lib.sqlite3_step(stu) == 100
            lib.sqlite3_reset(stu)
            ulats.append((time.perf_counter() - s0) * 1000.0)
        lib.sqlite3_finalize(stu)
        lib.sqlite3_close_v2(pdb_u)

        pipe_sql = "; ".join(f"SELECT val FROM kvu WHERE id = {(j % 3) + 1}" for j in range(32)).encode()
        def uds_pipe_worker(wid: int) -> list:
            dbw = ctypes.c_void_p()
            assert lib.sqlite3_open_v2(str(ufile).encode(), ctypes.byref(dbw), 6, None) == 0
            wl = []
            for _ in range(40):
                s0 = time.perf_counter()
                assert lib.sqlite3_exec(dbw, pipe_sql, None, None, None) == 0
                wl.append((time.perf_counter() - s0) * 1000.0 / 32.0)
            lib.sqlite3_close_v2(dbw)
            return wl

        t6 = time.perf_counter()
        up_lats = []
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
            for fut in [ex.submit(uds_pipe_worker, w) for w in range(8)]:
                up_lats.extend(fut.result())
        up_elapsed = time.perf_counter() - t6

        return {
            "mysql_wire_500_reads": pct_stats(mlats, time.perf_counter() - t0, 500),
            "pgwire_500_reads": pct_stats(plats, time.perf_counter() - t1, 500),
            "hrana_keepalive_500_reads": pct_stats(hlats, time.perf_counter() - t2, 500),
            "hrana_pipeline10_per_stmt": pct_stats(pl_lats, time.perf_counter() - t3, 500),
            "sqlite_proxy_cabi_200_reads": pct_stats(clats_p, time.perf_counter() - t4, 200),
            "sqlite_proxy_cabi_uds_200_reads": pct_stats(ulats, time.perf_counter() - t5, 200),
            "sqlite_proxy_cabi_uds_pipeline_c8": pct_stats(up_lats, up_elapsed, 8 * 40 * 32),
        }
    finally:
        stop_proc(proc)


