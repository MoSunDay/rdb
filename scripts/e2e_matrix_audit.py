#!/usr/bin/env python3
"""Pure-functional full-stack E2E coverage, hygiene & regression matrix auditor (25-4).

Audits all 9 protocol surfaces + Extent/EC/HA3 cluster data plane, line budgets
(FILES_OVER_800 == 0 across src/crates/bench/scripts), 0 Python classes, forbidden
dependency zero-residue, and optional workspace test log + perf_gate JSON.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
from pathlib import Path
from typing import Any, Dict, List, Tuple

TEST_ATTR_RE = re.compile(r"#\[(?:tokio::)?test(?:\([^\]]*\))?\]")
CHAOS_RE = re.compile(
    r"SIGKILL|SIGTERM|kill_node|kill_now|respawn|restart|failover|bitflip|flip_shard|torn|disconnect|EpochFence",
    re.IGNORECASE,
)
RESULT_RE = re.compile(r"test result:\s+(\w+)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;")
FORBIDDEN_RE = re.compile(r"\b(turso|libsql|faiss|hnswlib|rocksdb|openraft)\b", re.IGNORECASE)

SURFACES: List[Tuple[str, List[str]]] = [
    ("RESP (Redis/Streams/PubSub)", ["tests/kv", "tests/lite", "tests/scenario"]),
    ("MySQL Wire", ["tests/sql/sql_e2e.rs", "tests/sql/mysql_compat_e2e.rs", "tests/sql/sql_mysql_wire_conformance_e2e.rs", "tests/sql/sql_fk_trigger_mysql_wire_e2e.rs", "tests/sql/sql_restart_e2e.rs", "tests/sql/cross_protocol_sql_parity_e2e.rs"]),
    ("PGWire v3", ["tests/sql/pg_wire_e2e.rs", "tests/sql/cross_protocol_sql_parity_e2e.rs"]),
    ("Hrana HTTP v2/v3", ["tests/sql/hrana_e2e.rs", "tests/sql/cross_protocol_sql_parity_e2e.rs", "tests/cluster/standalone_e2e.rs"]),
    ("SQLite-Proxy (UDS/C-ABI)", ["crates/rdb-sqlite-proxy/tests", "crates/rdb-sqlite-proxy/src", "tests/sql/cross_protocol_sql_parity_e2e.rs"]),
    ("ES + HNSW SQ8 Hybrid", ["tests/es", "tests/search"]),
    ("S3 (Standalone + Cluster EC)", ["tests/s3", "tests/extent/cluster_s3_ec_e2e.rs", "tests/cluster/extent_process_chaos_e2e.rs"]),
    ("Kafka (Wire + Cluster Extent)", ["tests/kafka", "tests/extent/cluster_kafka_amqp_failover_e2e.rs", "tests/cluster/extent_process_chaos_e2e.rs"]),
    ("AMQP 0-9-1 (lapin + Extent)", ["tests/amqp", "tests/extent/cluster_kafka_amqp_failover_e2e.rs", "tests/cluster/extent_process_chaos_e2e.rs"]),
    ("Extent / EC / HA3 Cluster", ["tests/extent", "tests/cluster", "tests/store", "crates/rdb-migrate/tests"]),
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
    return {"surface": name, "files": len(files), "e2e_tests": tests, "chaos_files": chaos_files, "covered": tests > 0 and chaos_files > 0}


def audit_line_budgets(root: Path) -> Tuple[List[Dict[str, Any]], int]:
    over: List[Dict[str, Any]] = []
    py_classes = 0
    for d in ("src", "crates", "bench/src", "scripts"):
        base = root / d
        if not base.exists():
            continue
        for f in sorted(base.rglob("*")):
            if not f.is_file() or f.suffix not in (".rs", ".py"):
                continue
            lines = f.read_text(encoding="utf-8", errors="ignore").splitlines()
            if len(lines) > 800:
                over.append({"path": str(f.relative_to(root)), "lines": len(lines)})
            if f.suffix == ".py" and d == "scripts":
                py_classes += sum(1 for ln in lines if ln.startswith("class "))
    return over, py_classes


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
        "# rdb v1.0 全栈 E2E 覆盖率与总回归审计矩阵（25-4）",
        "",
        f"- **总门禁结论**：`{'PASS (ok=true)' if report['ok'] else 'FAIL'}`",
        f"- **代码卫生**：`FILES_OVER_800 = {len(report['files_over_800'])}`，`scripts/*.py class = {report['py_classes']}`，`FORBIDDEN_DEPS = {report['forbidden_deps'] or 'NONE'}`",
    ]
    ws = report.get("workspace_tests") or {}
    if ws:
        lines.append(f"- **全仓工作空间回归（`cargo test --workspace -- --test-threads=8`）**：**`{ws['suites']}` 套件 / `{ws['passed']}` passed / `{ws['failed']}` failed / `{ws['ignored']}` ignored**")
    pg = report.get("perf_gate") or {}
    if pg:
        lines.append(f"- **全栈性能门禁（`perf_gate.py --skip-turso --round6-json`）**：`ok={pg.get('ok')}`, `failures={len(pg.get('failures', []))}`, `ha_lease_read_decay={pg.get('ha_lease_read_decay_pct')}%`, `ha_semi_sync_decay={pg.get('ha_semi_sync_write_decay_pct')}%`")
    lines += [
        "",
        "## 9 大协议 + 集群数据面 E2E 覆盖率矩阵",
        "",
        "| 协议 / 数据面 | 测试文件数 | 用例数 | 含混沌/故障恢复文件 | 覆盖达标 |",
        "|---|---:|---:|---:|:---:|",
    ]
    for s in report["surfaces"]:
        lines.append(f"| {s['surface']} | {s['files']} | {s['e2e_tests']} | {s['chaos_files']} | **{'PASS' if s['covered'] else 'FAIL'}** |")
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description="Audit rdb full-stack E2E matrix & hygiene gates")
    ap.add_argument("--root", default=".")
    ap.add_argument("--test-log", default="")
    ap.add_argument("--perf-gate-json", default="")
    ap.add_argument("--out", default="evidence/25-4-e2e-matrix-audit.json")
    ap.add_argument("--out-md", default="evidence/25-4-e2e-matrix-report.md")
    args = ap.parse_args()

    root = Path(args.root).resolve()
    surfaces = [audit_surface(root, n, sp) for n, sp in SURFACES]
    over_800, py_classes = audit_line_budgets(root)
    forbidden = audit_forbidden_deps(root)
    ws_tests = parse_test_log(args.test_log)
    perf_summary: Dict[str, Any] = {}
    if args.perf_gate_json and Path(args.perf_gate_json).exists():
        pg = json.loads(Path(args.perf_gate_json).read_text(encoding="utf-8"))
        perf_summary = {
            "ok": bool(pg.get("ok")),
            "failures": pg.get("failures", []),
            "ha_lease_read_decay_pct": pg.get("ha_3node", {}).get("ha_lease_read_decay_pct"),
            "ha_semi_sync_write_decay_pct": pg.get("ha_3node", {}).get("ha_semi_sync_write_decay_pct"),
        }
    ok = (
        all(s["covered"] for s in surfaces)
        and len(over_800) == 0 and py_classes == 0 and len(forbidden) == 0
        and (not ws_tests or (ws_tests["failed"] == 0 and ws_tests["passed"] > 0))
        and (not perf_summary or (perf_summary["ok"] and len(perf_summary["failures"]) == 0))
    )
    report: Dict[str, Any] = {
        "todo": "25-4", "ok": ok, "surfaces": surfaces,
        "total_matrix_e2e_tests": sum(s["e2e_tests"] for s in surfaces),
        "files_over_800": over_800, "py_classes": py_classes,
        "forbidden_deps": forbidden, "workspace_tests": ws_tests, "perf_gate": perf_summary,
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
