#!/usr/bin/env python3
"""Pure-functional Round-9 full-stack E2E coverage, 0-unwrap ratchet & quad-perf auditor (34-4)."""

from __future__ import annotations

import argparse
import ast
import json
import re
import subprocess
from pathlib import Path
from typing import Any, Dict, List, Tuple

from perf_gate_thresholds import (
    evaluate_round6_20x_gates,
    evaluate_round7_20x_gates,
    evaluate_round8_20x_gates,
)
from perf_gate_thresholds_r9 import evaluate_round9_20x_gates
from rust_unwrap_scan import audit_prod_unwraps, is_prod_rust_file

MIN_SURFACE_TESTS, MIN_CHAOS_FILES, MAX_PROD_LINES = 16, 5, 580
TEST_ATTR_RE = re.compile(r"#\[(?:tokio::)?test(?:\([^\]]*\))?\]")
CHAOS_RE = re.compile(r"SIGKILL|SIGTERM|kill_node|kill_now|respawn|restart|failover|bitflip|flip_shard|torn|disconnect|EpochFence", re.IGNORECASE)
RESULT_RE = re.compile(r"test result:\s+(\w+)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;")
FORBIDDEN_RE = re.compile(r"\b(turso|libsql|faiss|hnswlib|rocksdb|openraft)\b", re.IGNORECASE)

SURFACES: List[Tuple[str, List[str]]] = [
    ("RESP (Redis/Streams/PubSub)", ["tests/kv", "tests/lite", "tests/scenario"]),
    ("MySQL Wire", [
        "tests/sql/sql_e2e.rs", "tests/sql/mysql_compat_e2e.rs",
        "tests/sql/sql_mysql_wire_conformance_e2e.rs", "tests/sql/sql_fk_trigger_mysql_wire_e2e.rs",
        "tests/sql/sql_restart_e2e.rs", "tests/sql/cross_protocol_sql_parity_e2e.rs",
        "tests/sql/pg_mysql_prepared_pipeline_e2e.rs", "tests/scenario/full_ops_interop_e2e.rs",
    ]),
    ("PGWire v3", [
        "tests/sql/pg_wire_e2e.rs", "tests/sql/pg_wire_deep_e2e.rs",
        "tests/sql/cross_protocol_sql_parity_e2e.rs", "tests/sql/pg_mysql_prepared_pipeline_e2e.rs",
        "tests/sql/hrana_pg_dml_pipeline_chaos_e2e.rs", "tests/scenario/full_ops_interop_e2e.rs",
    ]),
    ("Hrana HTTP v2/v3", [
        "tests/sql/hrana_e2e.rs", "tests/sql/cross_protocol_sql_parity_e2e.rs",
        "tests/sql/sqlite_proxy_cabi_deep_e2e.rs", "tests/sql/pg_mysql_prepared_pipeline_e2e.rs",
        "tests/sql/hrana_pg_dml_pipeline_chaos_e2e.rs", "tests/cluster/standalone_e2e.rs",
        "tests/scenario/full_ops_interop_e2e.rs",
    ]),
    ("SQLite-Proxy (UDS/C-ABI)", [
        "crates/rdb-sqlite-proxy/tests", "crates/rdb-sqlite-proxy/src",
        "tests/sql/cross_protocol_sql_parity_e2e.rs", "tests/sql/sqlite_proxy_cabi_chaos_e2e.rs",
        "tests/sql/sqlite_proxy_cabi_deep_e2e.rs", "tests/sql/pg_mysql_prepared_pipeline_e2e.rs",
        "tests/sql/hrana_pg_dml_pipeline_chaos_e2e.rs",
    ]),
    ("ES + HNSW SQ8 Hybrid", [
        "tests/es", "tests/search",
        "tests/cluster/ha_extent_multimodel_deep_e2e.rs", "tests/scenario/full_ops_interop_e2e.rs",
    ]),
    ("S3 (Standalone + Cluster EC)", [
        "tests/s3", "tests/extent/cluster_s3_ec_e2e.rs",
        "tests/cluster/extent_process_chaos_e2e.rs", "tests/cluster/extent_full_protocols_e2e.rs",
        "tests/cluster/ha_extent_multimodel_deep_e2e.rs", "tests/sql/hrana_pg_dml_pipeline_chaos_e2e.rs",
        "tests/scenario/full_ops_interop_e2e.rs",
    ]),
    ("Kafka (Wire + Cluster Extent)", [
        "tests/kafka", "tests/extent/cluster_kafka_amqp_failover_e2e.rs",
        "tests/cluster/extent_process_chaos_e2e.rs", "tests/cluster/extent_full_protocols_e2e.rs",
    ]),
    ("AMQP 0-9-1 (lapin + Extent)", [
        "tests/amqp", "tests/extent/cluster_kafka_amqp_failover_e2e.rs",
        "tests/cluster/extent_process_chaos_e2e.rs", "tests/cluster/extent_full_protocols_e2e.rs",
        "tests/cluster/ha_extent_multimodel_deep_e2e.rs",
    ]),
    ("Extent / EC / HA3 / Ops", [
        "tests/extent", "tests/cluster", "tests/store", "tests/rocksmq",
        "crates/rdb-migrate/tests", "tests/sql/hrana_pg_dml_pipeline_chaos_e2e.rs",
        "tests/scenario/full_ops_interop_e2e.rs",
    ]),
]


