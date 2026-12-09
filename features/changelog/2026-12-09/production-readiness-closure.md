# 2026-12-09 上线前全栈缺陷闭环（WP0–WP7）

> 状态：landed
> 关联计划：`plans/2026-12-09-production-readiness-closure/README.md`、`plans/2026-10-06-mysql-hardening/README.md`（H2 闭环）

## 摘要

针对上线标准深度源码审计识别的全部 P0 阻断缺陷与核心 P1 高风险缺陷，分 8 个工作包（WP0–WP7）在 `node04:/root/rdb` 完成修复、回归测试补齐与全量 release 验收：

1. **WP0（`3519900`）— 质量门禁基线**：格式化全工作区 64 个漂移文件使 `cargo fmt --check` 转绿；修复 `scrtips/supervisor/supervisor.ini` 重复 `environment=` 配置项。
2. **WP1（`e0212a8`）— 传输安全、RPC 鉴权与防 OOM**：
   - 修复 Raft TCP `transport::read_frame` 帧长下溢并增加帧大小与超时护栏；补齐 Raft TCP 与 SQL dist RPC 鉴权与前缀校验；
   - 全局接入 `utils::ct_eq` 常量时间 token 比较与 `allow_ip_list` IP 白名单（覆盖 RESP/HTTP/MySQL/Kafka/ES/S3/RocksMQ/SQL-RPC）；
   - 修复 RESP `parse_telnet` $O(L^2)$ 放大、ES/Kafka/RocksMQ/S3 预认证 OOM（S3 `Expect: 100-continue` 先鉴权再回 100）、S3 sidecar/符号链接逃逸与隐式建桶、Kafka `DescribeGroups`/`DeleteGroups` OOM 与解压炸弹、EMFILE accept 退避与连接上限。
3. **WP2（`cc94eee`）— 键空间隔离、并发锁与 KV/Search 正确性**：
   - `KIND_STREAM_OFFSET` 从 `0x20` 迁至 `0x1E` 并精准识别 SQL 物理键，消除与 `KIND_SQL_ROW (0x20)` 的前缀碰撞；
   - `lock_key_latches` 排序后 `dedup()` 消除同槽重复键自死锁；修复 `ds::latch::Latch` 竞争回收与 `DEL`/active-expire TOCTOU；
   - 修复 `EXEC`/`WATCH`/`keyspec`、`MIGRATE`/`RESTORE REPLACE`、负 `COUNT` OOM、`JSON.SET` 递归深度、`SETRANGE` 空值、`CLUSTER GETKEYSINSLOT` 按逻辑顶层键计数、`ZRANGE ... BYLEX REV` 与 `ZREVRANGEBYLEX` 对齐、Search `FT.BUILD`/`FT.CREATE`/`HIGHLIGHT` 边界问题。
4. **WP3（`2408ef6`）— Lite MQ 可靠性与异步 Park**：
   - 修复 `group_window` 跨 Kind 越界删键、`pel::delete_group_pend` 组名定界与 `XINFO FULL` 帧数（`*6 -> *8`）；
   - `offset.rs` 消除裸 unwrap 并在刷盘失败时回滚内存缓存；修复 `ParkGuard` 与 `ensure_epoch_seeded`；
   - `WaitHub` 改为基于 `tokio::sync::Notify` 的异步唤醒并在 `resp/conn.rs` 感知客户端断连取消阻塞；加固 Kafka produce/`acks=0`/offset commit 边界。
5. **WP4（`9105434`）— Raft 共识、迁移、HA 与优雅停机**：
   - 根治 openraft `add_learner(..., true)` 忽略超时导致的 leader quorum 毒化：改为非阻塞添加 + 显式监听复制进度（`LEARNER_CATCHUP_TIMEOUT = 15s`）+ 超时自动 `RemoveNodes` 回滚；同步对齐 `/join` 客户端超时（`35s`）；
   - Raft log `append`/`save_vote`/`truncate`/`purge` 改为 `spawn_blocking` 内原子 `WriteBatch` + `flush_wal(true)`；FSM `get_snapshot_builder` 冻结 `kv` 快照、`install_snapshot` 先落盘再替换（Raft §7）；
   - `migrate task` 增加 `slot < 16384` 校验、RAII `BusyGuard`、100,000 轮上限与失败回滚 STABLE、通知 leader 持久同步 `slot_owner_map`；HA 故障切换与恢复同步重写 `slot_owner_map`；
   - `main.rs` 用 `tokio::select!` 替换 `std::process::exit(0)`，优雅刷盘 Lite offset、执行 Turso WAL checkpoint (`PRAGMA wal_checkpoint(TRUNCATE)`)、关闭 Raft 与 Tokio runtime（消除 SIGTERM 退出时的 RocksDB `pthread lock` abort）。
