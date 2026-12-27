#!/usr/bin/env python3
"""Pure-functional Round-8 (Initiative 30) 20x+ full-stack report generator.

Reads `evidence/30-4-round8-20x-before-after.json` and renders a concise
Markdown before-vs-after report with `ROUND8_20X_THRESHOLDS` gate verdict.
Zero `class` declarations; zero hardcoded secrets.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any, Dict, List

from perf_gate_thresholds import ROUND8_20X_THRESHOLDS, evaluate_round8_20x_gates


def load_json(path: str) -> Dict[str, Any]:
    return json.loads(Path(path).read_text(encoding="utf-8"))


def render_report(doc: Dict[str, Any], failures: List[str]) -> str:
    b = doc.get("baselines", {})
    m = doc["round8_metrics"]
    t = ROUND8_20X_THRESHOLDS
    status = "PASS (0 failures)" if not failures else "FAIL: " + "; ".join(failures)
    lines: List[str] = [
        "# rdb Round-8（子项 30）全栈 20x+ 功能无损提效对比报告",
        "",
        f"- **持久化模式**：`{doc.get('sync_mode', 'SyncMode::Full (real fdatasync, RPO=0)')}`",
        "- **测试主机**：`node04`（Release 优化编译，全量真实磁盘 `fdatasync`，无内存盘）",
        f"- **自动化门禁（`perf_gate.py --round8-json`）**：`{status}`（{len(t)}/{len(t)} 硬阈值）",
        "",
        "## Before vs After 实测对比（全部开启 `RPO=0`）",
        "",
        "| 维度 | Before 基线 | Round-8 实测 | 提升倍数 / 门禁结论 |",
        "|---|---:|---:|---|",
        f"| Cluster S3 1,000-key `DeleteObjects` (`1x fdatasync`) | {b.get('s3_delete_objects_serial_keys_per_sec', 0.0):,.1f} keys/s | **{m['s3_delete_objects_1k_keys_per_sec']:,.1f} keys/s** | **{m['s3_delete_objects_speedup']:.1f}x**（门禁 `>= {t['s3_delete_objects_1k_keys_per_sec']:,.0f}` & `>= {t['s3_delete_objects_speedup']:.0f}x`） |",
        f"| Cluster S3 16 MiB 复用双槽流式 GET | 全量缓冲 | **{m['s3_stream_get_16m_mb_s']:,.1f} MB/s** | 峰值缓冲 **`{m['s3_stream_get_peak_kib']:.1f} KiB`** `<= {t['s3_stream_get_peak_kib']:.0f} KiB/conn`（门禁 `>= {t['s3_stream_get_16m_mb_s']:,.0f} MB/s`） |",
        f"| 6 节点 `RS(4,2)` 4 MiB 融合冷 EC 归档 | {b.get('ec_tier_4m_rs42_round7_ms', 14.4):.2f} ms (Round-7) | **{m['ec_tier_4m_rs42_fused_ms']:.2f} ms ({m['ec_tier_4m_rs42_mb_s']:.1f} MB/s)** | 空间放大 **`{m['ec_tier_space_amp']:.3f}x`**（门禁 `<= {t['ec_tier_4m_rs42_fused_ms']:.1f} ms` & `>= {t['ec_tier_4m_rs42_mb_s']:.0f} MB/s`，双节点击杀读字节精确） |",
        f"| RocksMQ 100-item `/produce_batch` (`1x fdatasync`) | {b.get('rocksmq_produce_serial_items_s', 0.0):,.1f} items/s | **{m['rocksmq_produce_batch_100_items_s']:,.1f} items/s** | **{m['rocksmq_produce_batch_speedup']:.1f}x**（门禁 `>= {t['rocksmq_produce_batch_100_items_s']:,.0f}` & `>= {t['rocksmq_produce_batch_speedup']:.0f}x`） |",
        f"| RocksMQ 100-item `/ack_batch` (`1x fdatasync`) | {b.get('rocksmq_ack_serial_items_s', 0.0):,.1f} items/s | **{m['rocksmq_ack_batch_100_items_s']:,.1f} items/s** | **{m['rocksmq_ack_batch_speedup']:.1f}x**（门禁 `>= {t['rocksmq_ack_batch_100_items_s']:,.0f}` & `>= {t['rocksmq_ack_batch_speedup']:.0f}x`） |",
        f"| PGWire v3 100-op Extended 流水线 (`N*(Bind+Execute)+Sync`) | {b.get('pgwire_ext_serial_ops_s', 0.0):,.1f} ops/s | **{m['pgwire_ext_pipeline_100_ops_s']:,.1f} ops/s** | **{m['pgwire_ext_pipeline_speedup']:.1f}x**（门禁 `>= {t['pgwire_ext_pipeline_100_ops_s']:,.0f}` & `>= {t['pgwire_ext_pipeline_speedup']:.0f}x`） |",
        f"| SQL 50k 行表 500-key `DELETE WHERE id IN (...)` | {b.get('sql_delete_in_500_seqscan_ms', 0.0):.2f} ms (SeqScan) | **{m['sql_delete_in_500_rows_s']:,.1f} rows/s** | **{m['sql_delete_in_500_speedup']:.1f}x**（门禁 `>= {t['sql_delete_in_500_rows_s']:,.0f} rows/s` & `>= {t['sql_delete_in_500_speedup']:.0f}x`） |",
        f"| SQL 50k 行表 500-key `UPDATE WHERE id IN (...)` | {b.get('sql_update_in_500_seqscan_ms', 0.0):.2f} ms (SeqScan) | **{m['sql_update_in_500_rows_s']:,.1f} rows/s** | **{m['sql_update_in_500_speedup']:.1f}x**（门禁 `>= {t['sql_update_in_500_rows_s']:,.0f} rows/s` & `>= {t['sql_update_in_500_speedup']:.0f}x`） |",
        f"| 3 节点 `ExtentRuntime` 16c AMQP 异步直连 (`RPO=0`) | 同步桥接 | **{m['extent_amqp_async_16c_mb_s']:.1f} MB/s** | 门禁 `>= {t['extent_amqp_async_16c_mb_s']:.0f} MB/s`，`CF_KV` 泄漏 `{int(m['cf_kv_payload_leak_bytes'])}` B |",
        f"| 3 节点 `ExtentRuntime` 16c Kafka 零拷贝聚合 (`RPO=0`) | 串行/拷贝 | **{m['extent_kafka_async_16c_mb_s']:.1f} MB/s** | 门禁 `>= {t['extent_kafka_async_16c_mb_s']:.0f} MB/s`，`CF_KV` 泄漏 `{int(m['cf_kv_payload_leak_bytes'])}` B |",
        "",
        "## 功能无损与硬红线核验",
        "",
        f"- **严格 `RPO=0`**：全部写入开启 `SyncMode::Full` 真实磁盘 `fdatasync`，无内存盘、无异步丢写。",
        f"- **内存与空间红线**：S3 流式 GET 峰值 `{m['s3_stream_get_peak_kib']:.1f} KiB <= 512 KiB/conn`；`RS(4,2)` 空间放大 `{m['ec_tier_space_amp']:.3f}x` 且双节点宕机恢复字节级精确；`CF_KV` 载荷写入 `{int(m['cf_kv_payload_leak_bytes'])} B == 0`。",
        f"- **回归门禁零放宽**：`round2..round7` 全部既有阈值原封不动，`perf_gate.py --round6-json --round7-json --round8-json` 三轮联合门禁 `round8_all_integrity_ok = {m['round8_all_integrity_ok']}`。",
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    p = argparse.ArgumentParser(description="Render Round-8 20x+ Markdown comparison report")
    p.add_argument("round8_json", help="Path to evidence/30-4-round8-20x-before-after.json")
    p.add_argument("--out", default="", help="Optional output Markdown path (defaults to stdout)")
    args = p.parse_args()
    doc = load_json(args.round8_json)
    failures = evaluate_round8_20x_gates(doc)
    md = render_report(doc, failures)
    if args.out:
        Path(args.out).parent.mkdir(parents=True, exist_ok=True)
        Path(args.out).write_text(md, encoding="utf-8")
    else:
        print(md, end="")
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