def expand_rs_files(root: Path, specs: List[str]) -> List[Path]:
    out: List[Path] = []
    for sp in specs:
        p = root / sp
        if p.is_file() and p.suffix == ".rs":
            out.append(p)
        elif p.is_dir():
            out.extend(f for f in p.rglob("*.rs") if f.is_file())
    return sorted(set(out))


def audit_surface(root: Path, name: str, specs: List[str]) -> Dict[str, Any]:
    files = expand_rs_files(root, specs)
    tests, chaos_files = 0, 0
    for f in files:
        txt = f.read_text(encoding="utf-8", errors="ignore")
        n = len(TEST_ATTR_RE.findall(txt))
        tests += n
        if n > 0 and CHAOS_RE.search(txt):
            chaos_files += 1
    return {
        "surface": name, "files": len(files), "e2e_tests": tests, "chaos_files": chaos_files,
        "covered": tests >= MIN_SURFACE_TESTS and chaos_files >= MIN_CHAOS_FILES,
    }


def audit_line_budgets(root: Path) -> Tuple[List[Dict[str, Any]], List[Dict[str, Any]], int, int]:
    over_800, prod_over_limit, max_prod, py_classes = [], [], 0, 0
    for d in ("src", "crates", "bench/src", "scripts"):
        base = root / d
        if not base.exists():
            continue
        for f in sorted(base.rglob("*")):
            if not f.is_file() or f.suffix not in (".rs", ".py"):
                continue
            rel = str(f.relative_to(root))
            src = f.read_text(encoding="utf-8", errors="ignore")
            n = len(src.splitlines())
            if n > 800:
                over_800.append({"path": rel, "lines": n})
            if is_prod_rust_file(root, f):
                max_prod = max(max_prod, n)
                if n > MAX_PROD_LINES:
                    prod_over_limit.append({"path": rel, "lines": n})
            if f.suffix == ".py" and d == "scripts":
                py_classes += sum(1 for node in ast.walk(ast.parse(src, filename=rel)) if isinstance(node, ast.ClassDef))
    return over_800, prod_over_limit, max_prod, py_classes


