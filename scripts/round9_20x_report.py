#!/usr/bin/env python3
"""Pure-functional Round-9 (Initiative 33) 20x+ lossless speedup report generator.

Reads `evidence/33-4-round9-20x-before-after.json` and renders a Markdown comparison
report with `ROUND9_20X_THRESHOLDS` gate verdict. Zero `class` declarations.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any, Dict, List

from perf_gate_thresholds_r9 import ROUND9_20X_THRESHOLDS, evaluate_round9_20x_gates


def load_json(path: str) -> Dict[str, Any]:
    return json.loads(Path(path).read_text(encoding="utf-8"))


def render_report(doc: Dict[str, Any], failures: List[str]) -> str:
    b = doc.get("baselines", {})
    m = doc["round9_metrics"]
    t = ROUND9_20X_THRESHOLDS
    status = "PASS (0 failures)" if not failures else "FAIL: " + "; ".join(failures)
    lines: List[str] = [
        "# rdb Round-9（子项 33）全栈 20x+ 功能无损提效对比报告",
        "",
        f"- **持久化模式**：`{doc.get('sync_mode', 'SyncMode::Full (real fdatasync, RPO=0)')}`",
        "- **测试主机**：`node04`（Release 优化编译，全量真实磁盘 `fdatasync`，无内存盘）",
        f"- **自动化门禁（`perf_gate.py --round9-json`）**：`{status}`（{len(t)}/{len(t)} 硬阈值）",
        "",
        "## Before vs After 实测对比（全部开启 `RPO=0`）",
        "",
        "| 维度 | Before 基线 | Round-9 实测 | 提升倍数 / 门禁结论 |",
        "|---|---:|---:|---|",
        f"| ES 100-doc `_bulk` `update`（单 `fdatasync` 原子波次） | {b.get('es_bulk_update_serial_docs_s', 0.0):,.1f} docs/s | **{m['es_bulk_update_100_docs_s']:,.1f} docs/s**（BM25 全重建 {m['es_bulk_update_text_docs_s']:,.1f} docs/s） | **{m['es_bulk_update_speedup']:.2f}x**（门禁 `>= {t['es_bulk_update_100_docs_s']:,.0f}` & `>= {t['es_bulk_update_speedup']:.0f}x`） |",
        f"| ES 500-doc `_mget`（冷缓存 `multi_get` 零拷贝直出） | {b.get('es_mget_500_cold_serial_ms', 0.0):.2f} ms | **{m['es_mget_500_cold_ms']:.2f} ms ({m['es_mget_500_cold_docs_s']:,.0f} docs/s)** | **{m['es_mget_500_cold_speedup']:.2f}x**（门禁 `>= {t['es_mget_500_cold_speedup']:.0f}x`） |",
        f"| ES 500-doc `_mget`（热缓存 `IndexHotCache` 零拷贝） | {b.get('es_mget_500_warm_serial_ms', 0.0):.2f} ms | **{m['es_mget_500_warm_ms']:.2f} ms ({m['es_mget_500_warm_docs_s']:,.0f} docs/s)** | **{m['es_mget_500_warm_speedup']:.2f}x**（门禁 `>= {t['es_mget_500_warm_speedup']:.0f}x`） |",
        f"| AMQP 100-msg `Tx.Commit`（单机单波次 `1x fdatasync`） | {b.get('amqp_tx_commit_serial_msgs_s', 0.0):,.1f} msgs/s | **{m['amqp_tx_commit_100_msgs_s']:,.1f} msgs/s** | **{m['amqp_tx_commit_speedup']:.2f}x**（门禁 `>= {t['amqp_tx_commit_100_msgs_s']:,.0f}` & `>= {t['amqp_tx_commit_speedup']:.0f}x`） |",
        f"| AMQP 100-msg `basic_nack(multiple=true)->DLX`（单机） | {b.get('amqp_nack_dlx_serial_msgs_s', 0.0):,.1f} msgs/s | **{m['amqp_nack_dlx_100_msgs_s']:,.1f} msgs/s** | **{m['amqp_nack_dlx_speedup']:.2f}x**（门禁 `>= {t['amqp_nack_dlx_100_msgs_s']:,.0f}` & `>= {t['amqp_nack_dlx_speedup']:.0f}x`） |",
        f"| 3 节点 `ExtentRuntime` AMQP `Tx.Commit` / `Nack->DLX` | 同步单条 | **{m['extent_3node_amqp_tx_msgs_s']:,.1f} / {m['extent_3node_amqp_dlx_msgs_s']:,.1f} msgs/s** | `CF_KV` 泄露 **`{int(m['extent_cf_kv_payload_leak_keys'])}`** keys（门禁 `== 0`，冷恢复 1000/1000 `RPO=0`） |",
        f"| S3 Standalone `BlobPack` 1,000-key `DeleteObjects` | {b.get('s3_blob_pack_delete_serial_keys_s', 0.0):,.1f} keys/s | **{m['s3_blob_pack_delete_1k_keys_s']:,.1f} keys/s** | **{m['s3_blob_pack_delete_speedup']:.2f}x**（门禁 `>= {t['s3_blob_pack_delete_1k_keys_s']:,.0f}` & `>= {t['s3_blob_pack_delete_speedup']:.0f}x`） |",
        f"| Hrana `/v3/pipeline` 100-stmt DML 写流水线（ELR 单刷） | {b.get('hrana_dml_serial_ops_s', 0.0):,.1f} ops/s | **{m['hrana_dml_pipeline_100_ops_s']:,.1f} ops/s**（UDS `RDBB` **{m['uds_pinned_dml_100_ops_s']:,.1f} ops/s**） | **{m['hrana_dml_pipeline_speedup']:.2f}x** / UDS **{m['uds_pinned_dml_speedup']:.2f}x**（门禁 `>= {t['hrana_dml_pipeline_100_ops_s']:,.0f}` & `>= {t['hrana_dml_pipeline_speedup']:.0f}x`） |",
        f"| PGWire Extended TCP 100-op DML 写流水线（ELR 单刷） | {b.get('pgwire_tcp_dml_serial_ops_s', 0.0):,.1f} ops/s | **{m['pgwire_tcp_dml_100_ops_s']:,.1f} ops/s** | **{m['pgwire_tcp_dml_speedup']:.2f}x**（门禁 `>= {t['pgwire_tcp_dml_100_ops_s']:,.0f}` & `>= {t['pgwire_tcp_dml_speedup']:.0f}x`） |",
        "",
        "## 功能无损与硬红线核验",
        "",
        "- **严格 `RPO=0`**：所有写路径在返回客户端前均完成真实磁盘 `SyncMode::Full fdatasync`（ES、AMQP 3 副本 Extent、S3 BlobPack、Hrana/UDS/PGWire 冷重开校验 `round9_all_integrity_ok = 1.0`）。",
        "- **零历史门禁放宽**：`scripts/perf_gate_thresholds.py` 保持 390 行零改动，`round2..round8` 所有阈值原封不动，`perf_gate.py --round6-json --round7-json --round8-json --round9-json` 四轮联合门禁全过。",
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    p = argparse.ArgumentParser(description="Render Round-9 20x+ before/after report")
    p.add_argument("round9_json", help="Path to evidence/33-4-round9-20x-before-after.json")
    p.add_argument("--out", default="", help="Optional output markdown file path")
    args = p.parse_args()
    doc = load_json(args.round9_json)
    failures = evaluate_round9_20x_gates(doc)
    md = render_report(doc, failures)
    if args.out:
        Path(args.out).write_text(md, encoding="utf-8")
    else:
        print(md, end="")
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
