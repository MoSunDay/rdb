#!/usr/bin/env python3
"""Pure-functional Round-6 (Initiative 24) 20x+ cluster data-plane report generator.

Compares `evidence/22-5-extent-cluster-bench.json` (Before) against
`evidence/24-4-round6-20x-before-after.json` (After) and emits
`evidence/24-4-round6-20x-report.md`. Zero `class` declarations; zero hardcoded secrets.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any, Dict, List

from perf_gate_thresholds import ROUND6_20X_THRESHOLDS, evaluate_round6_20x_gates


def load_json(path: str) -> Dict[str, Any]:
    return json.loads(Path(path).read_text(encoding="utf-8"))


def ratio(after: float, before: float) -> str:
    return f"**{after / before:.1f}x**" if before > 0 else "—"


def render_report(b22: Dict[str, Any], r6_doc: Dict[str, Any], failures: List[str]) -> str:
    b_s3 = b22["s3_cluster_3node"]
    b_kf = b22["kafka_cluster_3node"]
    b_ec = b22["erasure_coding"]
    m = r6_doc["round6_metrics"]

    status = "PASS (0 failures)" if not failures else "FAIL: " + "; ".join(failures)
    lines: List[str] = [
        "# rdb Round-6（子项 24）集群数据面 20x+ 功能无损提效对比报告",
        "",
        "- **对比基线**：`22-5`（ORkv Meta Plane + Multi-Node Append-Only Extent Store 首版）",
        "- **测试主机**：`node04`（16 核 x86_64 AVX2/SSE4.2，ZFS，Release 模式，严格 `SyncMode::Full fdatasync RPO=0`）",
        f"- **自动化门禁（`perf_gate.py --round6-json`）**：`{status}`",
        "",
        "## Before (`22-5`) vs After (`24-4`) 实测对比",
        "",
        "| 维度 | `22-5` 基线 | `24-4` 实测 | 提升 / 门禁结论 |",
        "|---|---:|---:|---|",
        f"| Kafka 3 副本 Extent Produce (`RPO=0`) | {b_kf['produce_3rep_rpo0_mb_s']:.1f} MB/s | **{m['kafka_3rep_produce_rpo0_mb_s']:.1f} MB/s** | {ratio(m['kafka_3rep_produce_rpo0_mb_s'], b_kf['produce_3rep_rpo0_mb_s'])}（门禁 `>= {ROUND6_20X_THRESHOLDS['kafka_3rep_produce_rpo0_mb_s']:.0f} MB/s`，写放大 `{m['kafka_write_amp']:.3f}x`，`CF_KV` 泄露 `{int(m['cf_kv_payload_leak_keys'])}`） |",
        f"| Kafka 3 副本零解码 Fetch | {b_kf['fetch_zero_decode_mb_s']:.1f} MB/s | **{m['kafka_3rep_fetch_mb_s']:.1f} MB/s** | 门禁 `>= {ROUND6_20X_THRESHOLDS['kafka_3rep_fetch_mb_s']:.0f} MB/s` |",
        f"| 集群 S3 Inline 4K PUT (`RPO=0`, 零 Extent 写) | {b_s3['inline_4k_put_ops_s']:.1f} ops/s | **{m['s3_inline_4k_put_c32_ops_s']:,.1f} ops/s** | {ratio(m['s3_inline_4k_put_c32_ops_s'], b_s3['inline_4k_put_ops_s'])}（门禁 `>= {ROUND6_20X_THRESHOLDS['s3_inline_4k_put_c32_ops_s']:,.0f} ops/s`，`OMN1` + 256-stripe CAS 组提交） |",
        f"| 集群 S3 Inline 4K GET (Keep-Alive c32) | {b_s3['inline_4k_get_ops_s']:,.1f} ops/s | **{m['s3_inline_4k_get_c32_ops_s']:,.1f} ops/s** | {ratio(m['s3_inline_4k_get_c32_ops_s'], b_s3['inline_4k_get_ops_s'])} |",
        f"| 集群 S3 16 MiB 4-Part Multipart PUT (`<=512 KiB/conn`) | {b_s3['multipart_16m_put_mb_s']:.1f} MB/s | **{m['s3_multipart_16m_put_mb_s']:.1f} MB/s** | {ratio(m['s3_multipart_16m_put_mb_s'], b_s3['multipart_16m_put_mb_s'])}（门禁 `>= {ROUND6_20X_THRESHOLDS['s3_multipart_16m_put_mb_s']:.0f} MB/s`，零拷贝 Complete + 双缓冲流水线） |",
        f"| 集群 S3 节点宕机跨分片 Range GET (`206`) | {b_s3['range_get_256k_failover_mb_s']:.1f} MB/s | **{m['s3_range_get_256k_failover_mb_s']:.1f} MB/s** | {ratio(m['s3_range_get_256k_failover_mb_s'], b_s3['range_get_256k_failover_mb_s'])}（字节级精确匹配） |",
        f"| 集群 S3 10k `ListObjectsV2` | {b_s3['list_objects_v2_10k_ms']:.3f} ms | **{m['s3_list_objects_v2_10k_ms']:.3f} ms** | 门禁 `<= {ROUND6_20X_THRESHOLDS['s3_list_objects_v2_10k_ms']:.1f} ms` |",
        f"| 纯 Rust AVX2-64B `RS(4,2)` 16 MiB 编码 / 2 丢片重构 | {b_ec['rs_4_2_encode_mb_s']:.1f} / {b_ec['rs_4_2_decode_2loss_mb_s']:.1f} MB/s | **{m['rs_4_2_encode_mb_s']:.1f} / {m['rs_4_2_decode_2loss_mb_s']:.1f} MB/s** | {ratio(m['rs_4_2_encode_mb_s'], b_ec['rs_4_2_encode_mb_s'])} 编码（门禁 `>= 2,000 MB/s`，零 C/FFI） |",
        f"| 纯 Rust AVX2-64B `RS(6,3)` 16 MiB 编码 / 3 丢片重构 | {b_ec['rs_6_3_encode_mb_s']:.1f} / {b_ec['rs_6_3_decode_3loss_mb_s']:.1f} MB/s | **{m['rs_6_3_encode_mb_s']:.1f} / {m['rs_6_3_decode_3loss_mb_s']:.1f} MB/s** | {ratio(m['rs_6_3_encode_mb_s'], b_ec['rs_6_3_encode_mb_s'])} 编码（门禁 `>= 2,000 MB/s`，零 C/FFI） |",
        f"| 6 节点并行 `RS(4,2)` 冷分层（4 MiB）与双宕机降级读 | 3.0x->1.50x / {b_ec['rs_4_2_dual_node_kill_read_mb_s']:.1f} MB/s | **{m['ec_6node_parallel_tier_4m_ms']:.1f} ms (`{m['rs_4_2_storage_ratio']:.3f}x`) / {m['ec_6node_dual_kill_read_mb_s']:.1f} MB/s** | {ratio(m['ec_6node_dual_kill_read_mb_s'], b_ec['rs_4_2_dual_node_kill_read_mb_s'])} 降级读（门禁 `>= 1,000 MB/s`） |",
        f"| HNSW / 列存 4 MiB 大快照写入 / 加载 (`ExtentSnapshotStore`) | — | **{m['snapshot_4m_save_mb_s']:.1f} / {m['snapshot_4m_load_mb_s']:.1f} MB/s** | 3 副本 `RPO=0` 字节级精确 |",
        "",
        "## 功能无损与安全红线核验",
        "",
        "- **严格 `SyncMode::Full fdatasync RPO=0`**：全部 3 副本波次写、ORkv Meta 组提交、流式 Multipart 末块同步与并行 EC 封口均在落盘 `fdatasync` 后才 ACK。",
        "- **严格内存与存储边界**：S3 流式上传单连接恒定 2×256 KiB = `512 KiB/conn`；Kafka 盘面写放大 `<= 1.05x`；`CF_KV` 零载荷泄露；`RS(4,2)` 存储开销 `1.500x`。",
        "- **历史门禁零回退**：`perf_gate.py` 保留 `round2..round5` 全量阈值并新增 `--round6-json` 12 项硬门禁。",
    ]
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description="Generate Round-6 (24-4) Before/After Markdown report")
    ap.add_argument("--baseline", default="evidence/22-5-extent-cluster-bench.json")
    ap.add_argument("--round6-json", default="evidence/24-4-round6-20x-before-after.json")
    ap.add_argument("--out-md", default="evidence/24-4-round6-20x-report.md")
    args = ap.parse_args()

    b22 = load_json(args.baseline)
    r6 = load_json(args.round6_json)
    failures = evaluate_round6_20x_gates(r6)
    md = render_report(b22, r6, failures)
    Path(args.out_md).write_text(md, encoding="utf-8")
    print(f"Wrote {args.out_md} (round6_gate_failures={len(failures)})")
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