6. **WP5（`b7c729e`）— SQL 内核、2PC、H2-1/H2-2 与执行语义**：
   - MVCC GC 修复将 `HEADER_PREPARED (0x02)` 误判为可见 anchor 导致误删已提交行的 P0 缺陷，补齐删表向量索引（`0x24..=0x26`）与活表孤儿索引回收；Columnar 删表即刻删除 `.col`/`.tmp` 文件并串行化 `segment_id` 预留与目录同步；
   - 2PC participant 将 `UniqueDel` 延后至 `Decide(commit)`（Abort 保留存活唯一键），并修复 coordinator 自身 `Decide` 覆盖 `OutcomeRecord.index_ops` 导致丢失其他分片恢复索引操作的 P0 缺陷；
   - 通过 per-store `sql_ts.write_mu()` 统一串行化本地 DML/事务提交与 2PC 分片落盘（闭环 H2-1）；禁止同列同 kind 重复建索引、按 kind 精确清理索引、`CREATE INDEX` 回填失败回滚 catalog、`vector_build::drop_ops` 过滤 `(table_id, col_pos)`（闭环 H2-2）；
   - `LAST_INSERT_ID()` 改为 `tokio::task_local!` 会话隔离；`FOR UPDATE`/`FOR SHARE` 写冲突校验接入 DML 与提交路径；修复 Hash Join `side.offset` 与 `Bool`/`Date`/`DateTime`/`-0.0`、`DateTime` vs `Date` 比较反转、`NULL LIKE`、Vector ANN `push_bounded` 排序反转与 shortlist 上限、`DECIMAL`/时间/数值/序列溢出、`InSubquery` 与 `JOIN ON` 占位符顺序、AST/求值递归深度与 prepared/字符串结果上限、TSO `alloc_above` 下界与 `fetch_serialized` 切主竞争。
7. **WP6（`85284a3`）— Turso 安全与语义**：
   - `exec::execute` 的 `Statement::Use` 复用 `is_known_db` + `validate_db_chars`（彻底封堵 `/*comment*/ USE turso_../../evil` 路径遍历），`open_database` 与 `db_file_exists` 同步校验文件名；
   - 修复 `CREATE TABLE IF NOT EXISTS` SQLite 语序错误与 `Expr::Neg` `(--1)` 注释注入；`SAVEPOINT` 家族在 Turso 会话明确返回 1235 不再穿透至宿主事务；对 `DBS`（256）与 `table_columns_cache`（4096，不缓存空表）设上限。
8. **WP7（收口提交）— 全量验证与文档同步**：恢复 `src/es/bulk.rs` 既有超限报错文案，将 4 项原本钉死旧缺陷行为的场景测试更新为修复后的标准契约，完成全量 CI/release 门禁验证与文档台账同步。

## 验证记录（`node04:/root/rdb`）

- `cargo fmt --check`：通过
- `cargo clippy --workspace --all-targets -- -D warnings`：通过（0 warnings）
- `cargo check --features kafka-codecs`：通过
- `build_guard` 双向验证：
  - `RUSTFLAGS='' cargo build --release`：按预期编译失败
  - `RUSTFLAGS='' cargo build --release --no-default-features --features store`：通过
- `cargo build --release --workspace`：通过
- `cargo test --workspace --no-fail-fast`：**2,240 passed, 0 failed, 0 ignored**（17 个测试目标全绿，含新增 14 项跨全栈真实进程 E2E + 2 项单测；全套含 1,472 lib 单测、175 项 scenario E2E、144 项 SQL E2E、28 项 cluster E2E、163 项 kv E2E、112 项 lite E2E、13 项 s3 E2E、11 项 turso E2E）。
- **E2E 补齐阶段额外发现并修复的 2 项生产级缺陷**：
  1. `src/sql/parse/translate_type.rs` + `translate.rs`：列级 `CREATE TABLE (... col UNIQUE)` 曾静默丢弃 `UNIQUE` 约束，改为生成内联唯一索引（经 12 并发 H2-1 压测与 3 节点 2PC 集群 E2E 验证）。
  2. `src/sql/front/serve.rs`：`opensrv-mysql 0.7.0` `PacketReader::next_async` 在单次 TCP `read()` 读入多帧（如驱动 statement-cache 驱逐时的管线 `COM_STMT_CLOSE` + `COM_STMT_PREPARE`）时会释放仍在被借用的 `self.bytes` 触发 UAF 并回写多余 OK 包导致协议错位；新增零 `unsafe` 的 `SinglePacketReader` 按 MySQL 帧边界投递彻底根治（经 30 次连续默认 LRU 驱逐 + 1024 上限关闭再预编译 E2E 验证）。

## 显式延后项与上线部署建议

- **传输层 TLS/mTLS**（延后另立专项）：当前各协议前端及内部 Raft/SQL RPC 为明文 TCP + token/IP 白名单；生产上线须部署于受控内网 VPC/安全组，跨区流量通过 mTLS sidecar/代理（如 Envoy/Nginx）终结加密，并务必配置强随机 `raft_token`/`password`/各前端 token 与 `allow_ip_list`。
- **`backup_bind` 实时主从复制**（延后另立专项）：`backup_bind` 仅提供对本地存储的只读访问，不包含内置实时主从同步引擎；备库冷备/容灾请使用已落地的 S3 RocksDB Checkpoint 定期发布与拉取机制。
