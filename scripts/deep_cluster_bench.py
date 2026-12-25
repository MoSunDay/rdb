"""12-3 Real Multi-Process Cluster Benchmark (pure functional, 0 class):
1) Head-to-head real processes: Single-Node ORkv vs Legacy 3-Node openraft+Slot vs ORkv V5 NativeCluster (HA3)
2) Real Leader SIGKILL failover (Legacy 3-node vs ORkv V5 HA3) + Real Dual-Node SIGKILL (HA5 & HA7) with RPO=0
3) Invokes target/release/examples/deep_cluster_v5_cmp for HA1/3/5/7, Multi-Region 1/16/64/256 + LZ4,
   WAN RTT 0/5/20/50ms matrix, and online ops P99 jitter + EpochFence 100% brain-split rejection.
"""
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
import redis
import requests
from deep_cluster_report import render_cluster_report
def pct_stats(lats, elapsed_s, ops):
    if not lats:
        return {"ops": ops, "ops_per_s": 0.0, "p50_ms": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "p999_ms": 0.0, "max_ms": 0.0}
    s = sorted(lats)
    def at(p):
        idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
        return round(s[idx], 3)
    return {
        "ops": ops,
        "elapsed_s": round(elapsed_s, 3),
        "ops_per_s": round(ops / max(elapsed_s, 1e-9), 1),
        "p50_ms": at(0.50),
        "p95_ms": at(0.95),
        "p99_ms": at(0.99),
        "p999_ms": at(0.999),
        "max_ms": round(s[-1], 3),
    }
def rss_mib(pid):
    try:
        for line in open(f"/proc/{pid}/status"):
            if line.startswith("VmRSS:"):
                return round(int(line.split()[1]) / 1024.0, 1)
    except Exception:
        return 0.0
    return 0.0
def pick_port_blocks(count, stride=16, start=31000):
    bases, held = [], []
    for base in range(start, 58000, stride):
        socks, ok = [], True
        for off in range(stride):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.bind(("127.0.0.1", base + off))
                socks.append(s)
            except OSError:
                s.close()
                ok = False
                break
        if ok:
            held.extend(socks)
            bases.append(base)
            if len(bases) == count:
                for s in held:
                    s.close()
                return bases
        else:
            for s in socks:
                s.close()
    for s in held:
        s.close()
    raise RuntimeError(f"failed to allocate {count} disjoint {stride}-port blocks")