def audit_forbidden_deps(root: Path) -> List[str]:
    proc = subprocess.run(["cargo", "tree", "-e", "normal"], cwd=str(root), capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        return [f"cargo-tree-failed:{proc.returncode}"]
    return sorted(set(m.group(0).lower() for m in FORBIDDEN_RE.finditer(proc.stdout)))


def parse_test_log(path: str) -> Dict[str, int]:
    if not path or not Path(path).exists():
        return {}
    suites, passed, failed, ignored = 0, 0, 0, 0
    for ln in Path(path).read_text(encoding="utf-8", errors="ignore").splitlines():
        m = RESULT_RE.search(ln)
        if m:
            suites += 1
            passed += int(m.group(2))
            failed += int(m.group(3))
            ignored += int(m.group(4))
    return {"suites": suites, "passed": passed, "failed": failed, "ignored": ignored}


def render_markdown(report: Dict[str, Any]) -> str:
    lines = [
        "# rdb v1.0 九轮全栈 E2E 覆盖率、零 Unwrap 棘轮与总回归终审矩阵（34-4）",
        "",
        f"- **总门禁结论**：`{'PASS (ok=true)' if report['ok'] else 'FAIL'}`",
        (
            f"- **代码卫生**：`max_prod_file_lines = {report['max_prod_file_lines']} <= {MAX_PROD_LINES}`，"
            f"`PROD_GT_{MAX_PROD_LINES} = {len(report['prod_files_over_580'])}`，`FILES_OVER_800 = {len(report['files_over_800'])}`，"
            f"`prod_unwraps = {report['prod_unwrap_count']} / {report['prod_files_scanned']} prod files`，"
            f"`scripts/*.py class = {report['py_classes']}`，`FORBIDDEN_DEPS = {report['forbidden_deps'] or 'NONE'}`"
        ),
    ]
    ws = report.get("workspace_tests") or {}
    if ws:
        lines.append(
            f"- **全仓工作空间回归（`cargo test --workspace -- --test-threads=8`）**：**`{ws['suites']}` 套件 / `{ws['passed']}` passed / `{ws['failed']}` failed / `{ws['ignored']}` ignored**"
        )
    pg = report.get("perf_gate") or {}
    if pg:
        lines.append(
            f"- **四轮联合性能总门禁（`perf_gate.py --round6/7/8/9-json`）**：`ok={pg.get('ok')}`, `failures={len(pg.get('failures', []))}`, "
            f"`ha_lease_read_decay={pg.get('ha_lease_read_decay_pct')}%`, `ha_semi_sync_decay={pg.get('ha_semi_sync_write_decay_pct')}%`, "
            f"`round6/7/8/9_failures={len(report['round6_failures'])}/{len(report['round7_failures'])}/{len(report['round8_failures'])}/{len(report['round9_failures'])}`"
        )
    lines += [
        "",
        f"## 10 大协议与集群数据面 E2E 覆盖率矩阵（门槛：`e2e_tests >= {MIN_SURFACE_TESTS}` 且 `chaos_files >= {MIN_CHAOS_FILES}`）",
        "",
        "| 协议 / 数据面 | 测试文件数 | 用例数 | 含混沌/故障恢复文件 | 覆盖达标 |",
        "|---|---:|---:|---:|:---:|",
    ]
    for s in report["surfaces"]:
        lines.append(f"| {s['surface']} | {s['files']} | {s['e2e_tests']} | {s['chaos_files']} | **{'PASS' if s['covered'] else 'FAIL'}** |")
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description="Audit rdb Round-9 full-stack E2E matrix, 0-unwrap ratchet & quad-perf gates")
    ap.add_argument("--root", default=".")
    ap.add_argument("--test-log", default="")
    ap.add_argument("--perf-gate-json", default="")
    ap.add_argument("--round6-json", default="evidence/24-4-round6-20x-before-after.json")
    ap.add_argument("--round7-json", default="evidence/27-4-round7-20x-before-after.json")
    ap.add_argument("--round8-json", default="evidence/30-4-round8-20x-before-after.json")
    ap.add_argument("--round9-json", default="evidence/33-4-round9-20x-before-after.json")
    ap.add_argument("--out", default="evidence/34-4-round9-e2e-matrix.json")
    ap.add_argument("--out-md", default="evidence/34-4-round9-e2e-report.md")
    args = ap.parse_args()

    root = Path(args.root).resolve()
    surfaces = [audit_surface(root, n, sp) for n, sp in SURFACES]
    over_800, prod_over_580, max_prod, py_classes = audit_line_budgets(root)
    prod_files_scanned, prod_unwraps = audit_prod_unwraps(root)
    forbidden = audit_forbidden_deps(root)
    ws_tests = parse_test_log(args.test_log)
    eval_round = lambda rel, fn: fn(json.loads((root / rel).read_text(encoding="utf-8"))) if rel and (root / rel).exists() else []
    r6_fails = eval_round(args.round6_json, evaluate_round6_20x_gates)
    r7_fails = eval_round(args.round7_json, evaluate_round7_20x_gates)
    r8_fails = eval_round(args.round8_json, evaluate_round8_20x_gates)
    r9_fails = eval_round(args.round9_json, evaluate_round9_20x_gates)
    perf_summary: Dict[str, Any] = {}
    if args.perf_gate_json and Path(args.perf_gate_json).exists():
        pg = json.loads(Path(args.perf_gate_json).read_text(encoding="utf-8"))
        perf_summary = {
            "ok": bool(pg.get("ok")), "failures": pg.get("failures", []),
            "ha_lease_read_decay_pct": pg.get("ha_3node", {}).get("ha_lease_read_decay_pct"),
            "ha_semi_sync_write_decay_pct": pg.get("ha_3node", {}).get("ha_semi_sync_write_decay_pct"),
        }
    ok = (
        all(s["covered"] for s in surfaces) and not over_800 and not prod_over_580
        and max_prod <= MAX_PROD_LINES and not prod_unwraps and py_classes == 0 and not forbidden
        and not r6_fails and not r7_fails and not r8_fails and not r9_fails
        and (not ws_tests or (ws_tests["failed"] == 0 and ws_tests["ignored"] == 0 and ws_tests["passed"] > 0))
        and (not perf_summary or (perf_summary["ok"] and not perf_summary["failures"]))
    )
    report: Dict[str, Any] = {
        "todo": "34-4", "ok": ok,
        "min_surface_tests": MIN_SURFACE_TESTS, "min_chaos_files": MIN_CHAOS_FILES, "max_prod_lines_limit": MAX_PROD_LINES,
        "surfaces": surfaces, "total_matrix_e2e_tests": sum(s["e2e_tests"] for s in surfaces),
        "max_prod_file_lines": max_prod, "prod_files_over_580": prod_over_580,
        "prod_files_scanned": prod_files_scanned, "prod_unwrap_count": len(prod_unwraps), "prod_unwraps": prod_unwraps,
        "files_over_800": over_800, "py_classes": py_classes, "forbidden_deps": forbidden,
        "round6_failures": r6_fails, "round7_failures": r7_fails, "round8_failures": r8_fails, "round9_failures": r9_fails,
        "workspace_tests": ws_tests, "perf_gate": perf_summary,
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    rendered = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    Path(args.out).write_text(rendered, encoding="utf-8")
    if args.out_md:
        Path(args.out_md).write_text(render_markdown(report), encoding="utf-8")
    print(rendered)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
