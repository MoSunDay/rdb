#!/usr/bin/env python3
"""Round-9 (Initiative 33) 20x+ lossless speedup gate thresholds (pure-functional, 0 class).

Split into its own module to keep `perf_gate_thresholds.py` (390L) under 400 lines
and guarantee zero modifications or relaxations to `round2..round8` thresholds.
"""

from __future__ import annotations

from typing import Any, Dict, List

from perf_gate_thresholds import _check_rules

ROUND9_20X_THRESHOLDS: Dict[str, float] = {
    "es_bulk_update_100_docs_s": 25000.0,
    "es_bulk_update_speedup": 30.0,
    "es_bulk_update_text_docs_s": 20000.0,
    "es_mget_500_cold_docs_s": 1000000.0,
    "es_mget_500_cold_speedup": 10.0,
    "es_mget_500_warm_speedup": 10.0,
    "amqp_tx_commit_100_msgs_s": 25000.0,
    "amqp_tx_commit_speedup": 30.0,
    "amqp_nack_dlx_100_msgs_s": 25000.0,
    "amqp_nack_dlx_speedup": 30.0,
    "extent_3node_amqp_tx_msgs_s": 15000.0,
    "extent_3node_amqp_dlx_msgs_s": 10000.0,
    "extent_cf_kv_payload_leak_keys": 0.0,
    "s3_blob_pack_delete_1k_keys_s": 50000.0,
    "s3_blob_pack_delete_speedup": 50.0,
    "hrana_dml_pipeline_100_ops_s": 25000.0,
    "hrana_dml_pipeline_speedup": 25.0,
    "uds_pinned_dml_100_ops_s": 25000.0,
    "pgwire_tcp_dml_100_ops_s": 25000.0,
    "pgwire_tcp_dml_speedup": 25.0,
    "round9_all_integrity_ok": 1.0,
}


def evaluate_round9_20x_gates(data: Dict[str, Any]) -> List[str]:
    metrics = data.get("round9_metrics", data)
    ops = {
        "extent_cf_kv_payload_leak_keys": "<=",
    }
    rules = [(k, ops.get(k, ">="), v) for k, v in ROUND9_20X_THRESHOLDS.items()]
    return _check_rules("round9", metrics, rules, require_all=True)
