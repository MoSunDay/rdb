# rdb + ORkv 四轮 20x 极限提效全栈 Before / After 终审报告 (`19-5`)

> 耐久与环境口径披露：全部写路径实测均在 `node04`（Release 优化编译）上使用 ORkv 默认 `SyncMode::Full` + 严格 `fdatasync`（`RPO=0`）并经真实 `SIGKILL` 崩溃恢复验证（`opencoder 640/640`、RESP 全结构 `500×4/500×4`、`xianmeng 64c` 资产守恒、S3 4MB `Content-MD5` + 合并 `fdatasync`、SQL HTAP 写后强一致）；默认构建 `0 rocksdb / 0 openraft / 0 turso / 0 libsql / 0 faiss / 0 hnswlib`；全仓 `FILES_OVER_800=0`。

| 维度 / 协议 | 17-5 三轮基线 | 19-5 四轮实测 (Release) | 提效倍数 | 关键技术与耐久验证 |
|---|---:|---:|---:|---|
| SQL 64c NORMAL / TPC-C FULL (RPO=0) | 36,000 / 21,290.6 TPS | **58,991.6 / 29,606.3 TPS** | 1.64x / 1.39x | param_fast 零克隆 + DashMap Schema + 自适应 ELR |
| 三业务仓 (cg_batch_200 / opencoder 16c / xianmeng 64c) | 354,704 / 11,377 / 50,979 | **544,585 r/s / 12,144.4 / 59,231.9 TPS** | 1.54x / 1.07x / 1.16x | 复合索引 COMMIT 快径 + 金币守恒 + opencoder RPO=0 |
| 纯 Rust HNSW + AVX2 SIMD 100k 768d (内核 / ES / VSIM) | 9.647ms SIMD BF (54.815ms Scalar) | **0.284ms (ES 0.953ms / VSIM 1.003ms)** | **33.97x vs BF / 193.01x vs Scalar** | Recall@10=0.9750，RDBHNSW1 持久化快照，0 C/C++ 向量库 |
| RESP Pipe64 c16 (HSET / ZADD / LPUSH / XADD) | 1.4k / 1.4k / 0.7k / 0.6k ops/s | **399.6k / 417.4k / 494.4k / 333.9k ops/s** | **286x–708x** | 统一 ELR 管线 + 稀疏 HLL + SIGKILL 500x4 零丢 (RPO=0) |
| RESP Single c64 (HSET / ZADD / XADD) & PubSub 广播 | 1.4k / 1.4k / 0.6k & 13.1k msg/s | **29.8k / 38.0k / 33.7k & 4.09M msg/s** | **21x–54x & 312x** | PubSubPush(Bytes) 零拷贝广播 163,840/163,840 零丢包 |
| MySQL Point / Range c16 & PGWire 500 Reads | 209.8k / 28.0k & 0.027ms | **343,998.0 / 211,991.4 QPS & 0.017ms** | 1.64x / **7.57x** / 1.59x | COM_QUERY 零拷贝直出 + write_epoch 缓存 + PGWire FastWireDesc |
| S3 4MB 大对象流式直通 (PUT+MD5 / GET) | 174 / 370 MB/s | **1,074.4 / 8,551.9 MB/s** | **6.17x / 23.11x** | 256KiB 流水线 BlobPack + 合并 fdatasync (RPO=0) + 峰值 <=512KiB/conn |
| SQL 200k 自动列存 AVX2 HTAP 聚合 | 141.794ms (行存) | **1.920ms** | **73.8x** | 标准 SQL 透明路由 + div_decimal 精确对齐 + 写后强一致 |
| ORkv V5 HA3 半同步 & 分布式 SQL 并发下推/2PC | 半同步衰减上限 15% / 全列串行 2PC | **半同步衰减 -0.72% (15,446 ops/s) / 线字节 -98.4% (-99.79% 含过滤)** | **Gather 4.44x** / 3节点 2PC 144 TPS (6.941ms) | FuturesUnordered 有界扇出 + 投影/过滤下推 + 并发 2PC Prepare/Decide |
