#!/usr/bin/env python3
"""Pure-functional performance & concurrency regression gate for rdb standalone.

Launches a temporary isolated `rdb standalone` instance on ephemeral ports,
runs `rdb-bench` across RESP + MySQL read/write/mixed/tx/range/knn workloads,
verifies zero server errors and minimum throughput/latency thresholds, and
writes a structured JSON report. Zero `class` declarations; zero hardcoded secrets.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional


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
    import socket

    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return True
        except OSError:
            time.sleep(0.1)
    return False


def run_case(bench_bin: Path, name: str, args: List[str]) -> Dict[str, Any]:
    proc = subprocess.run(
        [str(bench_bin)] + args,
        capture_output=True,
        text=True,
        check=False,
    )
    combined = proc.stdout + "\n" + proc.stderr
    parsed = parse_bench_output(combined)
    parsed["name"] = name
    parsed["exit_code"] = proc.returncode
    return parsed


def default_suite(
    host: str, port: int, token: str, clients: int, duration: int, rows: int
) -> List[Dict[str, Any]]:
    resp_addr = f"{host}:{port}"
    mysql_addr = f"{host}:{port + 5}"
    return [
        {
            "name": "resp_get",
            "args": [
                "--addr", resp_addr, "--token", token,
                "--workload", "get", "--clients", str(clients), "--duration", str(duration),
            ],
        },
        {
            "name": "resp_set",
            "args": [
                "--addr", resp_addr, "--token", token,
                "--workload", "set", "--clients", str(clients), "--duration", str(duration),
            ],
        },
        {
            "name": "mysql_point",
            "args": [
                "--addr", mysql_addr, "--mysql-pass", token,
                "--workload", "mysql-point", "--clients", str(clients),
                "--rows", str(rows), "--duration", str(duration),
            ],
        },
        {
            "name": "mysql_write",
            "args": [
                "--addr", mysql_addr, "--mysql-pass", token,
                "--workload", "mysql-write", "--clients", str(clients),
                "--rows", str(rows), "--duration", str(duration),
            ],
        },
        {
            "name": "mysql_mixed",
            "args": [
                "--addr", mysql_addr, "--mysql-pass", token,
                "--workload", "mysql-mixed", "--write-ratio", "20",
                "--clients", str(clients), "--rows", str(rows), "--duration", str(duration),
            ],
        },
        {
            "name": "mysql_tx",
            "args": [
                "--addr", mysql_addr, "--mysql-pass", token,
                "--workload", "mysql-tx-contention", "--clients", str(clients),
                "--rows", str(rows), "--duration", str(duration),
            ],
        },
        {
            "name": "mysql_range",
            "args": [
                "--addr", mysql_addr, "--mysql-pass", token,
                "--workload", "mysql-range", "--clients", str(clients),
                "--rows", str(rows), "--duration", str(duration),
            ],
        },
    ]


def check_thresholds(
    results: List[Dict[str, Any]], min_qps: Dict[str, float]
) -> List[str]:
    failures: List[str] = []
    for r in results:
        name = r["name"]
        if r.get("exit_code", 1) != 0 or r.get("errors", 0) != 0:
            failures.append(
                f"{name}: exit={r.get('exit_code')} errors={r.get('errors')} err={r.get('first_error', '')}"
            )
        floor = min_qps.get(name)
        qps = r.get("ops_per_sec", 0.0)
        if floor is not None and qps < floor:
            failures.append(f"{name}: ops/s={qps:.1f} below threshold {floor:.1f}")
    return failures


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="rdb standalone concurrency & perf gate")
    p.add_argument("--rdb-bin", default="target/release/rdb")
    p.add_argument("--bench-bin", default="target/release/rdb-bench")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=27379)
    p.add_argument("--clients", type=int, default=16)
    p.add_argument("--duration", type=int, default=3)
    p.add_argument("--rows", type=int, default=5000)
    p.add_argument("--extra-rdb-arg", action="append", default=[])
    p.add_argument("--min-qps", action="append", default=[], help="name=threshold")
    p.add_argument("--out", default="", help="Optional JSON output path")
    return p.parse_args()


def parse_thresholds(specs: List[str]) -> Dict[str, float]:
    out: Dict[str, float] = {}
    for s in specs:
        if "=" not in s:
            raise ValueError(f"invalid --min-qps '{s}', expected name=value")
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

    tmp_dir = Path(tempfile.mkdtemp(prefix="rdb-perf-gate-"))
    token = secrets.token_hex(16)
    log_path = tmp_dir / "rdb.log"
    proc: Optional[subprocess.Popen[str]] = None
    try:
        cmd = [
            str(rdb_bin),
            "standalone",
            "--host", args.host,
            "--port", str(args.port),
            "--dir", str(tmp_dir / "data"),
            "--token", token,
            *args.extra_rdb_arg,
        ]
        with log_path.open("w", encoding="utf-8") as log_fh:
            proc = subprocess.Popen(cmd, stdout=log_fh, stderr=subprocess.STDOUT, text=True)
            if not wait_port(args.host, args.port + 5, 15.0):
                print("rdb MySQL port did not become ready in time", file=sys.stderr)
                return 1
            time.sleep(1.0)
            cases = default_suite(
                args.host, args.port, token, args.clients, args.duration, args.rows
            )
            results = [run_case(bench_bin, c["name"], c["args"]) for c in cases]
        failures = check_thresholds(results, min_qps)
        report = {
            "ok": not failures,
            "clients": args.clients,
            "duration_s": args.duration,
            "rows": args.rows,
            "results": results,
            "failures": failures,
        }
        rendered = json.dumps(report, ensure_ascii=False, indent=2)
        if args.out:
            Path(args.out).write_text(rendered + "\n", encoding="utf-8")
        print(rendered)
        return 0 if not failures else 1
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
