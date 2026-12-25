"""Pure-functional (0 class) Markdown report renderer for 12-1 deep SQL benchmarks."""


def fmt_cell(d):
    if not isinstance(d, dict) or "tps" not in d:
        return "-"
    return f"{d['tps']:.1f} TPS (p50 {d['p50_ms']}ms / p99 {d['p99_ms']}ms / err {d['errors']})"


def fmt_lat(d):
    if not isinstance(d, dict) or "p50_ms" not in d:
        return "-"
    return f"p50 **{d['p50_ms']}ms** / p95 {d['p95_ms']}ms / p99 {d['p99_ms']}ms / p99.9 {d['p999_ms']}ms"


def render_markdown_report(r):
    lines = [
        "# 12-1 · SQL 深度硬核横评报告（rdb ORkv vs MySQL 8.0.44 vs SQLite 3.37.2 WAL vs Turso MVCC）",
        "",
        f"- **测试硬件**：{r['host_hardware']['cpu']}，{r['host_hardware']['ram_gib']} GiB RAM（全隔离 `/tmp` 实例，零触碰现网）",
        "- **严格持久化口径披露**：",
    ]
    for k, v in r["sync_disclosure"].items():
        lines.append(f"  - `{k}`: {v}")
    lines += [
        "",
        "## 1. TPC-C 4 表跨行 ACID 事务（New-Order + Payment，1 / 8 / 32 / 64 并发）",
        "",
        "| 引擎与同步级别 | c1 | c8 | c32 | c64 |",
        "|---|---|---|---|---|",
    ]
    rows_tpcc = [
        ("rdb ORkv (FULL fsync)", r["rdb_orkv"]["tpcc_4table_acid_full_fsync"]),
        ("MySQL 8.0.44 (flush=1 FULL)", r["mysql_8_0_44"]["tpcc_4table_acid_full_fsync"]),
        ("SQLite 3.37.2 WAL (FULL)", r["sqlite_3_37_2_wal"]["full"]["tpcc_4table_acid"]),
        ("rdb ORkv (NORMAL periodic)", r["rdb_orkv"]["tpcc_4table_acid_normal_periodic"]),
        ("MySQL 8.0.44 (flush=2 NORMAL)", r["mysql_8_0_44"]["tpcc_4table_acid_normal_flush2"]),
        ("SQLite 3.37.2 WAL (NORMAL)", r["sqlite_3_37_2_wal"]["normal"]["tpcc_4table_acid"]),
        ("Turso 0.9 MVCC", r["turso_mvcc"].get("tpcc_4table_acid", {})),
    ]
    for name, d in rows_tpcc:
        lines.append(f"| {name} | {fmt_cell(d.get('c1'))} | {fmt_cell(d.get('c8'))} | {fmt_cell(d.get('c32'))} | {fmt_cell(d.get('c64'))} |")

    lines += [
        "",
        "## 2. 复杂分析混合 SQL（3-way JOIN + GROUP BY + HAVING + CTE + 子查询）与 JSON1 / 复合索引",
        "",
        "| 引擎 | 3-way JOIN + CTE + 子查询 | JSON_EXTRACT + GROUP BY | 复合覆盖索引范围扫描 |",
        "|---|---|---|---|",
        f"| rdb ORkv | {fmt_lat(r['rdb_orkv']['complex_3way_join_cte_subquery'])} | {fmt_lat(r['rdb_orkv']['json1_and_composite_index']['json_extract_group_by'])} | {fmt_lat(r['rdb_orkv']['json1_and_composite_index']['composite_index_range'])} |",
        f"| MySQL 8.0.44 | {fmt_lat(r['mysql_8_0_44']['queries']['complex_3way_join_cte_subquery'])} | {fmt_lat(r['mysql_8_0_44']['queries']['json_extract_group_by'])} | {fmt_lat(r['mysql_8_0_44']['queries']['composite_index_range'])} |",
        f"| SQLite 3.37.2 WAL | {fmt_lat(r['sqlite_3_37_2_wal']['normal']['complex_3way_join_cte_subquery'])} | {fmt_lat(r['sqlite_3_37_2_wal']['normal']['json_extract_group_by'])} | {fmt_lat(r['sqlite_3_37_2_wal']['normal']['composite_index_range'])} |",
        f"| Turso 0.9 MVCC | {fmt_lat(r['turso_mvcc'].get('complex_3way_join_cte_subquery'))} | {fmt_lat(r['turso_mvcc'].get('json1_extract_group_by'))} | {fmt_lat(r['turso_mvcc'].get('composite_index_range'))} |",
        "",
        "## 3. HTAP 同数据集对比：rdb Row 引擎 vs ORkv Columnar AVX2 引擎",
        "",
        "| 数据规模 | rdb Row 扫描聚合 | ORkv Columnar AVX2 聚合 | Columnar 加速比 |",
        "|---|---|---|---|",
    ]
    for label, key in (("200,000 行", "rows_200k"), ("500,000 行", "rows_500k")):
        h = r["htap_row_vs_columnar"][key]
        lines.append(
            f"| {label} | {fmt_lat(h['row_engine']['stats'])} (RSS +{h['row_engine']['rss_delta_mib']} MiB) | "
            f"{fmt_lat(h['columnar_avx2']['stats'])} (AVX2={h['columnar_avx2']['avx2_used']}, RSS +{h['columnar_avx2']['rss_delta_mib']} MiB) | **{h['columnar_speedup_x']}x** |"
        )

    lines += [
        "",
        "## 4. rdb 五大 SQL 接入面协议开销横向拆解（同表主键点查）",
        "",
        "| 接入协议面 | QPS | 延迟分布 (P50 / P95 / P99 / P99.9) |",
        "|---|---|---|",
    ]
    p = r["rdb_5_protocols_overhead"]
    for label, key in (
        ("rdb::embedded (进程内直调)", "embedded_direct_500_reads"),
        ("MySQL Wire (P+5 TCP)", "mysql_wire_500_reads"),
        ("PGWire v3 (P+12 TCP)", "pgwire_500_reads"),
        ("Hrana HTTP/1.1 Keep-Alive (P+11)", "hrana_keepalive_500_reads"),
        ("Hrana Pipeline (10 stmt / RTT)", "hrana_pipeline10_per_stmt"),
        ("rdb-sqlite-proxy C-ABI (ctypes -> Server)", "sqlite_proxy_cabi_200_reads"),
    ):
        d = p[key]
        lines.append(f"| {label} | **{d['tps']:.1f}** | {fmt_lat(d)} |")
    lines.append("")
    return "\n".join(lines)
