# 2026-12-24 · rdb v1.0 全协议零缺陷、ORkv 原生多模与三大业务存储替换收口

## 1. 架构与引擎里程碑（Initiatives 01–06）
- **基线与观测（01）**：修复 `rdb-bench` Nagle 悬崖，建立 30 组 `rdb` vs `turso (WAL/MVCC)` 基准与纯函数式 `scripts/perf_gate.py`，落地 9 项 SQL/存储/复制 Prometheus 指标。
- **去 Slot 与 ORkv 多模边界（02 + 06）**：彻底解耦 16,384 Redis Cluster Slot 与 RocksDB，以 `KeyspaceLayout::OrderedNative` + 静态分发 `StoragePort`（含 `SearchPort`/`LogPort`/`ColumnarPort`）全面切入 `ORkv`（`cargo tree -p rdb` 含 `0 rocksdb`）；三节点 `OrkvNativeCluster` 实现单 WAL、`SemiSyncQuorumMem`、`LeaseRead` 与自动选主故障切换。
- **全 9 协议零缺陷闭环（03–05）**：
  - SQLite/Turso/libSQL 全方言完备 + MySQL Wire 合规审计；
  - Redis RESP2/3 + HLL、Elasticsearch HTTP/1.1 + Aggs/Highlight/Aliases/Hybrid、Kafka `LogPort` 物理单调 Offset/幂等/纯 Rust 压缩、RabbitMQ AMQP 0-9-1（`lapin v4.13` 互操作）；
  - Hrana HTTP v2/v3（`P+11`）、PostgreSQL v3 Wire（`P+12`）、`rdb::embedded`（`0600` UDS + O(1) 硬链接热备）、零 `turso`/`libsql` 客户端 `crates/rdb-sql-client` 与流式迁移校验工具 `crates/rdb-migrate`（`rdb-migrate-sqlite`）。

## 2. 三大生产业务仓零破坏双模替换与实战排雷（Initiatives 07–08）
- **`opencoder`（`/root/opencoder-rdb`，`feat/rdb-storage` @ `781abf99e`）**：TUI 与 Server 全 workspace 0 `turso`（`opencoder-server` 953/953 PASS、TUI 2,420/2,420 PASS），支持 `embedded|standalone|cluster` 三态切换；三库 56,653 行/78 表双模式 SHA-256 0 差异 + 3 节点 HA Leader `SIGKILL` 零重启 RPO=0。
- **`xianmeng` 仙盟斩道（`/root/42-rdb`，`feat/rdb-storage` @ `953c50f`）**：`game-server` 0 `turso`、支持 `rdb-embedded|rdb-cluster`，22/22 核心存储/ACID/HA 套件（47/47 用例）100% 通过，64 并发资产守恒 + 真实 1.3MB 存量 40 表/4,719 行 0 差异迁移 + 3 节点 HA `SIGKILL` 切主不停服 RPO=0。
- **`code-grapher`（`/root/code-grapher`，`feat/rdb-storage` @ `b37ce14`）**：全 workspace 0 `libsql` / 0 `turso`、彻底消除全局 `tx_lock()`，41 套件 298/298 PASS；244MB 真实每日备份（1,026,991 行/12 表）SHA-256 0 差异迁移，212k 边游标扫描 1,001ms（超越 SQLite 1.69x），293k 级联删除 7.03s，3 节点 HA `SIGKILL` 零重启 RPO=0（847.5ms）。
- **实战反哺 `rdb`（`main`）**：`OrkvStore` `SerializedDrop` 消除并发析构 AB-BA 死锁、Hrana HA 断流自动清 baton 与 PRAGMA 重放、原生 `UPDATE OR IGNORE`、事务内原子 `sql_seq_floors` 自增水位、SQLite 双引号 DDL 与提交式 `sqlite_sequence` 推进、覆盖索引子查询守卫、`PkRange` 带过滤早停、`INNER JOIN` 单侧谓词下推、事务内 O(1) `ON CONFLICT` 及 O(1) 外键级联过滤。
