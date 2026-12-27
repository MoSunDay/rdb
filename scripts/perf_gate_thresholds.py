#!/usr/bin/env python3
"""Pure-functional threshold definitions & gate evaluators for scripts/perf_gate.py.

Zero `class` declarations; zero hardcoded secrets.
"""

from __future__ import annotations

from typing import Any, Dict, List, Tuple


STAGE0_BASELINE_AB97C16: Dict[str, Any] = {
    "commit": "ab97c16",
    "note": "Stage-0 baseline (RocksDB + Redis Slot + 16 clients)",
    "mysql_point_qps": 14114.0,
    "mysql_write_qps": 491.0,
    "mysql_mixed_qps": 3918.0,
    "turso_mvcc_point_qps_ref": 305109.4,
    "turso_mvcc_write_qps_ref": 537.7,
}

OPT10_THRESHOLDS: Dict[str, float] = {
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

V5_STORAGE_THRESHOLDS: Dict[str, float] = {
    "lz4_wire_savings_min_pct": 30.0,
    "epoch_fence_reject_min_pct": 100.0,
    "ha5_dual_kill_rpo_zero": 1.0,
    "ha7_dual_kill_rpo_zero": 1.0,
    "orkv_sa_after_gc_max": 2.5,
    "orkv_gc_reclaim_min_pct": 15.0,
    "orkv_cold_restart_2gb_max_ms": 5000.0,
}

GAP13_THRESHOLDS: Dict[str, float] = {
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

ROUND4_20X_THRESHOLDS: Dict[str, float] = {
    "sql_norm_c64_tps": 50000.0,
    "sql_tpcc_full_64c_tps": 26000.0,
    "opencoder_16c_full_tps": 12000.0,
    "cg_batch_200_rows_per_s": 450000.0,
    "xianmeng_64c_tps": 55000.0,
    "hnsw_100k_768d_p50_ms": 0.8,
    "hnsw_100k_768d_recall10": 0.97,
    "hnsw_100k_speedup_vs_simd_bf_x": 15.0,
    "live_es_knn_100k_p50_ms": 1.8,
    "live_resp_vsim_100k_p50_ms": 1.8,
    "resp_pipe64_hset_ops_per_s": 120000.0,
    "resp_pipe64_zadd_ops_per_s": 120000.0,
    "resp_pipe64_lpush_ops_per_s": 120000.0,
    "resp_pipe64_xadd_ops_per_s": 120000.0,
    "resp_c64_hset_ops_per_s": 25000.0,
    "resp_c64_zadd_ops_per_s": 25000.0,
    "resp_c64_xadd_ops_per_s": 25000.0,
    "resp_pubsub_broadcast_msg_per_s": 100000.0,
    "mysql_point_c16_qps": 260000.0,
    "mysql_range_c16_qps": 70000.0,
    "pgwire_500_p50_ms": 0.018,
    "s3_4mb_put_mb_per_s": 900.0,
    "s3_4mb_get_mb_per_s": 1000.0,
    "sql_htap_200k_p50_ms": 3.0,
    "sql_htap_200k_speedup_x": 25.0,
    "ha_semi_sync_write_decay_pct": 5.0,
    "dist_proj_wire_reduction_pct": 60.0,
    "dist_proj_filter_wire_reduction_pct": 60.0,
    "sigkill_zero_loss_all": 1.0,
}


ROUND5_20X_THRESHOLDS: Dict[str, float] = {
    "dist_2pc_3node_c64_tps": 3500.0,
    "dist_scan_wire_reduction_pct": 95.0,
    "cg_repos_list_200k_p50_ms": 0.5,
    "pgwire_point_c16_qps": 280000.0,
    "mysql_write_c32_rpo0_qps": 20000.0,
    "hnsw_100k_par_build_s": 8.0,
    "hnsw_sq8_mem_drop_pct": 65.0,
    "hnsw_sq8_100k_p50_ms": 0.25,
    "hnsw_sq8_100k_recall10": 0.96,
    "live_hybrid_rrf_100k_p50_ms": 1.0,
    "live_es_msearch_c16_subq_s": 800000.0,
    "resp_pipe64_hget_ops_s": 800000.0,
    "resp_pipe64_zscore_ops_s": 800000.0,
    "resp_pipe64_zrange_ops_s": 300000.0,
    "resp_pipe64_lrange_ops_s": 300000.0,
    "resp_pipe64_xrange_ops_s": 300000.0,
    "s3_list_10k_p50_ms": 1.5,
    "s3_multipart_16mb_rpo0_mb_s": 600.0,
    "ha3_semi_sync_coalesced_c64_ops_s": 150000.0,
    "orkv_native_log_coalesced_c64_ops_s": 100000.0,
    "kafka_active_fetch_p99_ms": 15.0,
    "rpo0_and_fence_all_ok": 1.0,
}


def _check_rules(
    prefix: str,
    metrics: Dict[str, Any],
    rules: List[Tuple[str, str, float]],
    require_all: bool,
) -> List[str]:
    failures: List[str] = []
    for key, op, limit in rules:
        if key not in metrics:
            if require_all:
                failures.append(f"{prefix}.{key} missing from metrics JSON")
            continue
        val = float(metrics[key])
        bad = (
            (op == "<=" and val > limit)
            or (op == "<" and val >= limit)
            or (op == ">=" and val < limit)
            or (op == ">" and val <= limit)
        )
        if bad:
            failures.append(f"{prefix}.{key}={val} failed gate {op} {limit}")
    return failures


def evaluate_opt10_gates(metrics: Dict[str, Any]) -> List[str]:
    t = OPT10_THRESHOLDS
    rules = [
        ("count_212k_ms", "<=", t["count_212k_max_ms"]),
        ("wide_scan_mem_drop_pct", ">=", t["wide_scan_mem_drop_min_pct"]),
        ("mget_500pk_speedup_x", ">=", t["mget_500pk_min_speedup_x"]),
        ("join_like_150k_speedup_x", ">=", t["join_like_150k_min_speedup_x"]),
        ("ast_cache_parse_drop_pct", ">=", t["ast_cache_parse_drop_min_pct"]),
        ("write_8way_normal_tps", ">=", t["write_8way_normal_min_tps"]),
        ("hrana_pipeline_speedup_x", ">=", t["hrana_pipeline_min_speedup_x"]),
        ("hrana_p95_drop_pct", ">=", t["hrana_p95_drop_min_pct"]),
        ("migrate_244mb_s", "<=", t["migrate_244mb_max_s"]),
        ("verify_244mb_s", "<=", t["verify_244mb_max_s"]),
        ("amqp_8q_speedup_x", ">=", t["amqp_8q_min_speedup_x"]),
    ]
    return _check_rules("opt10", metrics, rules, require_all=False)


def evaluate_v5_storage_gates(metrics: Dict[str, Any]) -> List[str]:
    t = V5_STORAGE_THRESHOLDS
    rules = [
        ("lz4_wire_savings_pct", ">=", t["lz4_wire_savings_min_pct"]),
        ("epoch_fence_reject_pct", ">=", t["epoch_fence_reject_min_pct"]),
        ("ha5_dual_kill_rpo_zero", ">=", t["ha5_dual_kill_rpo_zero"]),
        ("ha7_dual_kill_rpo_zero", ">=", t["ha7_dual_kill_rpo_zero"]),
        ("orkv_sa_after_gc", "<=", t["orkv_sa_after_gc_max"]),
        ("orkv_gc_reclaim_pct", ">=", t["orkv_gc_reclaim_min_pct"]),
        ("orkv_cold_restart_2gb_ms", "<=", t["orkv_cold_restart_2gb_max_ms"]),
    ]
    return _check_rules("v5_storage", metrics, rules, require_all=False)


def evaluate_gap13_gates(metrics: Dict[str, Any]) -> List[str]:
    t = GAP13_THRESHOLDS
    data = metrics.get("gap13_metrics", metrics)
    rules = [
        ("sql_full_64c_tps", ">=", t["sql_full_64c_min_tps"]),
        ("sql_complex_3way_join_p50_ms", "<=", t["sql_complex_3way_join_max_ms"]),
        ("cg_repos_list_p50_ms", "<=", t["cg_repos_list_max_ms"]),
        ("cg_batch_200_rows_per_s", ">=", t["cg_batch_200_min_rows_per_s"]),
        ("cg_symbols_search_p50_ms", "<=", t["cg_symbols_search_max_ms"]),
        ("resp_pipe16_set_ops_per_s", ">=", t["resp_pipe16_set_min_ops_per_s"]),
        ("resp_pipe64_set_ops_per_s", ">=", t["resp_pipe64_set_min_ops_per_s"]),
        ("resp_pubsub_ops_per_s", ">=", t["resp_pubsub_min_ops_per_s"]),
        ("s3_multipart_ok", ">=", t["s3_multipart_ok"]),
        ("es_bulk_5k_docs_per_s", ">=", t["es_bulk_5k_min_docs_per_s"]),
        ("es_bm25_p50_ms", "<=", t["es_bm25_p50_max_ms"]),
        ("es_knn_p50_ms", "<=", t["es_knn_p50_max_ms"]),
        ("es_hybrid_p50_ms", "<=", t["es_hybrid_p50_max_ms"]),
    ]
    return _check_rules("gap13", data, rules, require_all=True)


def evaluate_round2_20x_gates(data: Dict[str, Any]) -> List[str]:
    ops = {
        "cg_cascade_delete_ms": "<=", "es_aggs_hl_p50_ms": "<=",
        "kafka_prod_p50_ms": "<=", "kafka_fetch_p50_ms": "<=",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND2_20X_THRESHOLDS.items()]
    return _check_rules("round2", data, rules, require_all=True)


def evaluate_round3_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round3_metrics", data)
    ops = {
        "kafka_fetch_c8_p50_ms": "<=", "es_post_bulk_aggs_hl_p50_ms": "<=",
        "cg_cascade_delete_ms": "<=", "proxy_uds_single_step_p50_ms": "<=",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND3_20X_THRESHOLDS.items()]
    return _check_rules("round3", metrics, rules, require_all=True)


def evaluate_round4_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round4_metrics", data)
    ops = {
        "hnsw_100k_768d_p50_ms": "<=",
        "live_es_knn_100k_p50_ms": "<=",
        "live_resp_vsim_100k_p50_ms": "<=",
        "pgwire_500_p50_ms": "<=",
        "sql_htap_200k_p50_ms": "<=",
        "ha_semi_sync_write_decay_pct": "<",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND4_20X_THRESHOLDS.items()]
    return _check_rules("round4", metrics, rules, require_all=True)


def evaluate_round5_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round5_metrics", data)
    ops = {
        "cg_repos_list_200k_p50_ms": "<=",
        "hnsw_100k_par_build_s": "<=",
        "hnsw_sq8_100k_p50_ms": "<=",
        "live_hybrid_rrf_100k_p50_ms": "<=",
        "s3_list_10k_p50_ms": "<=",
        "kafka_active_fetch_p99_ms": "<=",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND5_20X_THRESHOLDS.items()]
    return _check_rules("round5", metrics, rules, require_all=True)


ROUND6_20X_THRESHOLDS: Dict[str, float] = {
    "kafka_3rep_produce_rpo0_mb_s": 300.0,
    "kafka_3rep_fetch_mb_s": 1500.0,
    "kafka_write_amp": 1.05,
    "cf_kv_payload_leak_keys": 0.0,
    "s3_inline_4k_put_c32_ops_s": 8000.0,
    "s3_multipart_16m_put_mb_s": 550.0,
    "s3_list_objects_v2_10k_ms": 5.0,
    "rs_4_2_encode_mb_s": 2000.0,
    "rs_6_3_encode_mb_s": 2000.0,
    "rs_4_2_storage_ratio": 1.50,
    "ec_6node_dual_kill_read_mb_s": 1000.0,
    "round6_all_integrity_ok": 1.0,
}


def evaluate_round6_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round6_metrics", data)
    ops = {
        "kafka_write_amp": "<=",
        "cf_kv_payload_leak_keys": "<=",
        "s3_list_objects_v2_10k_ms": "<=",
        "rs_4_2_storage_ratio": "<=",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND6_20X_THRESHOLDS.items()]
    return _check_rules("round6", metrics, rules, require_all=True)

ROUND7_20X_THRESHOLDS: Dict[str, float] = {
    "snapshot_4m_save_mb_s": 850.0,
    "snapshot_16m_save_mb_s": 1000.0,
    "snapshot_16m_load_mb_s": 1800.0,
    "gc_compact_500obj_per_s": 4000.0,
    "gc_compact_speedup_x": 15.0,
    "gc_ec9_27shards_unlink_ms": 40.0,
    "gc_leaked_ext_files": 0.0,
    "rs_4_2_encode_mb_s": 2500.0,
    "rs_4_2_decode_2loss_mb_s": 2500.0,
    "rs_6_3_encode_mb_s": 2500.0,
    "rs_6_3_decode_3loss_mb_s": 2500.0,
    "ec_6node_parallel_tier_4m_ms": 30.0,
    "rs_4_2_storage_ratio": 1.50,
    "ec_6node_dual_kill_read_mb_s": 1300.0,
    "s3_single_conn_16m_put_mb_s": 450.0,
    "kafka_3rep_produce_rpo0_mb_s": 250.0,
    "kafka_write_amp": 1.05,
    "amqp_wire_wave_rpo0_mb_s": 150.0,
    "cf_kv_payload_leak_keys": 0.0,
    "round7_all_integrity_ok": 1.0,
}


def evaluate_round7_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round7_metrics", data)
    ops = {
        "gc_ec9_27shards_unlink_ms": "<=",
        "gc_leaked_ext_files": "<=",
        "ec_6node_parallel_tier_4m_ms": "<=",
        "rs_4_2_storage_ratio": "<=",
        "kafka_write_amp": "<=",
        "cf_kv_payload_leak_keys": "<=",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND7_20X_THRESHOLDS.items()]
    return _check_rules("round7", metrics, rules, require_all=True)


ROUND8_20X_THRESHOLDS: Dict[str, float] = {
    "s3_delete_objects_1k_keys_per_sec": 10000.0,
    "s3_delete_objects_speedup": 20.0,
    "s3_stream_get_16m_mb_s": 1500.0,
    "s3_stream_get_peak_kib": 512.0,
    "ec_tier_4m_rs42_fused_ms": 13.0,
    "ec_tier_4m_rs42_mb_s": 310.0,
    "ec_tier_space_amp": 1.50,
    "rocksmq_produce_batch_100_items_s": 15000.0,
    "rocksmq_produce_batch_speedup": 20.0,
    "rocksmq_ack_batch_100_items_s": 15000.0,
    "rocksmq_ack_batch_speedup": 20.0,
    "pgwire_ext_pipeline_100_ops_s": 300000.0,
    "pgwire_ext_pipeline_speedup": 20.0,
    "sql_delete_in_500_rows_s": 25000.0,
    "sql_delete_in_500_speedup": 20.0,
    "sql_update_in_500_rows_s": 40000.0,
    "sql_update_in_500_speedup": 20.0,
    "extent_amqp_async_16c_mb_s": 150.0,
    "extent_kafka_async_16c_mb_s": 200.0,
    "cf_kv_payload_leak_bytes": 0.0,
    "round8_all_integrity_ok": 1.0,
}


def evaluate_round8_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round8_metrics", data)
    ops = {
        "s3_stream_get_peak_kib": "<=",
        "ec_tier_4m_rs42_fused_ms": "<=",
        "ec_tier_space_amp": "<=",
        "cf_kv_payload_leak_bytes": "<=",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND8_20X_THRESHOLDS.items()]
    return _check_rules("round8", metrics, rules, require_all=True)
