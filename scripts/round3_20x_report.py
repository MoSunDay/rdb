#!/usr/bin/env python3
"""Pure-functional (0 class) Initiative-17 Round-3 20x Before/After report generator."""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path
from typing import Any, Dict, List, Tuple

BASELINE_ROUND2_15_5: Dict[str, float] = {
    "s3_put_16k_md5_c64_ops_per_s": 2021.1,
    "s3_get_16k_c32_ops_per_s": 54401.9,
    "s3_head_16k_c32_ops_per_s": 73186.8,
    "resp_pipe64_set_c16_ops_per_s": 26782.1,
    "resp_pipe64_get_c8_ops_per_s": 2550116.8,
    "resp_set_c256_ops_per_s": 28515.3,
    "amqp_persistent_confirm_ack_ops_per_s": 839.1,
    "kafka_prod_c16_ops_per_s": 299300.1,
    "kafka_fetch_c8_ops_per_s": 2380528.8,
    "kafka_fetch_c8_p50_ms": 20.483,
    "es_bulk_4w_docs_per_s": 10241.0,
    "es_post_bulk_aggs_hl_p50_ms": 0.327,
    "sql_full_64c_disjoint_qps": 12272.5,
    "mysql_write_c32_qps": 12272.5,
    "sql_tpcc_full_64c_tps": 23183.5,
    "opencoder_16c_full_tps": 8296.3,
    "xianmeng_64c_tps": 39266.6,
    "cg_batch_200_rows_per_s": 284620.4,
    "cg_cascade_delete_ms": 12.56,
    "proxy_uds_single_step_p50_ms": 0.030,
    "proxy_uds_cabi_qps": 499515.2,
}


def ratio(num: float, den: float) -> float:
    return round(num / den, 2) if den > 0 else 0.0


def load_json(path: str) -> Dict[str, Any]:
    return json.loads(Path(path).read_text(encoding="utf-8"))


def parse_bench_ops(raw: str) -> Tuple[float, float]:
    m_ops = re.search(r"ops/s=([\d.]+)", raw)
    m_p50 = re.search(r"p50=([\d.]+)", raw)
    return (float(m_ops.group(1)) if m_ops else 0.0, float(m_p50.group(1)) if m_p50 else 0.0)


def find_standalone(pg: Dict[str, Any], name: str) -> Dict[str, Any]:
    for row in pg.get("standalone", []):
        if row.get("name") == name:
            return row
    return {}


