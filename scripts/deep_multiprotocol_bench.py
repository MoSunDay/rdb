#!/usr/bin/env python3
"""Pure-functional (0 class) multi-protocol head-to-head benchmark orchestrator (12-2):
rdb RESP vs native Redis 6.0.16 (mem / AOF everysec / AOF always) + Kafka + AMQP lapin + ES + S3."""

import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import time
import redis

from deep_multiprotocol_es_s3 import bench_es_suite, bench_s3_suite, rss_mib
from deep_multiprotocol_report import render_mp_report


def free_port_block(start=45100):
    for base in range(start, 49500, 20):
        socks = []
        ok = True
        for off in range(15):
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
    raise RuntimeError("no free port block")


def pct_stats(lats_ms, elapsed_s, ops, errors=0):
    s = sorted(lats_ms)
    def at(p):
        if not s:
            return 0.0
        return round(s[min(len(s) - 1, int(len(s) * p / 100.0))], 3)
    return {
        "ops": ops,
        "errors": errors,
        "elapsed_s": round(elapsed_s, 3),
        "ops_per_s": round(ops / elapsed_s, 1) if elapsed_s > 0 else 0.0,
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


def wait_redis_ping(port, password=None):
    deadline = time.time() + 15.0
    while time.time() < deadline:
        try:
            r = redis.Redis(host="127.0.0.1", port=port, password=password, socket_timeout=2.0)
            if r.ping():
                r.close()
                return
        except Exception:
            time.sleep(0.1)
    raise RuntimeError(f"RESP server on port {port} did not respond to PING")


def start_redis6(work_dir, port, mode):
    d = work_dir / f"redis_{mode}"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir(parents=True)
    cmd = [
        "/usr/bin/redis-server", "--port", str(port), "--bind", "127.0.0.1",
        "--dir", str(d), "--save", "", "--protected-mode", "no",
    ]
    if mode == "aof_everysec":
        cmd += ["--appendonly", "yes", "--appendfsync", "everysec"]
    elif mode == "aof_always":
        cmd += ["--appendonly", "yes", "--appendfsync", "always"]
    else:
        cmd += ["--appendonly", "no"]
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wait_redis_ping(port)
    return proc


def start_rdb_standalone(work_dir, base_port, token, tag):
    d = work_dir / f"rdb_{tag}"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir(parents=True)
    proc = subprocess.Popen(
        [
            "/root/rdb/target/release/rdb", "standalone",
            "--dir", str(d), "--host", "127.0.0.1", "--port", str(base_port),
            "--token", token, "--storage-backend", "orkv", "--disable-legacy-raft",
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    wait_redis_ping(base_port, password=token)
    return proc


def bench_resp_full_matrix(port, password, pid, is_strict_fsync=False):
    r = redis.Redis(host="127.0.0.1", port=port, password=password, decode_responses=False)
    n_single = 200 if is_strict_fsync else 1500
    n_pipe = 20 if is_strict_fsync else 80

    # 1. Single SET & GET
    set_l, t0 = [], time.perf_counter()
    for i in range(n_single):
        s0 = time.perf_counter()
        r.set(f"str:{i}", b"V" * 128)
        set_l.append((time.perf_counter() - s0) * 1000.0)
    set_st = pct_stats(set_l, time.perf_counter() - t0, n_single)

    get_l, t1 = [], time.perf_counter()
    for i in range(1500):
        s0 = time.perf_counter()
        assert r.get(f"str:{i % n_single}") is not None
        get_l.append((time.perf_counter() - s0) * 1000.0)
    get_st = pct_stats(get_l, time.perf_counter() - t1, 1500)

    # 2. Pipeline 16 & 64 (SET & GET)
    def run_pipe(depth, op):
        lats, tp0 = [], time.perf_counter()
        for b in range(n_pipe):
            s0 = time.perf_counter()
            p = r.pipeline(transaction=False)
            for j in range(depth):
                k = f"p{depth}:{(b * depth + j) % 2000}"
                if op == "set":
                    p.set(k, b"P" * 64)
                else:
                    p.get(k)
            p.execute()
            lats.append((time.perf_counter() - s0) * 1000.0)
        return pct_stats(lats, time.perf_counter() - tp0, n_pipe * depth)

    p16_set = run_pipe(16, "set")
    p16_get = run_pipe(16, "get")
    p64_set = run_pipe(64, "set")
    p64_get = run_pipe(64, "get")

    # 3. Hash (HSET + HGETALL)
    hl, th = [], time.perf_counter()
    n_h = 80 if is_strict_fsync else 300
    for i in range(n_h):
        s0 = time.perf_counter()
        r.hset(f"h:{i}", mapping={"f1": "v1", "f2": "v2", "f3": "v3", "f4": "v4"})
        assert len(r.hgetall(f"h:{i}")) == 4
        hl.append((time.perf_counter() - s0) * 1000.0)
    hash_st = pct_stats(hl, time.perf_counter() - th, n_h * 2)

    # 4. ZSet (ZADD + ZRANGEBYSCORE)
    zl, tz = [], time.perf_counter()
    n_z = 80 if is_strict_fsync else 300
    for i in range(n_z):
        s0 = time.perf_counter()
        r.zadd("z:rank", {f"m{i}": float(i)})
        assert r.zrangebyscore("z:rank", max(0, i - 10), i)
        zl.append((time.perf_counter() - s0) * 1000.0)
    zset_st = pct_stats(zl, time.perf_counter() - tz, n_z * 2)

    # 5. Streams (XADD + XGROUP CREATE + XREADGROUP)
    sl, ts = [], time.perf_counter()
    n_s = 60 if is_strict_fsync else 200
    r.xadd("st_ev/q0", {"k": "init"})
    r.xgroup_create("st_ev/q0", "cg1", id="0", mkstream=True)
    for i in range(n_s):
        s0 = time.perf_counter()
        r.xadd("st_ev/q0", {"seq": str(i), "msg": "payload"})
        msgs = r.xreadgroup("cg1", "c1", {"st_ev/q0": ">"}, count=1)
        assert msgs
        sl.append((time.perf_counter() - s0) * 1000.0)
    stream_st = pct_stats(sl, time.perf_counter() - ts, n_s * 2)

    # 6. HyperLogLog (PFADD + PFCOUNT)
    hll_l, thll = [], time.perf_counter()
    n_hll = 60 if is_strict_fsync else 200
    for i in range(n_hll):
        s0 = time.perf_counter()
        r.pfadd("hll:uv", f"u{i}", f"u{i+10000}")
        assert r.pfcount("hll:uv") >= 1
        hll_l.append((time.perf_counter() - s0) * 1000.0)
    hll_st = pct_stats(hll_l, time.perf_counter() - thll, n_hll * 2)

    # 7. List (LPUSH + RPOP)
    ll, tl = [], time.perf_counter()
    n_l = 80 if is_strict_fsync else 300
    for i in range(n_l):
        s0 = time.perf_counter()
        r.lpush("list:q", f"item_{i}")
        assert r.rpop("list:q") is not None
        ll.append((time.perf_counter() - s0) * 1000.0)
    list_st = pct_stats(ll, time.perf_counter() - tl, n_l * 2)

    # 8. PubSub (PUBLISH -> subscribed client receive; honest unsupported capture)
    try:
        ps = r.pubsub(ignore_subscribe_messages=True)
        ps.subscribe("ch:bench")
        time.sleep(0.05)
        pub_l, tpub = [], time.perf_counter()
        for i in range(100):
            s0 = time.perf_counter()
            r.publish("ch:bench", f"m{i}")
            msg = ps.get_message(timeout=2.0)
            while msg is None:
                msg = ps.get_message(timeout=2.0)
            pub_l.append((time.perf_counter() - s0) * 1000.0)
        ps.close()
        pubsub_st = pct_stats(pub_l, time.perf_counter() - tpub, 100)
    except Exception as exc:
        pubsub_st = {"supported": False, "note": str(exc)}

    mem_mib = rss_mib(pid)
    r.close()
    return {
        "single_set": set_st,
        "single_get": get_st,
        "pipeline16_set": p16_set,
        "pipeline16_get": p16_get,
        "pipeline64_set": p64_set,
        "pipeline64_get": p64_get,
        "hash_hset_hgetall": hash_st,
        "zset_zadd_zrangebyscore": zset_st,
        "streams_xadd_xreadgroup": stream_st,
        "list_lpush_rpop": list_st,
        "hyperloglog_pfadd_pfcount": hll_st,
        "pubsub_publish_recv": pubsub_st,
        "server_rss_mib": mem_mib,
    }


def main():
    out_json = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("/tmp/12-2-multiprotocol-vs-redis6-bench.json")
    out_md = Path(sys.argv[2]) if len(sys.argv) > 2 else Path("/tmp/12-2-multiprotocol-report.md")
    work = Path(f"/tmp/rdb-deep-mp-{os.getpid()}")
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    procs = []
    try:
        # 1. Native Redis 6.0.16 (mem / aof_everysec / aof_always)
        redis_res = {}
        p_cur = free_port_block(45100)
        for mode, strict in (("mem_only", False), ("aof_everysec", False), ("aof_always", True)):
            p = start_redis6(work, p_cur, mode)
            procs.append(p)
            redis_res[mode] = bench_resp_full_matrix(p_cur, None, p.pid, is_strict_fsync=strict)
            stop_proc(p)
            p_cur += 20

        # 2. rdb ORkv standalone (RESP + ES + S3)
        rdb_base = free_port_block(p_cur + 20)
        tok = "mp-12-2-token"
        p_rdb = start_rdb_standalone(work, rdb_base, tok, "main")
        procs.append(p_rdb)
        rdb_resp = bench_resp_full_matrix(rdb_base, tok, p_rdb.pid, is_strict_fsync=True)
        es_res = bench_es_suite(rdb_base + 9, tok, p_rdb.pid, pct_stats)
        s3_res = bench_s3_suite(rdb_base + 10, tok, pct_stats)
        stop_proc(p_rdb)

        # 3. Rust Kafka Wire + Official lapin AMQP + SIGKILL recovery
        k_port = free_port_block(rdb_base + 40)
        rust_raw = subprocess.check_output(
            ["/root/rdb/target/release/examples/deep_multiprotocol_cmp", str(k_port), tok],
            text=True,
        )
        rust_data = json.loads(rust_raw)

        report = {
            "todo": "12-2",
            "durability_disclosure": {
                "redis6_mem_only": "Redis 6.0.16 --save '' --appendonly no (pure volatile RAM)",
                "redis6_aof_everysec": "Redis 6.0.16 --appendonly yes --appendfsync everysec",
                "redis6_aof_always": "Redis 6.0.16 --appendonly yes --appendfsync always (strict per-write fsync)",
                "rdb_orkv_resp": "rdb v0.3 ORkv default GroupCommitSync (strict per-write fsync durable LSM)",
            },
            "redis_6_0_16": redis_res,
            "rdb_orkv_resp": rdb_resp,
            "rdb_kafka_wire": rust_data["kafka_wire"],
            "rdb_amqp_lapin": rust_data["amqp_lapin"],
            "rdb_elasticsearch_http": es_res,
            "rdb_s3_http": s3_res,
        }
        out_json.write_text(json.dumps(report, indent=2))
        out_md.write_text(render_mp_report(report))
        print(f"WROTE {out_json} and {out_md}")
    finally:
        for p in procs:
            stop_proc(p)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
