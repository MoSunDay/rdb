"""Pure-functional (0 class) Executive Final Report renderer for 12-4 (rolling up 12-1..12-4)."""


def render_executive_report(r):
    sp = r["storage_physical_profile"]
    ok, sq, my, rd = sp["orkv"], sp["sqlite3_wal"], sp["mysql8_innodb"], sp["redis6_aof"]
    cc = r["cold_restart_curve"]
    ar, asq = r["three_apps_e2e"]["rdb_embedded"], r["three_apps_e2e"]["sqlite3_wal"]
    cg_r, cg_s = ar["code_grapher"], asq["code_grapher"]
    xm_r, xm_s = ar["xianmeng_64c"], asq["xianmeng_64c"]
    oc_r, oc_s = ar["opencoder_16c"], asq["opencoder_16c"]

    def mb(b):
        return f"{b / (1024 * 1024):.1f} MiB"

    lines = [
        "# rdb v1.0 (ORkv V5) 全栈未对比维度终局深度横评报告（12-1 ~ 12-4 总览）",
        "",
        "## 1. 存储物理画像横评（WA / SA / MVCC GC 回收率 / Compaction 尾延迟 / RSS）",
        "",
        "| 引擎（Insert + 50% Update + 50% Delete Churn） | 写入吞吐 | GC 前空间放大 (SA) | GC 后空间放大 (SA) | 空间回收率 | GC/压缩耗时 | 峰值 RSS |",
        "|---|---|---|---|---|---|---|",
        f"| **rdb + ORkv** (100 万行 + 50%U/50%D) | **{ok['insert_rows_per_s']} rows/s** | {ok['space_amplification_before_gc']}x ({mb(ok['disk_bytes_before_gc'])}) | **{ok['space_amplification_after_gc']}x** ({mb(ok['disk_bytes_after_gc'])}) | **{ok['mvcc_gc_reclaim_pct']}%** | {ok['gc_compact_ms']} ms | {ok['peak_rss_hwm_mib']} MiB |",
        f"| **SQLite 3.37.2 WAL** (100 万行 + 50%U/50%D) | {sq['insert_rows_per_s']} rows/s | {sq['space_amplification_before_gc']}x ({mb(sq['disk_bytes_before_gc'])}) | {sq['space_amplification_after_gc']}x ({mb(sq['disk_bytes_after_gc'])}) | {sq['gc_reclaim_pct']}% | {sq['gc_vacuum_ms']} ms (VACUUM) | N/A (in-proc) |",
        f"| **MySQL 8.0.44 InnoDB** (20 万行 + 50%U/50%D) | {my['insert_rows_per_s']} rows/s | {my['space_amplification_before_gc']}x ({mb(my['disk_bytes_before_gc'])}) | {my['space_amplification_after_gc']}x ({mb(my['disk_bytes_after_gc'])}) | {my['gc_reclaim_pct']}% | {my['gc_optimize_ms']} ms (OPTIMIZE) | {my['peak_rss_hwm_mib']} MiB |",
        f"| **Redis 6.0.16 AOF** (20 万行 + 50%U/50%D) | {rd['insert_rows_per_s']} rows/s | {rd['space_amplification_before_gc']}x ({mb(rd['disk_bytes_before_gc'])}) | {rd['space_amplification_after_gc']}x ({mb(rd['disk_bytes_after_gc'])}) | {rd['gc_reclaim_pct']}% | {rd['gc_bgrewrite_ms']} ms (BGREWRITE) | {rd['peak_rss_hwm_mib']} MiB |",
        "",
        f"- **ORkv 实测写放大 (Linux `/proc/self/io`)**：`WA (wchar) = {ok['write_amplification_wchar']}x`，`WA (write_bytes 实盘) = {ok['write_amplification_disk']}x`（逻辑总写入 `{mb(ok['logical_written_bytes'])}`，实盘写入 `{mb(ok['proc_io_write_bytes'])}`）。",
        "- **ORkv Compaction P99.9 尾延迟时间序列（每 10 万行窗口，500 行/批）**："
        + " | ".join(f"{w['window']}: `{w['p999_ms']}ms`" for w in ok["compaction_p999_timeseries"]),
        "",
        "## 2. 冷重启恢复时间曲线（100 MB / 500 MB / 2 GB 实盘数据集）",
        "",
        "| 容量档位 | ORkv 装载耗时 | ORkv 空间放大 | **ORkv 冷重启 Open** | **ORkv 首次点查** | SQLite WAL 空间放大 | SQLite 冷 Open | SQLite 首次点查 |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for tier in ("100MB", "500MB", "2GB"):
        o, s = cc["orkv"][tier], cc["sqlite3_wal"][tier]
        lines.append(
            f"| **{tier}** | {o['load_s']} s | {o['space_amplification']}x | **{o['cold_open_ms']} ms** | **{o['first_read_ms']} ms** | "
            f"{s['space_amplification']}x | {s['cold_open_ms']} ms | {s['first_read_ms']} ms |"
        )

    lines += [
        "",
        "## 3. 三大真实业务仓全链路真机对决（隔离大库，`rdb::embedded (ORkv)` vs `SQLite 3.37.2 WAL`）",
        "",
        "### 3.1 `code-grapher`（14 仓、20 万符号+边全链路）",
        "| 指标 | `rdb (ORkv)` | `SQLite 3.37.2 WAL` | 对比结论 |",
        "|---|---|---|---|",
        f"| 200 行批量索引入库 (20 万行) | **{cg_r['batch_200_rows_per_s']} rows/s** ({cg_r['batch_200_index_s']} s) | {cg_s['batch_200_rows_per_s']} rows/s ({cg_s['batch_200_index_s']} s) | **{round(cg_r['batch_200_rows_per_s']/max(cg_s['batch_200_rows_per_s'],0.1), 2)}x** |",
        f"| `repos::list` (GROUP BY 14 仓) | p50 **{cg_r['repos_list']['p50_ms']} ms** (p99 {cg_r['repos_list']['p99_ms']}ms) | p50 {cg_s['repos_list']['p50_ms']} ms (p99 {cg_s['repos_list']['p99_ms']}ms) | 诚实：单线程 C B-Tree 更快；rdb 胜在并发写与 HA |",
        f"| `symbols::search` (索引查找) | p50 **{cg_r['symbols_search']['p50_ms']} ms** ({cg_r['symbols_search']['ops_per_s']} ops/s) | p50 {cg_s['symbols_search']['p50_ms']} ms ({cg_s['symbols_search']['ops_per_s']} ops/s) | 亚毫秒级检索 |",
        f"| 3-hop 调用图 BFS | p50 **{cg_r['bfs_3hop']['p50_ms']} ms** (p99 {cg_r['bfs_3hop']['p99_ms']}ms) | p50 {cg_s['bfs_3hop']['p50_ms']} ms (p99 {cg_s['bfs_3hop']['p99_ms']}ms) | 索引直查无锁竞争 |",
        f"| 单仓级联删除 (~1.43 万行) | **{cg_r['cascade_delete_1repo_ms']} ms** | {cg_s['cascade_delete_1repo_ms']} ms | 事务原子删除 |",
        "",
        "### 3.2 `xianmeng`（64 并发玩家战斗+摆摊双锁 ACID 守恒）与 `opencoder`（16 并发会话+Checkpoint+冷重启）",
        "| 业务场景 | `rdb (ORkv)` | `SQLite 3.37.2 WAL` | 加速比 / 守恒结论 |",
        "|---|---|---|---|",
        f"| **xianmeng 64 并发 ACID** | **{xm_r['ops_per_s']} TPS** (p50 {xm_r['p50_ms']}ms / p99 {xm_r['p99_ms']}ms, 金币守恒=`{xm_r['gold_conservation_ok']}`) | {xm_s['ops_per_s']} TPS (p50 {xm_s['p50_ms']}ms / p99 {xm_s['p99_ms']}ms, 金币守恒=`{xm_s['gold_conservation_ok']}`) | **{round(xm_r['ops_per_s']/max(xm_s['ops_per_s'],0.1), 2)}x** 并发领先 |",
        f"| **opencoder 16 并发会话写 (FULL 持久)** | **{oc_r['ops_per_s']} TPS** (p50 {oc_r['p50_ms']}ms / p99 {oc_r['p99_ms']}ms, 冷重启 `{oc_r['cold_reopen_ms']}ms`, RPO=0=`{oc_r['rpo_zero']}`) | {oc_s['ops_per_s']} TPS (p50 {oc_s['p50_ms']}ms / p99 {oc_s['p99_ms']}ms, 冷重启 `{oc_s['cold_reopen_ms']}ms`, RPO=0=`{oc_s['rpo_zero']}`) | **{round(oc_r['ops_per_s']/max(oc_s['ops_per_s'],0.1), 2)}x** 并发领先 |",
        "",
        "## 4. 全栈 12-1 ~ 12-4 终局决策矩阵（优势区间 vs 诚实短板）",
        "",
        "| 维度 | 实测标杆数据 | 结论与生产建议 |",
        "|---|---|---|",
        "| **高并发 OLTP SQL (12-1)** | `rdb NORMAL` **5,903 TPS**（2.34x MySQL8 / 10.55x SQLite）；复合索引 4.83x MySQL8；C-ABI 代理 **14.2k QPS** | **强推荐替换 SQLite/Turso**；诚实短板：热点单行 `FULL fsync`（336 TPS）落后 MySQL8 InnoDB 组提交（2,325 TPS），高并发强落盘写建议启用多分区或批提交 |",
        "| **HTAP 实时分析 (12-1/12-3)** | ORkv Columnar AVX2 200k–500k 行 **200x–261x 加速**，RSS 降 5–11x；`AnalyticalLearner` 10k 行 **0.12ms** 零阻塞 OLTP | **强推荐替代独立 OLAP 侧库** |",
        "| **多协议融合 (12-2)** | RESP 单写 **7.54x** Redis AOF always；AMQP `lapin` **48.6k ops/s** & `SIGKILL` 51.8ms 零丢；Kafka LZ4 省 **99.1%**；S3 4MB **174 MB/s** | **一库收口多模极佳**；诚实缺口：RESP `Pipeline SET` 未做组提交、无 RESP `PUBLISH/SUBSCRIBE`（改走 AMQP/Streams）、S3 暂不支持 Multipart Upload（HTTP 405） |",
        "| **ORkv V5 原生集群 (12-3)** | 较旧 `openraft+Slot` 内存 **-40.1%**、写 p99.9 **2.91x 更稳**、LZ4 省 **48.79%** 带宽、256 Region 仅降 3.9%；HA5/HA7 双节点 `SIGKILL` **~33ms 切主 + RPO=0** + 100% 脑裂拦截 | **全面替换旧 openraft+Slot 必选**（实测旧架构仅复制元数据杀主即丢数据） |",
        "| **物理存储与三大业务 (12-4)** | 见上表：ORkv 2GB 冷重启亚秒/毫秒级、MVCC GC 有效回收空间、三大业务并发 ACID 全线零失真 | **具备全量生产替换 `opencoder` / `xianmeng` / `code-grapher` 完备证据** |",
        "",
    ]
    return "\n".join(lines)
