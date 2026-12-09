# 2026-12-09 production-readiness-closure：上线前全栈缺陷闭环计划

> 状态：landed（摘要归档 `features/changelog/2026-12-09/production-readiness-closure.md`）
> 日期：2026-12-09
> 输入：全仓库上线标准深度源码审计（CI 门禁 + Raft/存储/HA + 网络安全/多协议前端 + SQL/MVCC/2PC/Turso + KV/Lite MQ/并发）
> 关联：`plans/2026-10-06-mysql-hardening/`（H2 唯一性/索引闭环）、`features/changelog/2026-11-27/batch14-defect-closure.md`（登记 1 服务端 join 毒化 leader 等）

本计划对上线审计发现的全部 P0 阻断缺陷与核心 P1 高风险缺陷进行分批闭环修复，全部在 `node04:/root/rdb` 实施、编译与验证，每个 WP 单独本地提交（不推送）。

## 工作包总览

| WP | 主题 | 核心闭环项 |
| --- | --- | --- |
| WP0 | 质量门禁基线 | 修复 64 个未格式化文件使 `cargo fmt --check` 转绿；修复 `scrtips/supervisor/supervisor.ini` 重复键 |
| WP1 | 传输安全、RPC 鉴权与防 OOM | `transport::read_frame` 整数下溢；`sql_rpc` 与 `raft_tcp` 鉴权与路径/前缀校验；RESP `parse_telnet` $O(L^2)$ 放大；ES/Kafka/RocksMQ/S3 预认证 OOM、token 精确常量比较、S3 sidecar/符号链接/隐式建桶、Kafka `DescribeGroups`/`DeleteGroups` OOM 与解压炸弹；`allow_ip_list` 生效；EMFILE accept 退避与连接/超时护栏 |
| WP2 | 键空间隔离、KV 锁与崩溃修复 | `KIND_STREAM_OFFSET` 迁至 `0x1E` 并精准识别 SQL Foreign 键（根治 `0x20`/`0x21..0x26` 碰撞）；`lock_key_latches` 补 `dedup()` 消除同槽自死锁；`DEL` TOCTOU；`EXEC`/`WATCH`/`keyspec` 修复；`ds::latch::Latch` 回收；负 count OOM、`JSON.SET` 深度、`SETRANGE` 空值、`FT.BUILD`/`FT.CREATE`/`highlight`、`CLUSTER SLOTS` 帧保护、`SMOVE`/`BITPOS`/`ZRANGE BYLEX REV`/`RESTORE REPLACE` |
| WP3 | Lite MQ 可靠性与异步 Park | `group_window` 跨 Kind 删除修复；`pel::delete_group_pend` 组名定界；`XINFO STREAM` 越界与 `XINFO FULL` 帧数修复；`offset.rs` 去裸 unwrap 与刷盘回滚；`XACK`/`XREADGROUP`/`XCLAIM`/DLQ/Delay/Ordered/Kafka `acks=0` 可靠性修复；`WaitHub` 异步化 + 客户端断连取消阻塞 |
| WP4 | Raft 共识、迁移与优雅停机 | `/join` 显式等待 learner 追平 + 超时回滚（根治 leader 毒化）+ 对齐客户端超时；Raft log/purge/truncate 原子批写 + fsync；FSM 快照冻结/清空替换/落盘锁；`migrate task` 跨非 Leader 写入 `slot_owner_map`/去 1024 轮静默截断/RAII 锁/失败回滚；启动先加载 `owner_map` 与 bind 后 join；`CLUSTER NODES` 多段槽；HA 感知 `owner_map`；SIGTERM 优雅停机 |
| WP5 | SQL 内核、2PC、H2 与引擎正确性 | MVCC GC 不把 `0x02` 当 anchor + 向量索引 GC；Columnar 删表即删文件 + `segment_id` 预留锁；2PC Prepare 不删 live 唯一键/Decide 校验/恢复带全量索引；统一写锁闭环 H2-1；索引 key 加防碰撞/建索引失败回滚/跨节点删索引/向量删索引过滤表列闭环 H2-2；`LAST_INSERT_ID()` 会话隔离；Hash Join 类型与 `side.offset`；`DateTime` vs `Date`；Vector ANN 排序反转与 OOM；`DECIMAL`/`temporal`/`numeric`/`sequence` 溢出；`InSubquery` 占位符与 AST 递归深度上限；TSO 切主自死锁与溢出；`FOR UPDATE` DML 校验 |
| WP6 | Turso 安全与语义修复 | `Expr::Neg` `(--1)` 注入修复；`USE`/路径遍历全链路 `validate_db_chars` 与白名单；`SAVEPOINT` 明确路由防穿透泄漏宿主事务；`CREATE TABLE IF NOT EXISTS` 语序修复；WAL checkpoint 优雅停机支持与缓存上限 |
| WP7 | 全量验收与文档收口 | `cargo fmt --check`、`clippy -D warnings`、全工作区 `cargo test --workspace`、`kafka-codecs`、`build_guard`、`cargo build --release`；更新 `plans/index.md`、`COMPAT*.md`、changelog |