def kill_all(procs):
    for p in procs:
        if p and p.poll() is None:
            try:
                os.kill(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
    for p in procs:
        if p:
            try:
                p.wait(timeout=5)
            except Exception:
                pass
def wait_resp_ready(port, token, timeout=30.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            r = redis.Redis(host="127.0.0.1", port=port, password=token, socket_timeout=2.0)
            if r.ping():
                r.close()
                return
        except Exception:
            time.sleep(0.1)
    raise RuntimeError(f"RESP port {port} not ready within {timeout}s")
def bench_resp_rw(port, token, prefix, writes=300, reads=1000):
    r = redis.Redis(host="127.0.0.1", port=port, password=token, socket_timeout=5.0)
    val = "X" * 256
    for i in range(10):
        r.set(f"{prefix}:w:{i}", val)
    wlats, t0 = [], time.perf_counter()
    for i in range(writes):
        s0 = time.perf_counter()
        r.set(f"{prefix}:k:{i:04d}", val)
        wlats.append((time.perf_counter() - s0) * 1000.0)
    w_st = pct_stats(wlats, time.perf_counter() - t0, writes)
    rlats, t1 = [], time.perf_counter()
    for i in range(reads):
        s0 = time.perf_counter()
        got = r.get(f"{prefix}:k:{i % writes:04d}")
        assert got is not None
        rlats.append((time.perf_counter() - s0) * 1000.0)
    r_st = pct_stats(rlats, time.perf_counter() - t1, reads)
    r.close()
    return w_st, r_st
def bench_single_node_proc(rdb_bin, root, token):
    base = pick_port_blocks(1, 16, 31000)[0]
    d = Path(root) / "single_node"
    d.mkdir(parents=True, exist_ok=True)
    p = subprocess.Popen(
        [rdb_bin, "standalone", "--dir", str(d), "--host", "127.0.0.1", "--port", str(base),
         "--token", token, "--storage-backend", "orkv", "--disable-legacy-raft"],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    try:
        wait_resp_ready(base, token)
        w_st, r_st = bench_resp_rw(base, token, "sn", 300, 1000)
        mem = rss_mib(p.pid)
        return {"write": w_st, "read": r_st, "total_rss_mib": mem, "per_node_rss_mib": [mem]}
    finally:
        kill_all([p])
def bench_legacy_openraft_3node(legacy_bin, root, token):
    bases = pick_port_blocks(3, 16, 32000)
    procs = []
    env_base = {k: v for k, v in os.environ.items() if k not in ("RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RUST_LOG")}
    try:
        for i, b in enumerate(bases):
            nd = Path(root) / f"legacy_n{i}"
            nd.mkdir(parents=True, exist_ok=True)
            cfg = nd / "conf.yaml"
            cfg.write_text(
                f'bind: "127.0.0.1:{b}"\nstore_path: "{nd}"\n'
                f'raft_bind_address: "127.0.0.1:{b+4}"\n'
                f'raft_http_bind_address: "127.0.0.1:{b+3}"\n'
                f'monitor_addr: "127.0.0.1:{b+2}"\n'
                f'raft_token: "{token}"\n'
            )
            env = dict(env_base)
            if i == 0:
                env["RAFT_BOOTSTRAP"] = "true"
            else:
                env["RAFT_JOIN_ADDR"] = f"127.0.0.1:{bases[0]+3}"
            err_f = open(nd / "stderr.log", "wb")
            procs.append(subprocess.Popen([legacy_bin, "-config", str(cfg)], env=env, stdout=subprocess.DEVNULL, stderr=err_f))
            wait_resp_ready(b, token, 45.0)
            if i == 0:
                dl = time.time() + 30.0
                while time.time() < dl:
                    try:
                        c = redis.Redis(host="127.0.0.1", port=b, password=token, socket_timeout=2.0)
                        st = c.execute_command("CLUSTER", "INFO")
                        c.close()
                        if st and b"leader" in str(st).encode().lower():
                            break
                    except Exception:
                        pass
                    time.sleep(0.2)
        c0 = redis.Redis(host="127.0.0.1", port=bases[0], password=token, socket_timeout=10.0)
        try:
            c0.execute_command("CLUSTER", "INIT")
        except Exception:
            pass
        c0.close()
        time.sleep(0.5)
        def find_writable_node(alive_idxs, key="{leg}:probe"):
            for idx in alive_idxs:
                try:
                    c = redis.Redis(host="127.0.0.1", port=bases[idx], password=token, socket_timeout=2.0)
                    c.set(key, "1")
                    c.close()
                    return idx
                except Exception:
                    pass
            return alive_idxs[0]
        leader_idx = find_writable_node([0, 1, 2], "{leg}:probe")
        w_st, r_st = bench_resp_rw(bases[leader_idx], token, "{leg}", 300, 1000)
        rss_list = [rss_mib(p.pid) for p in procs]
        rpo_idx = find_writable_node([0, 1, 2], "{rpo}:probe")
        cl = redis.Redis(host="127.0.0.1", port=bases[rpo_idx], password=token, socket_timeout=5.0)
        for i in range(100):
            cl.set(f"{{rpo}}:k{i:03d}", f"val_{i:03d}")
        cl.close()
        t_kill = time.perf_counter()
        os.kill(procs[rpo_idx].pid, signal.SIGKILL)
        procs[rpo_idx].wait(timeout=5)
        survivors = [i for i in range(3) if i != rpo_idx]
        new_leader = None
        dl = time.time() + 30.0
        while time.time() < dl:
            for idx in survivors:
                try:
                    c = redis.Redis(host="127.0.0.1", port=bases[idx], password=token, socket_timeout=1.5)
                    c.set("{rpo}:post_failover", "ok")
                    c.close()
                    new_leader = idx
                    break
                except Exception:
                    pass
            if new_leader is not None:
                break
            time.sleep(0.05)
        rto_ms = round((time.perf_counter() - t_kill) * 1000.0, 2)
        recovered = 0
        if new_leader is not None:
            cn = redis.Redis(host="127.0.0.1", port=bases[new_leader], password=token, socket_timeout=5.0)
            for i in range(100):
                if cn.get(f"{{rpo}}:k{i:03d}") == f"val_{i:03d}".encode():
                    recovered += 1
            cn.close()
        return {
            "write": w_st,
            "read": r_st,
            "per_node_rss_mib": rss_list,
            "total_rss_mib": round(sum(rss_list), 1),
            "sigkill_leader_failover": {
                "killed_node": rpo_idx,
                "new_leader": new_leader,
                "rto_ms": rto_ms,
                "pre_kill_keys": 100,
                "recovered_keys": recovered,
                "rpo_zero": recovered == 100,
            },
        }
    finally:
        kill_all(procs)
def boot_orkv_v5_procs(rdb_bin, root, tag, n_nodes, token, start_port, region_count=16):
    bases = pick_port_blocks(n_nodes, 16, start_port)
    peers = [f"{i+1}@127.0.0.1:{b+1}|127.0.0.1:{b}" for i, b in enumerate(bases)]
    peers_yaml = "\n".join(f'  - "{p}"' for p in peers)
    procs = [None] * n_nodes
    for idx in list(range(1, n_nodes)) + [0]:
        b = bases[idx]
        nid = idx + 1
        nd = Path(root) / f"{tag}_n{nid}"
        nd.mkdir(parents=True, exist_ok=True)
        cfg = nd / f"node{nid}.yaml"
        cfg.write_text(
            f'store_path: "{nd}"\n'
            f'bind: "127.0.0.1:{b}"\n'
            f'monitor_addr: "127.0.0.1:{b+2}"\n'
            f'raft_http_bind_address: "127.0.0.1:{b+3}"\n'
            f'raft_token: "{token}"\n'
            f'cluster_mode: "native_cluster"\n'
            f'keyspace_layout: "ordered_native"\n'
            f'orkv_node_id: {nid}\n'
            f'orkv_repl_bind: "127.0.0.1:{b+1}"\n'
            f'repl_mode: "semi_sync_quorum_mem"\n'
            f'read_preference: "leader"\n'
            f'orkv_leader_id: 1\n'
            f'orkv_lease_ms: 2000\n'
            f'orkv_region_count: {region_count}\n'
            f'orkv_repl_compression: "lz4"\n'
            f'orkv_flat_lease: true\n'
            f'orkv_transport_lanes: 2\n'
            f'region_peers:\n{peers_yaml}\n'
        )
        err_f = open(nd / "stderr.log", "wb")
        procs[idx] = subprocess.Popen(
            [rdb_bin, "-config", str(cfg)],
            env={**os.environ, "RDB_WORKER_THREADS": "2"},
            stdout=subprocess.DEVNULL, stderr=err_f,
        )
        wait_resp_ready(b, token, 30.0)
    return procs, bases, peers
def bench_orkv_v5_procs_and_chaos(rdb_bin, root, token, n_nodes, kill_count, start_port, run_rw=False):
    procs, bases, peers = boot_orkv_v5_procs(rdb_bin, root, f"v5_ha{n_nodes}", n_nodes, token, start_port, 16)
    try:
        res = {"nodes": n_nodes, "kill_count": kill_count}
        if run_rw:
            w_st, r_st = bench_resp_rw(bases[0], token, f"v5ha{n_nodes}", 300, 1000)
            res["write"] = w_st
            res["read"] = r_st
        rss_list = [rss_mib(p.pid) for p in procs]
        res["per_node_rss_mib"] = rss_list
        res["total_rss_mib"] = round(sum(rss_list), 1)
        c0 = redis.Redis(host="127.0.0.1", port=bases[0], password=token, socket_timeout=5.0)
        for i in range(100):
            c0.set(f"chaos_ha{n_nodes}:k{i:03d}", f"v_{i:03d}")
        c0.close()
        time.sleep(0.15)
        t_kill = time.perf_counter()
        killed_idxs = list(range(kill_count))
        for ki in killed_idxs:
            os.kill(procs[ki].pid, signal.SIGKILL)
        for ki in killed_idxs:
            procs[ki].wait(timeout=5)
        surv_idxs = list(range(kill_count, n_nodes))
        new_idx = surv_idxs[0]
        surv_peers_csv = ",".join(peers[i] for i in surv_idxs)
        hdrs = {"Authorization": f"Bearer {token}"}
        pr = requests.post(
            f"http://127.0.0.1:{bases[new_idx]+3}/admin/cluster/promote?term=2&conf_ver=2&peers={surv_peers_csv}",
            headers=hdrs, timeout=10,
        )
        assert pr.status_code == 200, f"promote failed: {pr.status_code} {pr.text}"
        cn = redis.Redis(host="127.0.0.1", port=bases[new_idx], password=token, socket_timeout=5.0)
        cn.set(f"chaos_ha{n_nodes}:post_failover", "alive")
        rto_ms = round((time.perf_counter() - t_kill) * 1000.0, 2)
        recovered = sum(
            1 for i in range(100) if cn.get(f"chaos_ha{n_nodes}:k{i:03d}") == f"v_{i:03d}".encode()
        )
        cn.close()
        assert recovered == 100, f"HA{n_nodes} RPO loss: {recovered}/100"
        res["sigkill_failover"] = {
            "killed_node_ids": [i + 1 for i in killed_idxs],
            "surviving_quorum": f"{len(surv_idxs)}/{n_nodes}",
            "promoted_node_id": new_idx + 1,
            "rto_ms": rto_ms,
            "pre_kill_keys": 100,
            "recovered_keys": recovered,
            "rpo_zero": recovered == 100,
        }
        return res
    finally:
        kill_all(procs)
def main():
    out_json = sys.argv[1] if len(sys.argv) > 1 else "/tmp/12-3-cluster-v5-ha357-wan-chaos.json"
    out_md = sys.argv[2] if len(sys.argv) > 2 else "/tmp/12-3-cluster-v5-report.md"
    rdb_bin = "/root/rdb/target/release/rdb"
    legacy_bin = "/tmp/rdb-legacy-raft-target/release/rdb"
    rs_bench = "/root/rdb/target/release/examples/deep_cluster_v5_cmp"
    token = "deep-cluster-v5-bench-token"
    root = tempfile.mkdtemp(prefix="rdb-deep-cluster-")
    try:
        print("[12-3] 1/5: Single-Node ORkv process baseline...", flush=True)
        single = bench_single_node_proc(rdb_bin, root, token)
        print("[12-3] 2/5: Legacy 3-Node openraft+Slot process baseline + SIGKILL...", flush=True)
        legacy3 = bench_legacy_openraft_3node(legacy_bin, root, token)
        print("[12-3] 3/5: ORkv V5 NativeCluster HA3 process baseline + Leader SIGKILL...", flush=True)
        v5_ha3 = bench_orkv_v5_procs_and_chaos(rdb_bin, root, token, 3, 1, 33000, run_rw=True)
        print("[12-3] 4/5: ORkv V5 HA5 & HA7 real Dual-Node SIGKILL chaos (RPO=0)...", flush=True)
        v5_ha5 = bench_orkv_v5_procs_and_chaos(rdb_bin, root, token, 5, 2, 34000, run_rw=False)
        v5_ha7 = bench_orkv_v5_procs_and_chaos(rdb_bin, root, token, 7, 2, 35500, run_rw=False)
        print("[12-3] 5/5: Rust V5 scale/Multi-Region/LZ4/WAN RTT/online ops + EpochFence...", flush=True)
        rs_json = os.path.join(root, "rust_v5.json")
        subprocess.run([rs_bench, rs_json], check=True)
        rs_data = json.load(open(rs_json))
        report = {
            "meta": {
                "host": socket.gethostname(),
                "durability_note": "Single-Node uses ORkv GroupCommitSync; HA3/HA5/HA7 NativeCluster uses SemiSyncQuorumMem + LZ4 + FlatLeaseTable; Legacy uses openraft Raft log quorum + 16384 Slot",
                "wan_injection": "userspace bidirectional TCP delay proxy (0 host tc mutation)",
            },
            "arch_generation_processes": {
                "single_node_orkv": single,
                "legacy_openraft_slot_ha3": legacy3,
                "orkv_v5_native_ha3": v5_ha3,
            },
            "real_process_dual_sigkill_chaos": {
                "ha3_single_sigkill": v5_ha3["sigkill_failover"],
                "ha5_dual_sigkill": v5_ha5["sigkill_failover"],
                "ha7_dual_sigkill": v5_ha7["sigkill_failover"],
                "ha5_total_rss_mib": v5_ha5["total_rss_mib"],
                "ha7_total_rss_mib": v5_ha7["total_rss_mib"],
            },
            "orkv_v5_deep_matrix": rs_data,
        }
        Path(out_json).write_text(json.dumps(report, indent=2))
        Path(out_md).write_text(render_cluster_report(report))
        print(f"WROTE {out_json} and {out_md}", flush=True)
    finally:
        shutil.rmtree(root, ignore_errors=True)
if __name__ == "__main__":
    main()