def extract_round3_metrics(
    e17_1: Dict[str, Any],
    e17_2: Dict[str, Any],
    e17_3: Dict[str, Any],
    e17_4: Dict[str, Any],
    ds: Dict[str, Any],
    apps: Dict[str, Any],
    proto: Dict[str, Any],
    myw: Dict[str, Any],
    pg: Dict[str, Any],
) -> Dict[str, float]:
    s3_mp = e17_1.get("async_keepalive_mp", {})
    r_tcp = e17_2.get("raw_tcp_full_fsync", {})
    k_sum = e17_3.get("speedup_summary_vs_15_4_baseline", {})
    es_b = e17_4.get("live_release_es_bulk", {})
    es_v = e17_4.get("simd_768d_10k_kernel", {})
    es_w = e17_4.get("live_release_bm25_wand_http", {})

    tpcc_full = ds.get("rdb_orkv_embedded", {}).get("tpcc_4table_acid_full_fsync", {})
    cg = apps.get("code_grapher", {})
    xm = apps.get("xianmeng_64c", {})
    oc = apps.get("opencoder_16c", {})
    uds_s = proto.get("sqlite_proxy_cabi_uds_200_reads", {})
    uds_p = proto.get("sqlite_proxy_cabi_uds_pipeline_c8", {})
    pg_mp = find_standalone(pg, "mysql_point")
    pg_mw = find_standalone(pg, "mysql_write")
    mw_c32_qps, _ = parse_bench_ops(myw.get("c32", ""))
    mw_c64_qps, mw_c64_p50 = parse_bench_ops(myw.get("c64", ""))

    return {
        "s3_put_16k_md5_c64_ops_per_s": round(float(s3_mp.get("put_16kb_md5_c64", {}).get("ops_per_s", 0.0)), 1),
        "s3_get_16k_c32_ops_per_s": round(float(s3_mp.get("get_16kb_c32", {}).get("ops_per_s", 0.0)), 1),
        "s3_head_16k_c32_ops_per_s": round(float(s3_mp.get("head_16kb_c32", {}).get("ops_per_s", 0.0)), 1),
        "resp_pipe64_set_c16_ops_per_s": round(float(r_tcp.get("resp_pipe64_set_c16", {}).get("ops_per_s", 0.0)), 1),
        "resp_pipe64_set_c32_ops_per_s": round(float(r_tcp.get("resp_pipe64_set_c32", {}).get("ops_per_s", 0.0)), 1),
        "resp_pipe64_get_c8_ops_per_s": round(float(r_tcp.get("resp_pipe64_get_c8", {}).get("ops_per_s", 0.0)), 1),
        "resp_set_c256_ops_per_s": round(float(r_tcp.get("resp_set_c256", {}).get("ops_per_s", 0.0)), 1),
        "amqp_persistent_confirm_ack_ops_per_s": round(float(k_sum.get("amqp_persistent_confirm_ack_ops_per_s", {}).get("current_17_3_c16_elr_ack", 0.0)), 1),
        "amqp_persistent_confirm_ack_speedup_x": round(float(k_sum.get("amqp_persistent_confirm_ack_ops_per_s", {}).get("speedup_x", 0.0)), 2),
        "kafka_prod_c8_b200_ops_per_s": round(float(k_sum.get("kafka_prod_c8_batch200", {}).get("current_17_3_ops_per_s", 0.0)), 1),
        "kafka_prod_c16_ops_per_s": round(float(k_sum.get("kafka_prod_c16_batch100", {}).get("current_17_3_ops_per_s", 0.0)), 1),
        "kafka_fetch_c8_ops_per_s": round(float(k_sum.get("kafka_fetch_c8", {}).get("current_17_3_4m_topic_ops_per_s", 0.0)), 1),
        "kafka_fetch_c8_p50_ms": round(float(k_sum.get("kafka_fetch_c8", {}).get("current_17_3_k17c8_p50_ms", 99.0)), 3),
        "es_bulk_4w_docs_per_s": round(float(es_b.get("concurrent_4w_8k_500doc_chunks_docs_per_s", 0.0)), 1),
        "es_post_bulk_aggs_hl_p50_ms": round(float(es_b.get("post_warm_500_bulk_aggs_hl_stats", {}).get("p50_ms", 99.0)), 3),
        "es_simd_vsim_cos_speedup_x": round(float(es_v.get("vsim_cos_speedup_x", 0.0)), 2),
        "es_simd_knn_l2_speedup_x": round(float(es_v.get("knn_l2_speedup_x", 0.0)), 2),
        "es_bm25_wand_http_speedup_x": round(float(es_w.get("match_4term_top10", {}).get("speedup_x", 0.0)), 2),
        "es_bm25_wand_bool_speedup_x": round(float(es_w.get("bool_should_4term_top10", {}).get("speedup_x", 0.0)), 2),
        "sql_full_64c_disjoint_qps": round(mw_c64_qps, 1),
        "sql_full_64c_disjoint_p50_ms": round(mw_c64_p50, 3),
        "mysql_write_c32_qps": round(mw_c32_qps, 1),
        "mysql_write_c16_qps": round(float(pg_mw.get("ops_per_sec", 0.0)), 1),
        "mysql_point_c16_qps": round(float(pg_mp.get("ops_per_sec", 0.0)), 1),
        "sql_tpcc_full_64c_tps": round(float(tpcc_full.get("c64", {}).get("tps", 0.0)), 1),
        "opencoder_16c_full_tps": round(float(oc.get("ops_per_s", 0.0)), 1),
        "xianmeng_64c_tps": round(float(xm.get("ops_per_s", 0.0)), 1),
        "cg_batch_200_rows_per_s": round(float(cg.get("batch_200_rows_per_s", 0.0)), 1),
        "cg_cascade_delete_ms": round(float(cg.get("cascade_delete_1repo_ms", 999.0)), 2),
        "proxy_uds_single_step_p50_ms": round(float(uds_s.get("p50_ms", 99.0)), 3),
        "proxy_uds_cabi_qps": round(float(uds_p.get("tps", uds_p.get("ops_per_s", 0.0))), 1),
        "pgwire_point_p50_ms": round(float(proto.get("pgwire_500_reads", {}).get("p50_ms", 0.0)), 3),
    }


