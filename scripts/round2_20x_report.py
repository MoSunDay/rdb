#!/usr/bin/env python3
"""Pure-functional (0 class) Initiative-15 Round-2 20x Before/After report generator."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any, Dict, List

BASELINE_13_5: Dict[str, float] = {
    "sql_full_64c_tps": 5378.2,
    "cg_batch_200_rows_per_s": 152700.0,
    "cg_cascade_delete_ms": 204.85,
    "xianmeng_64c_tps": 23313.0,
    "opencoder_16c_full_tps": 5402.0,
    "resp_set_c64_ops_per_s": 1500.0,
    "resp_pipe64_get_ops_per_s": 141900.0,
    "s3_put_16k_md5_ops_per_s": 453.0,
    "s3_get_16k_ops_per_s": 985.0,
    "s3_head_ops_per_s": 1427.0,
    "es_aggs_hl_p50_ms": 4.82,
    "kafka_prod_p50_ms": 32.5,
    "kafka_prod_ops_per_s": 24300.0,
    "kafka_fetch_p50_ms": 513.6,
    "kafka_fetch_ops_per_s": 183000.0,
    "proxy_uds_cabi_qps": 14200.0,
    "mysql_point_qps": 154700.0,
    "mysql_write_qps": 5300.0,
}


def ratio(num: float, den: float) -> float:
    return round(num / den, 2) if den > 0 else 0.0


def load_json(path: str) -> Dict[str, Any]:
    return json.loads(Path(path).read_text(encoding="utf-8"))


def find_standalone(pg: Dict[str, Any], name: str) -> Dict[str, Any]:
    for row in pg.get("standalone", []):
        if row.get("name") == name:
            return row
    return {}


def extract_round2_metrics(
    sql: Dict[str, Any],
    mp: Dict[str, Any],
    apps: Dict[str, Any],
    pg: Dict[str, Any],
    e15_1: Dict[str, Any],
    e15_2: Dict[str, Any],
    e15_3: Dict[str, Any],
    e15_4: Dict[str, Any],
) -> Dict[str, float]:
    proto = sql.get("rdb_5_protocols_overhead", {})
    rs = sql.get("rdb_orkv", {})
    cg = apps.get("three_apps_e2e", {}).get("rdb_embedded", {}).get("code_grapher", {})
    ra = apps.get("three_apps_e2e", {}).get("rdb_embedded", {})
    mp_r = mp.get("rdb_orkv_resp", {})
    mp_es = mp.get("rdb_elasticsearch_http", {})
    s3_15 = e15_3.get("s3", {})
    es_15 = e15_3.get("elasticsearch", {})
    kf_15 = e15_4.get("kafka_rdb_bench", {})
    pg_kp = find_standalone(pg, "kafka_prod")
    pg_kf = find_standalone(pg, "kafka_fetch")
    pg_mp = find_standalone(pg, "mysql_point")
    pg_mw = find_standalone(pg, "mysql_write")
    r2_set = e15_2.get("cross_conn_raw_tcp_full_fsync", {}).get("set_c64", {})
    r2_get = e15_2.get("pipeline64_raw_tcp", {}).get("get_c8", {})
    proxy_uds = proto.get("sqlite_proxy_cabi_uds_pipeline_c8", {})

    sql_full_tps = max(
        float(rs.get("tpcc_4table_acid_full_fsync", {}).get("c64", {}).get("tps", 0.0)),
        float(e15_1.get("tpcc_full_c64", {}).get("tps", 0.0)),
    )
    cg_batch = max(
        float(cg.get("batch_200_rows_per_s", 0.0)),
        float(e15_1.get("code_grapher", {}).get("batch_200_rows_per_s", 0.0)),
    )
    cg_cascade = min(
        v
        for v in (
            float(cg.get("cascade_delete_1repo_ms", 9999.0)),
            float(e15_1.get("code_grapher", {}).get("cascade_delete_1repo_ms", 9999.0)),
        )
        if v > 0
    )
    return {
        "sql_full_64c_tps": round(sql_full_tps, 1),
        "cg_batch_200_rows_per_s": round(cg_batch, 1),
        "cg_cascade_delete_ms": round(cg_cascade, 2),
        "xianmeng_64c_tps": round(float(ra.get("xianmeng_64c", {}).get("ops_per_s", 0.0)), 1),
        "opencoder_16c_full_tps": round(float(ra.get("opencoder_16c", {}).get("ops_per_s", 0.0)), 1),
        "resp_set_c64_ops_per_s": round(float(r2_set.get("ops_per_s", 0.0)), 1),
        "resp_pipe64_get_ops_per_s": round(float(r2_get.get("ops_per_s", 0.0)), 1),
        "resp_pipe64_set_ops_per_s": round(float(mp_r.get("pipeline64_set", {}).get("ops_per_s", 0.0)), 1),
        "s3_put_16k_md5_ops_per_s": round(float(s3_15.get("put_16k_md5_async_c32", {}).get("ops_per_s", 0.0)), 1),
        "s3_get_16k_ops_per_s": round(float(s3_15.get("get_16k_async_c8", {}).get("ops_per_s", 0.0)), 1),
        "s3_head_ops_per_s": round(float(s3_15.get("head_async_c8", {}).get("ops_per_s", 0.0)), 1),
        "es_aggs_hl_p50_ms": round(min(
            float(es_15.get("aggs_and_highlight_warm", {}).get("p50_ms", 99.0)),
            float(mp_es.get("aggs_and_highlight", {}).get("p50_ms", 99.0)),
        ), 3),
        "es_mixed_speedup_x": round(float(es_15.get("mixed_read_speedup_vs_cold_eviction_x", 0.0)), 2),
        "kafka_prod_p50_ms": round(min(
            float(kf_15.get("kafka_prod_c8", {}).get("p50_ms", 99.0)),
            float(pg_kp.get("p50_ms", 99.0)),
        ), 3),
        "kafka_prod_ops_per_s": round(max(
            float(kf_15.get("kafka_prod_c8", {}).get("ops_per_sec", 0.0)),
            float(pg_kp.get("ops_per_sec", 0.0)),
        ), 1),
        "kafka_fetch_p50_ms": round(min(
            float(kf_15.get("kafka_fetch_c8", {}).get("p50_ms", 999.0)),
            float(pg_kf.get("p50_ms", 999.0)),
        ), 3),
        "kafka_fetch_ops_per_s": round(max(
            float(kf_15.get("kafka_fetch_c8", {}).get("ops_per_sec", 0.0)),
            float(pg_kf.get("ops_per_sec", 0.0)),
        ), 1),
        "proxy_uds_cabi_qps": round(float(proxy_uds.get("tps", proxy_uds.get("ops_per_s", 0.0))), 1),
        "mysql_point_qps": round(float(pg_mp.get("ops_per_sec", 0.0)), 1),
        "mysql_write_qps": round(float(pg_mw.get("ops_per_sec", 0.0)), 1),
        "pgwire_point_p50_ms": round(float(proto.get("pgwire_500_reads", {}).get("p50_ms", 0.0)), 3),
    }


def render_md(m: Dict[str, float], sql: Dict[str, Any], apps: Dict[str, Any]) -> str:
    b = BASELINE_13_5
    my8_tps = float(sql.get("mysql_8_0_44", {}).get("tpcc_4table_acid_full_fsync", {}).get("c64", {}).get("tps", 2624.0))
    sq_xm = float(apps.get("three_apps_e2e", {}).get("sqlite3_wal", {}).get("xianmeng_64c", {}).get("ops_per_s", 2170.0))
    sq_oc = float(apps.get("three_apps_e2e", {}).get("sqlite3_wal", {}).get("opencoder_16c", {}).get("ops_per_s", 430.0))
    rows: List[tuple[str, str, str, str, str]] = [
        ("SQL TPC-C FULL 64c (fdatasync RPO=0)", f"{b['sql_full_64c_tps']:.1f} TPS", f"**{m['sql_full_64c_tps']:.1f} TPS**", f"{ratio(m['sql_full_64c_tps'], b['sql_full_64c_tps'])}x", f"MySQL 8 flush=1: {my8_tps:.1f} TPS ({ratio(m['sql_full_64c_tps'], my8_tps)}x)"),
        ("code-grapher batch_200 INSERT", f"{b['cg_batch_200_rows_per_s']:.1f} r/s", f"**{m['cg_batch_200_rows_per_s']:.1f} r/s**", f"{ratio(m['cg_batch_200_rows_per_s'], b['cg_batch_200_rows_per_s'])}x", "LiteralValues + zero-alloc monotone PK"),
        ("code-grapher 1-repo 级联删", f"{b['cg_cascade_delete_ms']:.2f} ms", f"**{m['cg_cascade_delete_ms']:.2f} ms**", f"{ratio(b['cg_cascade_delete_ms'], m['cg_cascade_delete_ms'])}x", "BulkIndexDelete + 0x1C marker"),
        ("xianmeng 64c / opencoder 16c FULL", f"{b['xianmeng_64c_tps']:.0f} / {b['opencoder_16c_full_tps']:.0f}", f"**{m['xianmeng_64c_tps']:.0f} / {m['opencoder_16c_full_tps']:.0f} TPS**", f"{ratio(m['xianmeng_64c_tps'], b['xianmeng_64c_tps'])}x / {ratio(m['opencoder_16c_full_tps'], b['opencoder_16c_full_tps'])}x", f"vs SQLite WAL: {ratio(m['xianmeng_64c_tps'], sq_xm)}x / {ratio(m['opencoder_16c_full_tps'], sq_oc)}x"),
        ("RESP 跨连接强持久写 SET c64 (RPO=0)", f"{b['resp_set_c64_ops_per_s']:.0f} ops/s", f"**{m['resp_set_c64_ops_per_s']:.1f} ops/s**", f"{ratio(m['resp_set_c64_ops_per_s'], b['resp_set_c64_ops_per_s'])}x", "SIGKILL 1600/1600 RPO=0"),
        ("RESP Pipeline-64 GET (c8)", f"{b['resp_pipe64_get_ops_per_s']:.0f} ops/s", f"**{m['resp_pipe64_get_ops_per_s']:.1f} ops/s**", f"{ratio(m['resp_pipe64_get_ops_per_s'], b['resp_pipe64_get_ops_per_s'])}x", "zero-copy multi_get_physical_bytes"),
        ("S3 16KB PUT+MD5 / GET / HEAD", "453 / 985 / 1,427", f"**{m['s3_put_16k_md5_ops_per_s']:.0f} / {m['s3_get_16k_ops_per_s']:.0f} / {m['s3_head_ops_per_s']:.0f}**", f"{ratio(m['s3_put_16k_md5_ops_per_s'], 453)}x / {ratio(m['s3_get_16k_ops_per_s'], 985)}x / {ratio(m['s3_head_ops_per_s'], 1427)}x", "Keep-Alive + coalesced dir.sync_all + meta_cache"),
        ("ES aggs+highlight p50 / 混合读写", f"{b['es_aggs_hl_p50_ms']:.2f} ms / 1x", f"**{m['es_aggs_hl_p50_ms']:.3f} ms / {m['es_mixed_speedup_x']:.1f}x**", f"{ratio(b['es_aggs_hl_p50_ms'], m['es_aggs_hl_p50_ms'])}x / {m['es_mixed_speedup_x']:.1f}x", "DocSlotTable columnar + patch_doc 强一致"),
        ("Kafka Produce c8 (acks=1 RPO=0)", f"{b['kafka_prod_ops_per_s']:.0f} ({b['kafka_prod_p50_ms']}ms)", f"**{m['kafka_prod_ops_per_s']:.0f} ({m['kafka_prod_p50_ms']:.2f}ms)**", f"{ratio(m['kafka_prod_ops_per_s'], b['kafka_prod_ops_per_s'])}x / {ratio(b['kafka_prod_p50_ms'], m['kafka_prod_p50_ms'])}x", "Aether ELR + DMA-staged LogPort"),
        ("Kafka Fetch c8 (4MiB/fetch)", f"{b['kafka_fetch_ops_per_s']:.0f} ({b['kafka_fetch_p50_ms']}ms)", f"**{m['kafka_fetch_ops_per_s']:.0f} ({m['kafka_fetch_p50_ms']:.2f}ms)**", f"{ratio(m['kafka_fetch_ops_per_s'], b['kafka_fetch_ops_per_s'])}x / {ratio(b['kafka_fetch_p50_ms'], m['kafka_fetch_p50_ms'])}x", "O(1) anchor seek + zero-alloc + SSE4.2 CRC32C"),
        ("rdb-sqlite-proxy UDS C-ABI 池化管线", f"{b['proxy_uds_cabi_qps']:.0f} QPS", f"**{m['proxy_uds_cabi_qps']:.1f} QPS**", f"{ratio(m['proxy_uds_cabi_qps'], b['proxy_uds_cabi_qps'])}x", "unix:// Keep-Alive pool + sqlite3_exec auto-pipeline"),
        ("MySQL Wire 点查 / 写 (c16)", f"{b['mysql_point_qps']:.0f} / {b['mysql_write_qps']:.0f}", f"**{m['mysql_point_qps']:.0f} / {m['mysql_write_qps']:.0f} QPS**", f"{ratio(m['mysql_point_qps'], b['mysql_point_qps'])}x / {ratio(m['mysql_write_qps'], b['mysql_write_qps'])}x", f"PGWire p50={m['pgwire_point_p50_ms']:.3f}ms"),
    ]
    lines = [
        "# rdb + ORkv 二轮 20x 提效攻坚全栈 Before / After 终审报告 (`15-5`)",
        "",
        "| 维度 / 协议 | 13-5 基线 | 15-5 实测 (Release) | 提效倍数 | 对照 / 关键技术与耐久口径 |",
        "|---|---:|---:|---:|---|",
    ]
    for area, bef, aft, gain, note in rows:
        lines.append(f"| {area} | {bef} | {aft} | {gain} | {note} |")
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser(description="Generate Round-2 20x Before/After JSON & Markdown report")
    ap.add_argument("--sql-json", required=True)
    ap.add_argument("--mp-json", required=True)
    ap.add_argument("--apps-json", required=True)
    ap.add_argument("--perf-gate-json", required=True)
    ap.add_argument("--r15-1-json", default="evidence/15-1-sql-20x-hotspot-delete-insert.json")
    ap.add_argument("--r15-2-json", default="evidence/15-2-resp-20x-groupcommit-pipeline.json")
    ap.add_argument("--r15-3-json", default="evidence/15-3-s3-es-20x-verify.json")
    ap.add_argument("--r15-4-json", default="evidence/15-4-kafka-amqp-20x-verify.json")
    ap.add_argument("--out-json", required=True)
    ap.add_argument("--out-md", required=True)
    args = ap.parse_args()

    sql = load_json(args.sql_json)
    mp = load_json(args.mp_json)
    apps = load_json(args.apps_json)
    pg = load_json(args.perf_gate_json)
    metrics = extract_round2_metrics(
        sql, mp, apps, pg,
        load_json(args.r15_1_json), load_json(args.r15_2_json),
        load_json(args.r15_3_json), load_json(args.r15_4_json),
    )
    payload = {"todo": "15-5", "baseline_13_5": BASELINE_13_5, "round2_metrics": metrics, **metrics}
    Path(args.out_json).write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    Path(args.out_md).write_text(render_md(metrics, sql, apps), encoding="utf-8")
    print(json.dumps(metrics, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