## 显式不做（需另立专项架构计划）
- 全栈引入 TLS/mTLS 依赖（涉及新增外部加密 crate 与集群证书管理体系，保留为运维网关/后续独立 TLS 计划）；
- HA `backup_bind` 实时主从数据复制引擎（需设计独立异步复制日志协议，将在文档中明确口径避免误用）。

## 提交台账（`node04:/root/rdb`，`main` 分支）

| WP | Commit | 主题 |
| --- | --- | --- |
| WP0 | `3519900` | 工作区 `cargo fmt` 基线、修复 `supervisor.ini` 重复键、登记闭环计划 |
| WP1 | `e0212a8` | RPC 鉴权/帧边界、`allow_ip_list`、常量时间认证、预认证 OOM 与多协议前端加固 |
| WP2 | `cc94eee` | `KIND_STREAM_OFFSET=0x1E` 键空间隔离、锁去重/回收、TX/WATCH、KV/Search 边界修复 |
| WP3 | `2408ef6` | Lite MQ 区间/前缀隔离、`XINFO FULL` 帧数、异步 `WaitHub` 与断连取消、Kafka 可靠性 |
| WP4 | `9105434` | Raft `/join` learner 追平与超时回滚、WAL/快照原子持久化、迁移/HA `owner_map` 与优雅停机 |
| WP5 | `b7c729e` | SQL MVCC GC、2PC 原子性、H2-1/H2-2 并发索引、`LAST_INSERT_ID()` 隔离、Join/ANN/算术与解析器上限 |
| WP6 | `85284a3` | Turso `USE`/路径遍历封堵、`CREATE TABLE IF NOT EXISTS` 与 `Expr::Neg` 渲染、`SAVEPOINT` 明确拒绝、缓存上限 |
| WP7 | 本提交 | `es/bulk` 报错文案与 4 项旧偏差场景用例对齐、全量 CI/Release 门禁验证与文档收口 |

## 最终验收门禁结果（2026-12-09，`node04:/root/rdb`）

| 验收项 | 结果 |
| --- | --- |
| `cargo fmt --check` | 通过（0 diff） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（0 warnings） |
| `cargo check --features kafka-codecs` | 通过 |
| `RUSTFLAGS='' cargo build --release`（`build_guard` 负向） | 按预期编译失败（拦截缺少 `--cfg tokio_unstable`） |
| `RUSTFLAGS='' cargo build --release --no-default-features --features store`（`build_guard` 正向） | 通过（`release` profile） |
| `cargo build --release --workspace` | 通过（`rdb` + `rdb-bench` 全量 release 编译零告警） |
| `cargo test --workspace --no-fail-fast` | **2,240 passed, 0 failed, 0 ignored**（17 个测试二进制全绿，含 1,472 lib 单测 + 175 scenario + 144 sql + 163 kv + 112 lite + 31 kafka + 28 cluster + 14 rocksmq + 12 es + 13 s3 + 11 turso + 10 search + 10 bin + 3 ha + 2 raft_e2e + 2 sql_oracle + 38 rdb-bench；含 14 项上线加固专项真实进程 E2E 与 2 项补齐期发现缺陷回归） |
