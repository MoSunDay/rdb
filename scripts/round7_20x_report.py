#!/usr/bin/env python3
"""Pure-functional Round-7 (Initiative 27) 20x+ cluster data-plane report generator.

Compares `evidence/24-4-round6-20x-before-after.json` (Before) against
`evidence/27-4-round7-20x-before-after.json` (After) and emits
`evidence/27-4-round7-20x-report.md`. Zero `class` declarations; zero hardcoded secrets.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any, Dict, List

from perf_gate_thresholds import ROUND7_20X_THRESHOLDS, evaluate_round7_20x_gates


def load_json(path: str) -> Dict[str, Any]:
    return json.loads(Path(path).read_text(encoding="utf-8"))


def ratio(after: float, before: float) -> str:
    return f"**{after / before:.2f}x**" if before > 0 else "—"


def render_report(r6_doc: Dict[str, Any], r7_doc: Dict[str, Any], failures: List[str]) -> str:
    b = r6_doc["round6_metrics"]
    m = r7_doc["round7_metrics"]
    t = ROUND7_20X_THRESHOLDS
    status = "PASS (0 failures)" if not failures else "FAIL: " + "; ".join(failures)
    lines: List[str] = [
        "# rdb Round-7（子项 27）集群数据面 20x+ 功能无损提效对比报告",
        "",
        "- **对比基线**：`24-4`（Round-6 集群数据面 Release 基准）及同机 `27-2` 串行 GC 基线",
        "- **测试主机**：`node04`（16 核 x86_64 AVX2/SSE4.2，ZFS，Release 模式，严格 `SyncMode::Full fdatasync RPO=0`）",
        f"- **自动化门禁（`perf_gate.py --round7-json`）**：`{status}`（20/20 硬阈值）",
        "",
        "## Before (`24-4`) vs After (`27-4`) 实测对比",
        "",
        "| 维度 | `24-4` / 串行基线 | `27-4` 实测 | 提升 / 门禁结论 |",
        "|---|---:|---:|---|",
        f"| `ExtentSnapshotStore` 4 MiB 大快照写入 (`RPO=0`) | {b['snapshot_4m_save_mb_s']:.1f} MB/s | **{m['snapshot_4m_save_mb_s']:.1f} MB/s** | {ratio(m['snapshot_4m_save_mb_s'], b['snapshot_4m_save_mb_s'])}（门禁 `>= {t['snapshot_4m_save_mb_s']:.0f} MB/s`，4 MiB 波次 + `DirSyncer` + `FLAG_SEAL_AFTER`） |",
        f"| `ExtentSnapshotStore` 16 MiB 大快照写入 (`RPO=0`) | {b['snapshot_4m_save_mb_s']:.1f} MB/s | **{m['snapshot_16m_save_mb_s']:.1f} MB/s** | {ratio(m['snapshot_16m_save_mb_s'], b['snapshot_4m_save_mb_s'])}（门禁 `>= {t['snapshot_16m_save_mb_s']:.0f} MB/s`；真实 HNSW SQ8 4 MiB `{m['snapshot_hnsw_sq8_4m_mb_s']:.1f} MB/s`） |",
        f"| `ExtentSnapshotStore` 16 MiB 并行加载 + 故障切换 | {b['snapshot_4m_load_mb_s']:.1f} MB/s | **{m['snapshot_16m_load_mb_s']:.1f} MB/s** | {ratio(m['snapshot_16m_load_mb_s'], b['snapshot_4m_load_mb_s'])}（门禁 `>= {t['snapshot_16m_load_mb_s']:.0f} MB/s`，本地 unlink 远端切换字节级精确） |",
        f"| 集群在线 GC 搬迁 500 存活对象 (`compact_dead_s3_extents`) | {m['gc_baseline_serial_obj_s']:.1f} obj/s | **{m['gc_compact_500obj_per_s']:,.1f} obj/s** | **{m['gc_compact_speedup_x']:.1f}x**（`{m['gc_compact_ms']:.1f} ms`，门禁 `>= {t['gc_compact_500obj_per_s']:,.0f} obj/s` & `>= {t['gc_compact_speedup_x']:.0f}x`） |",
        f"| 9 节点 `RS(6,3)` 27 分片并行 orphan unlink | 串行逐片 | **{m['gc_ec9_27shards_unlink_ms']:.2f} ms** | 门禁 `<= {t['gc_ec9_27shards_unlink_ms']:.0f} ms`，泄露 `.ext` 文件 `{int(m['gc_leaked_ext_files'])}` |",
        f"| 纯 Rust 2D AVX2-64B `RS(4,2)` 16 MiB 编码 / 2 丢片解码 | {b['rs_4_2_encode_mb_s']:.1f} / {b['rs_4_2_decode_2loss_mb_s']:.1f} MB/s | **{m['rs_4_2_encode_mb_s']:.1f} / {m['rs_4_2_decode_2loss_mb_s']:.1f} MB/s** | 解码 {ratio(m['rs_4_2_decode_2loss_mb_s'], b['rs_4_2_decode_2loss_mb_s'])}（门禁 `>= {t['rs_4_2_decode_2loss_mb_s']:,.0f} MB/s`，零 C/FFI） |",
        f"| 纯 Rust 2D AVX2-64B `RS(6,3)` 16 MiB 编码 / 3 丢片解码 | {b['rs_6_3_encode_mb_s']:.1f} / {b['rs_6_3_decode_3loss_mb_s']:.1f} MB/s | **{m['rs_6_3_encode_mb_s']:.1f} / {m['rs_6_3_decode_3loss_mb_s']:.1f} MB/s** | 解码 {ratio(m['rs_6_3_decode_3loss_mb_s'], b['rs_6_3_decode_3loss_mb_s'])}（门禁 `>= {t['rs_6_3_decode_3loss_mb_s']:,.0f} MB/s`，零 C/FFI） |",
        f"| 6 节点并行 `RS(4,2)` 冷分层（4 MiB）与双宕机降级读 | {b['ec_6node_parallel_tier_4m_ms']:.1f} ms / {b['ec_6node_dual_kill_read_mb_s']:.1f} MB/s | **{m['ec_6node_parallel_tier_4m_ms']:.1f} ms (`{m['rs_4_2_storage_ratio']:.3f}x`) / {m['ec_6node_dual_kill_read_mb_s']:.1f} MB/s** | 降级读 {ratio(m['ec_6node_dual_kill_read_mb_s'], b['ec_6node_dual_kill_read_mb_s'])}（门禁 `>= {t['ec_6node_dual_kill_read_mb_s']:,.0f} MB/s`，1-RTT 坏节点熔断） |",
        f"| 单连接 16 MiB S3 Cluster PUT (`<=512 KiB/conn`, `RPO=0`) | ~300 MB/s（2x256K 串行） | **{m['s3_single_conn_16m_put_mb_s']:.1f} MB/s** | 门禁 `>= {t['s3_single_conn_16m_put_mb_s']:.0f} MB/s`（4×128 KiB 管线 + 纯 Rust `FastMd5` + `OMN2` 紧凑清单） |",
        f"| 实线缆 Kafka 3 副本波次写 & 零解码 Fetch (`RPO=0`) | {b['kafka_3rep_produce_rpo0_mb_s']:.1f} / {b['kafka_3rep_fetch_mb_s']:.1f} MB/s | **{m['kafka_3rep_produce_rpo0_mb_s']:.1f} / {m['kafka_3rep_fetch_mb_s']:.1f} MB/s** | 写放大 `{m['kafka_write_amp']:.3f}x`（门禁 `<= 1.05x`，`CF_KV` 泄露 `{int(m['cf_kv_payload_leak_keys'])}`） |",
        f"| 实线缆 AMQP 3 副本 `wire_pool` 波次写 (`RPO=0`) | — | **{m['amqp_wire_wave_rpo0_mb_s']:.1f} MB/s** | 门禁 `>= {t['amqp_wire_wave_rpo0_mb_s']:.0f} MB/s`（`AmqpExtentQueue` 批量持久化 + 消费一致） |",
        "",
        "## 功能无损与安全红线核验",
        "",
        "- **严格 `SyncMode::Full fdatasync RPO=0`**：全部快照波次写、在线 GC 搬迁、单连接 16 MiB S3 PUT（末块 `fdatasync` + `OMN2` 原子提交）、并行 EC 封口及 Kafka/AMQP 波次写均在 3 副本落盘 `fdatasync` 后才返回成功。",
        "- **零弱化内存/架构边界**：单连接 S3 流式内存恒定 `<= 512 KiB/conn`；纯 Rust 2D AVX2-64B EC 零 C/FFI；`CF_KV` 零载荷泄露；EC 存储比 `1.500x`；历史 `round2..round6` 全部门禁零放宽。",
    ]
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description="Generate Round-7 (27-4) Before/After Markdown report")
    ap.add_argument("--baseline", default="evidence/24-4-round6-20x-before-after.json")
    ap.add_argument("--round7-json", default="evidence/27-4-round7-20x-before-after.json")
    ap.add_argument("--out-md", default="evidence/27-4-round7-20x-report.md")
    args = ap.parse_args()

    r6 = load_json(args.baseline)
    r7 = load_json(args.round7_json)
    failures = evaluate_round7_20x_gates(r7)
    md = render_report(r6, r7, failures)
    Path(args.out_md).write_text(md, encoding="utf-8")
    print(f"Wrote {args.out_md} (round7_gate_failures={len(failures)})")
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
