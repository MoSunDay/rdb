"""Pure-functional (0 class) Markdown report renderer for 12-3 cluster comparison."""


def render_cluster_report(r):
    def fmt(st):
        return f"**{st['ops_per_s']}** ops/s (p50 {st['p50_ms']}ms / p99 {st['p99_ms']}ms / p99.9 {st['p999_ms']}ms)"

    ag = r["arch_generation_processes"]
    sn, leg, v5 = ag["single_node_orkv"], ag["legacy_openraft_slot_ha3"], ag["orkv_v5_native_ha3"]
    v5m = r["orkv_v5_deep_matrix"]
    lines = [
        "# 12-3 · 集群规模、多 Region、WAN 延迟与混沌深度横评报告",
        "",
        "## 1. 架构代际真机进程头对头对比（单节点 vs 旧 `openraft+Slot` 3 节点 vs 新 ORkv V5 `NativeCluster` HA3）",
        "",
        "| 指标（RESP 256B 实测） | 单节点 ORkv (`LocalBypass`) | 旧 `openraft + 16384 Slot` (3 节点) | 新 ORkv V5 `NativeCluster` (HA3) |",
        "|---|---|---|---|",
        f"| 写吞吐与尾延迟 | {fmt(sn['write'])} | {fmt(leg['write'])} | {fmt(v5['write'])} |",
        f"| 读吞吐与尾延迟 | {fmt(sn['read'])} | {fmt(leg['read'])} | {fmt(v5['read'])} |",
        f"| 总常驻内存 (VmRSS) | **{sn['total_rss_mib']} MiB** | {leg['total_rss_mib']} MiB | **{v5['total_rss_mib']} MiB** |",
        f"| Leader `SIGKILL` 切主 RTO | N/A | `{leg['sigkill_leader_failover']['rto_ms']} ms` (RPO=0: `{leg['sigkill_leader_failover']['rpo_zero']}`) | **`{v5['sigkill_failover']['rto_ms']} ms`** (RPO=0: `{v5['sigkill_failover']['rpo_zero']}`) |",
        "",
        "## 2. 节点规模扩展（HA1 / HA3 / HA5 / HA7）与多 Region + LZ4 压缩",
        "",
        "### 2.1 节点规模扩展（ORkv V5 Engine 层实测）",
        "",
        "| 规模 | 复制模式 | 写吞吐与延迟 | `FlatLeaseTable` 0-RTT 读 | TCP Lanes |",
        "|---|---|---|---|---|",
    ]
    for k, lbl in [
        ("standalone_1n", "1 节点 Standalone"),
        ("ha3_3n", "HA3 (3 节点)"),
        ("ha5_5n", "HA5 (5 节点)"),
        ("ha7_7n", "HA7 (7 节点)"),
    ]:
        x = v5m["scale_ha1357"][k]
        lines.append(f"| {lbl} | `{x['repl_mode']}` | {fmt(x['write'])} | {fmt(x['lease_read'])} | {x['transport_lanes']} |")

    lines += [
        "",
        "### 2.2 Multi-Region 分片扩展（1 / 16 / 64 / 256）与 LZ4 vs 无压缩线带宽",
        "",
        "| 配置 | 活跃路由 Region | LZ4 | 线带宽节省 | 写吞吐与延迟 | 0-RTT 读吞吐 |",
        "|---|---|---|---|---|---|",
    ]
    for k, lbl in [
        ("regions_1_lz4", "1 Region (LZ4)"),
        ("regions_16_lz4", "16 Regions (LZ4)"),
        ("regions_64_lz4", "64 Regions (LZ4)"),
        ("regions_256_lz4", "256 Regions (LZ4)"),
        ("regions_64_raw_no_lz4", "64 Regions (无压缩 Raw)"),
    ]:
        x = v5m["multiregion_and_lz4"][k]
        lines.append(
            f"| {lbl} | {x['active_routed_regions']}/{x['configured_regions']} | `{x['lz4_enabled']}` | "
            f"**{x['wire_savings_pct']}%** ({x['repl_wire_bytes']} / {x['repl_raw_bytes']} B) | {fmt(x['write'])} | {fmt(x['lease_read'])} |"
        )

    lines += [
        "",
        "## 3. 跨地域 WAN RTT 延迟敏感度矩阵（0 / 5 / 20 / 50 ms，用户态 TCP 代理注入，零修改宿主机 `tc`）",
        "",
        "| WAN RTT | `AsyncReplica` 写 | `SemiSyncQuorumMem` 写 | `SyncQuorumDisk` 写 | `LeaseRead` (0-RTT) | `FollowerOk` | `AnalyticalLearner` (10k AVX2) |",
        "|---|---|---|---|---|---|---|",
    ]
    for rtt in (0, 5, 20, 50):
        e = v5m["wan_rtt_matrix"][f"rtt_{rtt}ms"]
        rp = e["read_policies"]
        lines.append(
            f"| **{rtt} ms** | {e['async_replica']['ops_per_s']} ops/s (p50 {e['async_replica']['p50_ms']}ms) | "
            f"{e['semi_sync_quorum_mem']['ops_per_s']} ops/s (p50 {e['semi_sync_quorum_mem']['p50_ms']}ms) | "
            f"{e['sync_quorum_disk']['ops_per_s']} ops/s (p50 {e['sync_quorum_disk']['p50_ms']}ms) | "
            f"p50 **{rp['lease_read']['p50_ms']}ms** | p50 **{rp['follower_ok']['p50_ms']}ms** | p50 **{rp['analytical_learner_10k_avx2']['p50_ms']}ms** |"
        )

    oc = v5m["online_ops_and_brainsplit"]
    ch = r["real_process_dual_sigkill_chaos"]
    lines += [
        "",
        "## 4. 在线运维前台 P99 抖动、真实双节点 `SIGKILL` 混沌与脑裂拒绝率",
        "",
        f"- **前台写基线**：{fmt(oc['fg_baseline'])}",
        f"- **在线 `split_midpoint`**：耗时 `{oc['online_split_midpoint']['op_ms']} ms`，期间前台写 {fmt(oc['online_split_midpoint']['fg_writes_during_split'])}",
        f"- **物理迁移（50 MB/s 限速）**：迁移 `{oc['online_migrate_50mbps']['sst_bytes']} B`（耗时 `{oc['online_migrate_50mbps']['op_ms']} ms`），期间前台写 {fmt(oc['online_migrate_50mbps']['fg_writes_during_migrate'])}",
        f"- **物理迁移（无限制）**：迁移 `{oc['online_migrate_unlimited']['sst_bytes']} B`（耗时 `{oc['online_migrate_unlimited']['op_ms']} ms`），期间前台写 {fmt(oc['online_migrate_unlimited']['fg_writes_during_migrate'])}",
        f"- **优雅切主 `transfer_leader`**：`ok={oc['transfer_leader']['ok']}`，耗时 **`{oc['transfer_leader']['op_ms']} ms`**",
        f"- **旧 Leader 脑裂（`EpochFence`）**：拦截 **`{oc['epoch_fence_brain_split']['stale_writes_rejected']}/{oc['epoch_fence_brain_split']['stale_writes_attempted']}`**（拒绝率 **`{oc['epoch_fence_brain_split']['reject_rate_pct']}%`**，新主写入正常）",
        "",
        "### 真实多进程 `SIGKILL` 混沌恢复（HA3 单杀 / HA5 双杀 / HA7 双杀）",
        "",
        f"- **HA3（杀 Leader 1 节点，余 2/3）**：RTO **`{ch['ha3_single_sigkill']['rto_ms']} ms`**，恢复 **`{ch['ha3_single_sigkill']['recovered_keys']}/100`**（`RPO=0: {ch['ha3_single_sigkill']['rpo_zero']}`）",
        f"- **HA5（同时双杀 Leader+Follower，余 3/5，总 RSS `{ch['ha5_total_rss_mib']} MiB`）**：RTO **`{ch['ha5_dual_sigkill']['rto_ms']} ms`**，恢复 **`{ch['ha5_dual_sigkill']['recovered_keys']}/100`**（`RPO=0: {ch['ha5_dual_sigkill']['rpo_zero']}`）",
        f"- **HA7（同时双杀 Leader+Follower，余 5/7，总 RSS `{ch['ha7_total_rss_mib']} MiB`）**：RTO **`{ch['ha7_dual_sigkill']['rto_ms']} ms`**，恢复 **`{ch['ha7_dual_sigkill']['recovered_keys']}/100`**（`RPO=0: {ch['ha7_dual_sigkill']['rpo_zero']}`）",
        "",
    ]
    return "\n".join(lines)