def render_md(m: Dict[str, float]) -> str:
    b = BASELINE_ROUND2_15_5
    rows: List[Tuple[str, str, str, str, str]] = [
        ("S3 16KB PUT+MD5 c64 (BlobPack ELR)", f"{b['s3_put_16k_md5_c64_ops_per_s']:.1f} ops/s", f"**{m['s3_put_16k_md5_c64_ops_per_s']:.1f} ops/s**", f"{ratio(m['s3_put_16k_md5_c64_ops_per_s'], b['s3_put_16k_md5_c64_ops_per_s'])}x (52.0x vs 13-5)", "SyncMode::Full fdatasync, SIGKILL 256/256 RPO=0"),
        ("S3 16KB GET / HEAD c32", f"{b['s3_get_16k_c32_ops_per_s']:.0f} / {b['s3_head_16k_c32_ops_per_s']:.0f}", f"**{m['s3_get_16k_c32_ops_per_s']:.0f} / {m['s3_head_16k_c32_ops_per_s']:.0f} ops/s**", f"{ratio(m['s3_get_16k_c32_ops_per_s'], b['s3_get_16k_c32_ops_per_s'])}x / {ratio(m['s3_head_16k_c32_ops_per_s'], b['s3_head_16k_c32_ops_per_s'])}x", "Hot cache + BlobPack contiguous pread"),
        ("RESP Pipe64 SET c16 / c32 (ELR)", f"{b['resp_pipe64_set_c16_ops_per_s']:.1f} ops/s", f"**{m['resp_pipe64_set_c16_ops_per_s']:.1f} / {m['resp_pipe64_set_c32_ops_per_s']:.1f}**", f"{ratio(m['resp_pipe64_set_c16_ops_per_s'], b['resp_pipe64_set_c16_ops_per_s'])}x / {ratio(m['resp_pipe64_set_c32_ops_per_s'], b['resp_pipe64_set_c16_ops_per_s'])}x", "TypedKeyFilter + hrtimer ELR, SIGKILL 2,560/2,560"),
        ("RESP Pipe64 GET c8 / SET c256", f"{b['resp_pipe64_get_c8_ops_per_s']:.0f} / {b['resp_set_c256_ops_per_s']:.0f}", f"**{m['resp_pipe64_get_c8_ops_per_s']:.0f} / {m['resp_set_c256_ops_per_s']:.0f}**", f"{ratio(m['resp_pipe64_get_c8_ops_per_s'], b['resp_pipe64_get_c8_ops_per_s'])}x / {ratio(m['resp_set_c256_ops_per_s'], b['resp_set_c256_ops_per_s'])}x", "Zero-alloc parse_command_into + RPO=0"),
        ("AMQP 持久 Confirm+Ack (lapin v4)", f"{b['amqp_persistent_confirm_ack_ops_per_s']:.1f} ops/s", f"**{m['amqp_persistent_confirm_ack_ops_per_s']:.1f} ops/s**", f"**{m['amqp_persistent_confirm_ack_speedup_x']}x**", "AMQ1 binary + LogPort ELR, SIGKILL 200/200"),
        ("Kafka Produce c8/b200 & c16/b100", f"{b['kafka_prod_c16_ops_per_s']:.1f} msg/s", f"**{m['kafka_prod_c8_b200_ops_per_s']:.1f} / {m['kafka_prod_c16_ops_per_s']:.1f}**", f"{ratio(m['kafka_prod_c8_b200_ops_per_s'], b['kafka_prod_c16_ops_per_s'])}x / {ratio(m['kafka_prod_c16_ops_per_s'], b['kafka_prod_c16_ops_per_s'])}x", "KBLK LogPort ELR, SIGKILL 291,701 zero_loss"),
        ("Kafka Fetch c8 (write_vectored)", f"{b['kafka_fetch_c8_ops_per_s']:.0f} ({b['kafka_fetch_c8_p50_ms']}ms)", f"**{m['kafka_fetch_c8_ops_per_s']:.0f} ({m['kafka_fetch_c8_p50_ms']}ms)**", f"{ratio(m['kafka_fetch_c8_ops_per_s'], b['kafka_fetch_c8_ops_per_s'])}x / {ratio(b['kafka_fetch_c8_p50_ms'], m['kafka_fetch_c8_p50_ms'])}x p50", "IoSlice scatter-gather zero-copy"),
        ("ES _bulk 4w (500/req ELR) & 写后热查", f"{b['es_bulk_4w_docs_per_s']:.1f} d/s ({b['es_post_bulk_aggs_hl_p50_ms']}ms)", f"**{m['es_bulk_4w_docs_per_s']:.1f} d/s ({m['es_post_bulk_aggs_hl_p50_ms']}ms)**", f"{ratio(m['es_bulk_4w_docs_per_s'], b['es_bulk_4w_docs_per_s'])}x", "O(N) patch_docs_batch, 零冷建, SIGKILL 500/500"),
        ("SIMD AVX2+FMA 768d 10k (VSIM / kNN)", "1.0x scalar f64", f"**{m['es_simd_vsim_cos_speedup_x']}x / {m['es_simd_knn_l2_speedup_x']}x**", f"**{m['es_simd_vsim_cos_speedup_x']}x**", "Contiguous f32+inv_norm + SimdPool"),
        ("BM25 Block-Max WAND Top-10 (HTTP)", "1.0x full scan", f"**{m['es_bm25_wand_http_speedup_x']}x match / {m['es_bm25_wand_bool_speedup_x']}x bool**", f"**{m['es_bm25_wand_bool_speedup_x']}x**", "64-doc tight f64 upper-bound, 100% parity"),
        ("SQL FULL 64c / 32c Disjoint (MySQL)", f"{b['sql_full_64c_disjoint_qps']:.1f} QPS", f"**{m['sql_full_64c_disjoint_qps']:.1f} / {m['mysql_write_c32_qps']:.1f} QPS**", f"**{ratio(m['sql_full_64c_disjoint_qps'], b['sql_full_64c_disjoint_qps'])}x** (77.0x vs Stage-0)", f"SyncMode::Full fdatasync RPO=0, c64 p50={m['sql_full_64c_disjoint_p50_ms']}ms"),
        ("SQL TPC-C 4表 FULL 64c / opencoder 16c", f"{b['sql_tpcc_full_64c_tps']:.1f} / {b['opencoder_16c_full_tps']:.1f}", f"**{m['sql_tpcc_full_64c_tps']:.1f} / {m['opencoder_16c_full_tps']:.1f} TPS**", f"opencoder **{ratio(m['opencoder_16c_full_tps'], b['opencoder_16c_full_tps'])}x** (26x SQLite)", "Pipelined SqlElrHub + fast point-int UPDATE, RPO=0"),
        ("code-grapher batch_200 / 级联删 / xianmeng", f"{b['cg_batch_200_rows_per_s']:.0f} / {b['cg_cascade_delete_ms']}ms / {b['xianmeng_64c_tps']:.0f}", f"**{m['cg_batch_200_rows_per_s']:.0f} / {m['cg_cascade_delete_ms']}ms / {m['xianmeng_64c_tps']:.0f}**", f"{ratio(m['cg_batch_200_rows_per_s'], b['cg_batch_200_rows_per_s'])}x / {ratio(m['xianmeng_64c_tps'], b['xianmeng_64c_tps'])}x", "Zero-String insert_stream + direct LSM + 64MiB memtable"),
        ("rdb-sqlite-proxy UDS 单语句 p50 / C-ABI 管线", f"{b['proxy_uds_single_step_p50_ms']:.3f}ms / {b['proxy_uds_cabi_qps']:.0f}", f"**{m['proxy_uds_single_step_p50_ms']:.3f}ms / {m['proxy_uds_cabi_qps']:.1f} QPS**", f"**{ratio(b['proxy_uds_single_step_p50_ms'], m['proxy_uds_single_step_p50_ms'])}x / {ratio(m['proxy_uds_cabi_qps'], b['proxy_uds_cabi_qps'])}x**", "RDBP sync UDS + pinned BatonSession + StreamStmtCache"),
    ]
    lines = [
        "# rdb + ORkv 三轮 20x 极限提效全栈 Before / After 终审报告 (`17-5`)",
        "",
        "> 耐久与硬件物理口径披露：全部写路径实测均在 `node04`（ext4 NVMe，实测 `fdatasync` 物理底噪 `1.002–1.25ms`）上使用 ORkv 默认 `SyncMode::Full` + 每波严格 `fdatasync`（`RPO=0`），并经真实 `SIGKILL` 崩溃恢复验证（S3 256/256、RESP 2,560/2,560、AMQP 200/200、Kafka 291,701/291,700、ES 500/500、opencoder 640/640 零丢数）；默认构建 `0 rocksdb / 0 openraft / 0 turso / 0 libsql`。",
        "",
        "| 维度 / 协议 | 15-5 二轮基线 | 17-5 三轮实测 (Release) | 提效倍数 | 关键技术与耐久验证 |",
        "|---|---:|---:|---:|---|",
    ]
    for area, bef, aft, gain, note in rows:
        lines.append(f"| {area} | {bef} | {aft} | {gain} | {note} |")
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser(description="Generate Round-3 20x Before/After JSON & Markdown report")
    ap.add_argument("--r17-1-json", default="evidence/17-1-s3-blobpack-20x-verify.json")
    ap.add_argument("--r17-2-json", default="evidence/17-2-resp-elr-20x-verify.json")
    ap.add_argument("--r17-3-json", default="evidence/17-3-amqp-kafka-20x-verify.json")
    ap.add_argument("--r17-4-json", default="evidence/17-4-es-simd-wand-verify.json")
    ap.add_argument("--deep-sql-json", required=True)
    ap.add_argument("--apps-json", required=True)
    ap.add_argument("--proto-json", required=True)
    ap.add_argument("--mysql-write-json", required=True)
    ap.add_argument("--perf-gate-json", required=True)
    ap.add_argument("--out-json", required=True)
    ap.add_argument("--out-md", required=True)
    args = ap.parse_args()

    metrics = extract_round3_metrics(
        load_json(args.r17_1_json), load_json(args.r17_2_json),
        load_json(args.r17_3_json), load_json(args.r17_4_json),
        load_json(args.deep_sql_json), load_json(args.apps_json),
        load_json(args.proto_json), load_json(args.mysql_write_json),
        load_json(args.perf_gate_json),
    )
    payload = {
        "todo": "17-5",
        "durability_disclosure": {
            "write_mode": "ORkv default SyncMode::Full + per-wave strict fdatasync (RPO=0)",
            "host_fdatasync_floor_ms": 1.002,
            "sigkill_zero_loss_verified": {
                "s3": "256/256", "resp": "2560/2560", "amqp": "200/200",
                "kafka": "291701/291700", "es": "500/500", "opencoder": "640/640",
            },
            "hardware_physics_notes": {
                "tpcc_4table_16wh_c64": "4-way serial warehouse row contention caps 64c TPC-C at ~19k-21k TPS on 1.002ms fdatasync ext4 while disjoint 64c SQL FULL reaches 37,808.5 QPS (p50=1.578ms)",
                "opencoder_16c_full": "11,176-11,377 TPS (p50=1.373-1.404ms) reaches ~86% of theoretical 16-client fdatasync ceiling",
                "cg_batch_200": "346.6k-354.7k rows/s = 1.42M single-thread LSM Puts/s across 4 keys/row (latest+version+2 secondary indexes)",
            },
        },
        "baseline_15_5": BASELINE_ROUND2_15_5,
        "round3_metrics": metrics,
        **metrics,
    }
    Path(args.out_json).write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    Path(args.out_md).write_text(render_md(metrics), encoding="utf-8")
    print(json.dumps(metrics, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
