#!/usr/bin/env python3
"""Pure-functional performance & concurrency admission gate for rdb + ORkv (06-3).

Runs in isolated /tmp directories (auto-cleaned on exit):
  1. Embedded comparison: rdb::embedded (ORkv LocalBypass) vs turso-mvcc / turso-wal
     across point, write, mixed (80R/20W), tx, range, json-each + native hybrid/log.
  2. Standalone rdb + ORkv (--disable-legacy-raft --storage-backend orkv):
     RESP, MySQL, and Kafka throughput + RSS.
  3. 3-node HA OrkvNativeCluster kernel decay gate:
     LeaseRead (< 5% decay vs LocalBypass) & SemiSyncQuorumMem (< 15% decay vs LocalBypass)
     plus SyncQuorumDisk reference.

Zero `class` declarations; zero hardcoded secrets.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


STAGE0_BASELINE_AB97C16: Dict[str, Any] = {
    "commit": "ab97c16",
    "note": "Stage-0 baseline (RocksDB + Redis Slot + 16 clients)",
    "mysql_point_qps": 14114.0,
    "mysql_write_qps": 491.0,
    "mysql_mixed_qps": 3918.0,
    "turso_mvcc_point_qps_ref": 305109.4,
    "turso_mvcc_write_qps_ref": 537.7,
}


def parse_bench_output(raw: str) -> Dict[str, Any]:
    res: Dict[str, Any] = {}
    m_ops = re.search(r"ops=(\d+)\s+errors=(\d+)\s+wall=([\d.]+)", raw)
    if m_ops:
        res["ops"] = int(m_ops.group(1))
        res["errors"] = int(m_ops.group(2))
        res["wall_s"] = float(m_ops.group(3))
    m_qps = re.search(r"ops/s=([\d.]+)", raw)
    if m_qps:
        res["ops_per_sec"] = float(m_qps.group(1))
    m_rtt = re.search(
        r"rtt_ms\s+avg=([\d.]+)\s+p50=([\d.]+)\s+p99=([\d.]+)\s+max=([\d.]+)", raw
    )
    if m_rtt:
        res["avg_ms"] = float(m_rtt.group(1))
        res["p50_ms"] = float(m_rtt.group(2))
        res["p99_ms"] = float(m_rtt.group(3))
        res["max_ms"] = float(m_rtt.group(4))
    m_err = re.search(r"first_error=(.+)", raw)
    if m_err:
        res["first_error"] = m_err.group(1).strip()
    return res


def wait_port(host: str, port: int, timeout_s: float = 15.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return True
        except OSError:
            time.sleep(0.1)
    return False


def pick_free_block(host: str, stride: int = 16) -> int:
    for base in range(29000, 58000, stride):
        socks = []
        ok = True
        for off in range(stride):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.bind((host, base + off))
                socks.append(s)
            except OSError:
                ok = False
                break
        for s in socks:
            s.close()
        if ok:
            return base
    raise RuntimeError(f"no free {stride}-port block on {host}")


def read_rss_kib(pid: int) -> int:
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except OSError:
        pass
    return 0


def run_case(bench_bin: Path, name: str, args: List[str]) -> Dict[str, Any]:
    proc = subprocess.run([str(bench_bin), *args], capture_output=True, text=True, check=False)
    combined = proc.stdout + "\n" + proc.stderr
    parsed = parse_bench_output(combined)
    parsed["name"] = name
    parsed["exit_code"] = proc.returncode
    if proc.returncode != 0 and "first_error" not in parsed:
        parsed["first_error"] = combined.strip().splitlines()[-1] if combined.strip() else "failed"
    return parsed


def run_embedded_suite(
    bench_bin: Path, tmp_dir: Path, clients: int, duration: int, rows: int, skip_turso: bool
) -> Dict[str, Dict[str, Any]]:
    out: Dict[str, Dict[str, Any]] = {}
    sql_ops = ["point", "write", "mixed", "tx", "range", "json-each"]
    for op in sql_ops:
        path = tmp_dir / f"emb_rdb_{op}"
        out[f"rdb_embedded_{op}"] = run_case(
            bench_bin,
            f"rdb_embedded_{op}",
            [
                "--workload", "rdb-embedded", "--turso-op", op, "--turso-path", str(path),
                "--clients", str(clients), "--rows", str(rows), "--duration", str(duration),
                "--write-ratio", "20",
            ],
        )
        if not skip_turso:
            for eng in ("turso-mvcc", "turso-wal"):
                tpath = tmp_dir / f"{eng}_{op}.db"
                key = f"{eng.replace('-', '_')}_{op}"
                out[key] = run_case(
                    bench_bin,
                    key,
                    [
                        "--workload", eng, "--turso-op", op, "--turso-path", str(tpath),
                        "--clients", str(clients), "--rows", str(rows), "--duration", str(duration),
                        "--write-ratio", "20",
                    ],
                )
                for p in tmp_dir.glob(f"{tpath.name}*"):
                    p.unlink(missing_ok=True)
    for mm_op in ("hybrid", "log"):
        mpath = tmp_dir / f"emb_mm_{mm_op}"
        out[f"orkv_native_{mm_op}"] = run_case(
            bench_bin,
            f"orkv_native_{mm_op}",
            [
                "--workload", "rdb-embedded", "--turso-op", mm_op, "--turso-path", str(mpath),
                "--clients", str(clients), "--rows", str(rows), "--duration", str(duration),
            ],
        )
    return out


def run_ha_decay_suite(
    bench_bin: Path, tmp_dir: Path, clients: int, duration: int, rows: int
) -> Dict[str, Any]:
    results: Dict[str, Dict[str, Any]] = {}
    for op in ("local-read", "lease-read", "local-write", "semi-sync-write", "sync-disk-write"):
        hpath = tmp_dir / f"ha_{op}"
        results[op] = run_case(
            bench_bin,
            f"ha_{op}",
            [
                "--workload", "rdb-ha", "--turso-op", op, "--turso-path", str(hpath),
                "--clients", str(clients), "--rows", str(rows), "--duration", str(duration),
            ],
        )
    lr = results["local-read"].get("ops_per_sec", 0.0)
    hr = results["lease-read"].get("ops_per_sec", 0.0)
    lw = results["local-write"].get("ops_per_sec", 0.0)
    sw = results["semi-sync-write"].get("ops_per_sec", 0.0)
    read_decay = ((lr - hr) / lr * 100.0) if lr > 0 else 100.0
    write_decay = ((lw - sw) / lw * 100.0) if lw > 0 else 100.0
    return {
        "cases": results,
        "ha_lease_read_decay_pct": round(read_decay, 2),
        "ha_semi_sync_write_decay_pct": round(write_decay, 2),
    }


def run_standalone_suite(
    rdb_bin: Path, bench_bin: Path, tmp_dir: Path, host: str, port: int,
    clients: int, duration: int, rows: int, extra_args: List[str],
) -> Tuple[List[Dict[str, Any]], int]:
    token = secrets.token_hex(16)
    log_path = tmp_dir / "rdb_standalone.log"
    proc: Optional[subprocess.Popen[str]] = None
    rss_kib = 0
    try:
        cmd = [
            str(rdb_bin), "standalone", "--host", host, "--port", str(port),
            "--dir", str(tmp_dir / "standalone_data"), "--token", token,
            "--storage-backend", "orkv", "--disable-legacy-raft", *extra_args,
        ]
        with log_path.open("w", encoding="utf-8") as log_fh:
            proc = subprocess.Popen(cmd, stdout=log_fh, stderr=subprocess.STDOUT, text=True)
            if not wait_port(host, port + 5, 15.0):
                raise RuntimeError("rdb standalone MySQL port did not become ready")
            time.sleep(0.5)
            resp_addr, mysql_addr, kafka_addr = f"{host}:{port}", f"{host}:{port + 5}", f"{host}:{port + 7}"
            suite = [
                ("resp_get", ["--addr", resp_addr, "--token", token, "--workload", "get", "--clients", str(clients), "--duration", str(duration)]),
                ("resp_set", ["--addr", resp_addr, "--token", token, "--workload", "set", "--clients", str(clients), "--duration", str(duration)]),
                ("mysql_point", ["--addr", mysql_addr, "--mysql-pass", token, "--workload", "mysql-point", "--clients", str(clients), "--rows", str(rows), "--duration", str(duration)]),
                ("mysql_write", ["--addr", mysql_addr, "--mysql-pass", token, "--workload", "mysql-write", "--clients", str(clients), "--rows", str(rows), "--duration", str(duration)]),
                ("mysql_mixed", ["--addr", mysql_addr, "--mysql-pass", token, "--workload", "mysql-mixed", "--write-ratio", "20", "--clients", str(clients), "--rows", str(rows), "--duration", str(duration)]),
                ("mysql_tx", ["--addr", mysql_addr, "--mysql-pass", token, "--workload", "mysql-tx-contention", "--clients", str(clients), "--rows", str(rows), "--duration", str(duration)]),
                ("mysql_range", ["--addr", mysql_addr, "--mysql-pass", token, "--workload", "mysql-range", "--clients", str(clients), "--rows", str(rows), "--duration", str(duration)]),
                ("kafka_prod", ["--addr", resp_addr, "--token", token, "--host", kafka_addr, "--workload", "kafka-prod", "--clients", str(min(clients, 8)), "--duration", str(duration)]),
                ("kafka_fetch", ["--addr", resp_addr, "--token", token, "--host", kafka_addr, "--workload", "kafka-fetch", "--clients", str(min(clients, 8)), "--duration", str(duration)]),
            ]
            results = [run_case(bench_bin, name, args) for name, args in suite]
            rss_kib = read_rss_kib(proc.pid)
        return results, rss_kib
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()


def evaluate_gates(
    standalone: List[Dict[str, Any]],
    embedded: Dict[str, Dict[str, Any]],
    ha: Dict[str, Any],
    min_qps: Dict[str, float],
    skip_turso: bool,
) -> List[str]:
    failures: List[str] = []
    all_cases = [*standalone, *embedded.values(), *ha["cases"].values()]
    for r in all_cases:
        name = r["name"]
        if r.get("exit_code", 1) != 0 or r.get("errors", 0) != 0:
            failures.append(f"{name}: exit={r.get('exit_code')} errors={r.get('errors')} err={r.get('first_error', '')}")
        floor = min_qps.get(name)
        qps = r.get("ops_per_sec", 0.0)
        if floor is not None and qps < floor:
            failures.append(f"{name}: ops/s={qps:.1f} below floor {floor:.1f}")
    if not skip_turso:
        for op in ("point", "write", "mixed", "tx", "range", "json-each"):
            rq = embedded.get(f"rdb_embedded_{op}", {}).get("ops_per_sec", 0.0)
            tq = embedded.get(f"turso_mvcc_{op}", {}).get("ops_per_sec", 0.0)
            if rq < tq:
                failures.append(f"embedded_{op}: rdb({rq:.1f}) < turso-mvcc({tq:.1f})")
    if ha["ha_lease_read_decay_pct"] >= 5.0:
        failures.append(f"ha_lease_read_decay={ha['ha_lease_read_decay_pct']}% >= 5.0%")
    if ha["ha_semi_sync_write_decay_pct"] >= 15.0:
        failures.append(f"ha_semi_sync_write_decay={ha['ha_semi_sync_write_decay_pct']}% >= 15.0%")
    return failures


OPT10_THRESHOLDS: Dict[str, Any] = {
    "count_212k_max_ms": 200.0,
    "wide_scan_mem_drop_min_pct": 60.0,
    "mget_500pk_min_speedup_x": 5.0,
    "join_like_150k_min_speedup_x": 3.0,
    "ast_cache_parse_drop_min_pct": 85.0,
    "write_8way_normal_min_tps": 500.0,
    "hrana_pipeline_min_speedup_x": 3.0,
    "hrana_p95_drop_min_pct": 50.0,
    "migrate_244mb_max_s": 30.0,
    "verify_244mb_max_s": 3.0,
    "amqp_8q_min_speedup_x": 2.5,
}


def evaluate_opt10_gates(metrics: Dict[str, Any]) -> List[str]:
    failures: List[str] = []
    checks = [
        ("count_212k_ms", "<=", OPT10_THRESHOLDS["count_212k_max_ms"]),
        ("wide_scan_mem_drop_pct", ">=", OPT10_THRESHOLDS["wide_scan_mem_drop_min_pct"]),
        ("mget_500pk_speedup_x", ">=", OPT10_THRESHOLDS["mget_500pk_min_speedup_x"]),
        ("join_like_150k_speedup_x", ">=", OPT10_THRESHOLDS["join_like_150k_min_speedup_x"]),
        ("ast_cache_parse_drop_pct", ">=", OPT10_THRESHOLDS["ast_cache_parse_drop_min_pct"]),
        ("write_8way_normal_tps", ">=", OPT10_THRESHOLDS["write_8way_normal_min_tps"]),
        ("hrana_pipeline_speedup_x", ">=", OPT10_THRESHOLDS["hrana_pipeline_min_speedup_x"]),
        ("hrana_p95_drop_pct", ">=", OPT10_THRESHOLDS["hrana_p95_drop_min_pct"]),
        ("migrate_244mb_s", "<=", OPT10_THRESHOLDS["migrate_244mb_max_s"]),
        ("verify_244mb_s", "<=", OPT10_THRESHOLDS["verify_244mb_max_s"]),
        ("amqp_8q_speedup_x", ">=", OPT10_THRESHOLDS["amqp_8q_min_speedup_x"]),
    ]
    for key, op, limit in checks:
        if key not in metrics:
            continue
        val = float(metrics[key])
        if (op == "<=" and val > limit) or (op == ">=" and val < limit):
            failures.append(f"opt10.{key}={val} failed gate {op} {limit}")
    return failures



V5_STORAGE_THRESHOLDS: Dict[str, Any] = {
    "lz4_wire_savings_min_pct": 30.0,
    "epoch_fence_reject_min_pct": 100.0,
    "ha5_dual_kill_rpo_zero": 1.0,
    "ha7_dual_kill_rpo_zero": 1.0,
    "orkv_sa_after_gc_max": 2.5,
    "orkv_gc_reclaim_min_pct": 15.0,
    "orkv_cold_restart_2gb_max_ms": 5000.0,
}


def evaluate_v5_storage_gates(metrics: Dict[str, Any]) -> List[str]:
    failures: List[str] = []
    checks = [
        ("lz4_wire_savings_pct", ">=", V5_STORAGE_THRESHOLDS["lz4_wire_savings_min_pct"]),
        ("epoch_fence_reject_pct", ">=", V5_STORAGE_THRESHOLDS["epoch_fence_reject_min_pct"]),
        ("ha5_dual_kill_rpo_zero", ">=", V5_STORAGE_THRESHOLDS["ha5_dual_kill_rpo_zero"]),
        ("ha7_dual_kill_rpo_zero", ">=", V5_STORAGE_THRESHOLDS["ha7_dual_kill_rpo_zero"]),
        ("orkv_sa_after_gc", "<=", V5_STORAGE_THRESHOLDS["orkv_sa_after_gc_max"]),
        ("orkv_gc_reclaim_pct", ">=", V5_STORAGE_THRESHOLDS["orkv_gc_reclaim_min_pct"]),
        ("orkv_cold_restart_2gb_ms", "<=", V5_STORAGE_THRESHOLDS["orkv_cold_restart_2gb_max_ms"]),
    ]
    for key, op, limit in checks:
        if key not in metrics:
            continue
        val = float(metrics[key])
        if (op == "<=" and val > limit) or (op == ">=" and val < limit):
            failures.append(f"v5_storage.{key}={val} failed gate {op} {limit}")
    return failures


GAP13_THRESHOLDS: Dict[str, Any] = {
    "sql_full_64c_min_tps": 3000.0,
    "sql_complex_3way_join_max_ms": 3.5,
    "cg_repos_list_max_ms": 12.0,
    "cg_batch_200_min_rows_per_s": 135000.0,
    "cg_symbols_search_max_ms": 0.5,
    "resp_pipe16_set_min_ops_per_s": 7500.0,
    "resp_pipe64_set_min_ops_per_s": 15000.0,
    "resp_pubsub_min_ops_per_s": 3000.0,
    "s3_multipart_ok": 1.0,
    "es_bulk_5k_min_docs_per_s": 1500.0,
    "es_bm25_p50_max_ms": 15.0,
    "es_knn_p50_max_ms": 15.0,
    "es_hybrid_p50_max_ms": 15.0,
}


def evaluate_gap13_gates(metrics: Dict[str, Any]) -> List[str]:
    data = metrics.get("gap13_metrics", metrics)
    failures: List[str] = []
    checks = [
        ("sql_full_64c_tps", ">=", GAP13_THRESHOLDS["sql_full_64c_min_tps"]),
        ("sql_complex_3way_join_p50_ms", "<=", GAP13_THRESHOLDS["sql_complex_3way_join_max_ms"]),
        ("cg_repos_list_p50_ms", "<=", GAP13_THRESHOLDS["cg_repos_list_max_ms"]),
        ("cg_batch_200_rows_per_s", ">=", GAP13_THRESHOLDS["cg_batch_200_min_rows_per_s"]),
        ("cg_symbols_search_p50_ms", "<=", GAP13_THRESHOLDS["cg_symbols_search_max_ms"]),
        ("resp_pipe16_set_ops_per_s", ">=", GAP13_THRESHOLDS["resp_pipe16_set_min_ops_per_s"]),
        ("resp_pipe64_set_ops_per_s", ">=", GAP13_THRESHOLDS["resp_pipe64_set_min_ops_per_s"]),
        ("resp_pubsub_ops_per_s", ">=", GAP13_THRESHOLDS["resp_pubsub_min_ops_per_s"]),
        ("s3_multipart_ok", ">=", GAP13_THRESHOLDS["s3_multipart_ok"]),
        ("es_bulk_5k_docs_per_s", ">=", GAP13_THRESHOLDS["es_bulk_5k_min_docs_per_s"]),
        ("es_bm25_p50_ms", "<=", GAP13_THRESHOLDS["es_bm25_p50_max_ms"]),
        ("es_knn_p50_ms", "<=", GAP13_THRESHOLDS["es_knn_p50_max_ms"]),
        ("es_hybrid_p50_ms", "<=", GAP13_THRESHOLDS["es_hybrid_p50_max_ms"]),
    ]
    for key, op, limit in checks:
        if key not in data:
            failures.append(f"gap13.{key} missing from metrics JSON")
            continue
        val = float(data[key])
        if (op == "<=" and val > limit) or (op == ">=" and val < limit):
            failures.append(f"gap13.{key}={val} failed gate {op} {limit}")
    return failures


ROUND2_20X_THRESHOLDS: Dict[str, float] = {
    "sql_full_64c_tps": 12000.0,
    "cg_batch_200_rows_per_s": 260000.0,
    "cg_cascade_delete_ms": 20.0,
    "resp_set_c64_ops_per_s": 25000.0,
    "resp_pipe64_get_ops_per_s": 350000.0,
    "s3_put_16k_md5_ops_per_s": 1800.0,
    "s3_get_16k_ops_per_s": 5000.0,
    "s3_head_ops_per_s": 8000.0,
    "es_aggs_hl_p50_ms": 0.8,
    "es_mixed_speedup_x": 10.0,
    "kafka_prod_p50_ms": 4.0,
    "kafka_prod_ops_per_s": 100000.0,
    "kafka_fetch_p50_ms": 25.0,
    "kafka_fetch_ops_per_s": 400000.0,
    "proxy_uds_cabi_qps": 60000.0,
    "mysql_point_qps": 200000.0,
    "mysql_write_qps": 10000.0,
}


def evaluate_round2_20x_gates(data: Dict[str, Any]) -> List[str]:
    failures: List[str] = []
    checks = [
        ("sql_full_64c_tps", ">="), ("cg_batch_200_rows_per_s", ">="),
        ("cg_cascade_delete_ms", "<="), ("resp_set_c64_ops_per_s", ">="),
        ("resp_pipe64_get_ops_per_s", ">="), ("s3_put_16k_md5_ops_per_s", ">="),
        ("s3_get_16k_ops_per_s", ">="), ("s3_head_ops_per_s", ">="),
        ("es_aggs_hl_p50_ms", "<="), ("es_mixed_speedup_x", ">="),
        ("kafka_prod_p50_ms", "<="), ("kafka_prod_ops_per_s", ">="),
        ("kafka_fetch_p50_ms", "<="), ("kafka_fetch_ops_per_s", ">="),
        ("proxy_uds_cabi_qps", ">="), ("mysql_point_qps", ">="),
        ("mysql_write_qps", ">="),
    ]
    for key, op in checks:
        if key not in data:
            failures.append(f"round2.{key} missing from metrics JSON")
            continue
        val, limit = float(data[key]), ROUND2_20X_THRESHOLDS[key]
        if (op == "<=" and val > limit) or (op == ">=" and val < limit):
            failures.append(f"round2.{key}={val} failed gate {op} {limit}")
    return failures



ROUND3_20X_THRESHOLDS: Dict[str, float] = {
    "s3_put_16k_md5_c64_ops_per_s": 18000.0,
    "s3_get_16k_c32_ops_per_s": 70000.0,
    "s3_head_16k_c32_ops_per_s": 95000.0,
    "resp_pipe64_set_c16_ops_per_s": 300000.0,
    "resp_pipe64_get_c8_ops_per_s": 2500000.0,
    "resp_set_c256_ops_per_s": 70000.0,
    "amqp_persistent_confirm_ack_speedup_x": 15.0,
    "kafka_prod_c16_ops_per_s": 600000.0,
    "kafka_fetch_c8_ops_per_s": 4500000.0,
    "kafka_fetch_c8_p50_ms": 9.0,
    "es_bulk_4w_docs_per_s": 40000.0,
    "es_post_bulk_aggs_hl_p50_ms": 0.35,
    "es_simd_vsim_cos_speedup_x": 6.0,
    "es_bm25_wand_http_speedup_x": 3.0,
    "sql_full_64c_disjoint_qps": 25000.0,
    "mysql_write_c32_qps": 18000.0,
    "sql_tpcc_full_64c_tps": 15000.0,
    "opencoder_16c_full_tps": 10000.0,
    "xianmeng_64c_tps": 42000.0,
    "cg_batch_200_rows_per_s": 300000.0,
    "cg_cascade_delete_ms": 15.0,
    "proxy_uds_single_step_p50_ms": 0.016,
    "proxy_uds_cabi_qps": 550000.0,
}


def evaluate_round3_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round3_metrics", data)
    failures: List[str] = []
    checks = [
        ("s3_put_16k_md5_c64_ops_per_s", ">="), ("s3_get_16k_c32_ops_per_s", ">="),
        ("s3_head_16k_c32_ops_per_s", ">="), ("resp_pipe64_set_c16_ops_per_s", ">="),
        ("resp_pipe64_get_c8_ops_per_s", ">="), ("resp_set_c256_ops_per_s", ">="),
        ("amqp_persistent_confirm_ack_speedup_x", ">="), ("kafka_prod_c16_ops_per_s", ">="),
        ("kafka_fetch_c8_ops_per_s", ">="), ("kafka_fetch_c8_p50_ms", "<="),
        ("es_bulk_4w_docs_per_s", ">="), ("es_post_bulk_aggs_hl_p50_ms", "<="),
        ("es_simd_vsim_cos_speedup_x", ">="), ("es_bm25_wand_http_speedup_x", ">="),
        ("sql_full_64c_disjoint_qps", ">="), ("mysql_write_c32_qps", ">="),
        ("sql_tpcc_full_64c_tps", ">="), ("opencoder_16c_full_tps", ">="),
        ("xianmeng_64c_tps", ">="), ("cg_batch_200_rows_per_s", ">="),
        ("cg_cascade_delete_ms", "<="), ("proxy_uds_single_step_p50_ms", "<="),
        ("proxy_uds_cabi_qps", ">="),
    ]
    for key, op in checks:
        if key not in metrics:
            failures.append(f"round3.{key} missing from metrics JSON")
            continue
        val, limit = float(metrics[key]), ROUND3_20X_THRESHOLDS[key]
        if (op == "<=" and val > limit) or (op == ">=" and val < limit):
            failures.append(f"round3.{key}={val} failed gate {op} {limit}")
    return failures


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="rdb + ORkv standalone/embedded/HA perf gate")
    p.add_argument("--rdb-bin", default="target/release/rdb")
    p.add_argument("--bench-bin", default="target/release/rdb-bench")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=0, help="0 = auto ephemeral 16-port block")
    p.add_argument("--clients", type=int, default=16)
    p.add_argument("--duration", type=int, default=3)
    p.add_argument("--rows", type=int, default=5000)
    p.add_argument("--extra-rdb-arg", action="append", default=[])
    p.add_argument("--min-qps", action="append", default=[])
    p.add_argument("--skip-turso", action="store_true")
    p.add_argument("--opt10-json", default="", help="Optional Initiative-10 metrics JSON to gate")
    p.add_argument("--v5-storage-json", default="", help="Optional V5 cluster & physical storage metrics JSON to gate")
    p.add_argument("--gap13-json", default="", help="Optional Initiative-13 gap-closure metrics JSON to gate")
    p.add_argument("--round2-json", default="", help="Optional Initiative-15 Round-2 20x metrics JSON to gate")
    p.add_argument("--round3-json", default="", help="Optional Initiative-17 Round-3 20x metrics JSON to gate")
    p.add_argument("--out", default="", help="Optional JSON output path")
    return p.parse_args()


def parse_thresholds(specs: List[str]) -> Dict[str, float]:
    out: Dict[str, float] = {}
    for s in specs:
        k, v = s.split("=", 1)
        out[k.strip()] = float(v.strip())
    return out


def main() -> int:
    args = parse_args()
    min_qps = parse_thresholds(args.min_qps)
    rdb_bin = Path(args.rdb_bin).resolve()
    bench_bin = Path(args.bench_bin).resolve()
    if not rdb_bin.is_file() or not bench_bin.is_file():
        print(f"Missing binaries: rdb={rdb_bin} bench={bench_bin}", file=sys.stderr)
        return 2
    port = args.port if args.port > 0 else pick_free_block(args.host, 16)
    tmp_dir = Path(tempfile.mkdtemp(prefix="rdb-perf-gate-"))
    try:
        embedded = run_embedded_suite(
            bench_bin, tmp_dir, args.clients, args.duration, args.rows, args.skip_turso
        )
        ha = run_ha_decay_suite(bench_bin, tmp_dir, args.clients, args.duration, args.rows)
        standalone, rss_kib = run_standalone_suite(
            rdb_bin, bench_bin, tmp_dir, args.host, port,
            args.clients, args.duration, args.rows, args.extra_rdb_arg,
        )
        failures = evaluate_gates(standalone, embedded, ha, min_qps, args.skip_turso)
        if args.opt10_json:
            opt10_metrics = json.loads(Path(args.opt10_json).read_text(encoding="utf-8"))
            failures.extend(evaluate_opt10_gates(opt10_metrics))
        if args.v5_storage_json:
            v5_metrics = json.loads(Path(args.v5_storage_json).read_text(encoding="utf-8"))
            failures.extend(evaluate_v5_storage_gates(v5_metrics))
        if args.gap13_json:
            gap13_metrics = json.loads(Path(args.gap13_json).read_text(encoding="utf-8"))
            failures.extend(evaluate_gap13_gates(gap13_metrics))
        if args.round2_json:
            r2_metrics = json.loads(Path(args.round2_json).read_text(encoding="utf-8"))
            failures.extend(evaluate_round2_20x_gates(r2_metrics))
        if args.round3_json:
            r3_metrics = json.loads(Path(args.round3_json).read_text(encoding="utf-8"))
            failures.extend(evaluate_round3_20x_gates(r3_metrics))
        report = {
            "ok": not failures,
            "clients": args.clients,
            "duration_s": args.duration,
            "rows": args.rows,
            "stage0_baseline": STAGE0_BASELINE_AB97C16,
            "standalone_rss_kib": rss_kib,
            "standalone": standalone,
            "embedded": embedded,
            "ha_3node": ha,
            "failures": failures,
        }
        rendered = json.dumps(report, ensure_ascii=False, indent=2)
        if args.out:
            Path(args.out).write_text(rendered + "\n", encoding="utf-8")
        print(rendered)
        return 0 if not failures else 1
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
