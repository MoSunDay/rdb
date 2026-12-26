# rdb Round-5（子项 21）全栈缺陷清零与 20x+ 提效终审报告

| 维度 | Round-4 基线 | Round-5 实测 | 提升 / 结论 |
|---|---:|---:|---|
| 分布式 SQL 2PC 3-Node (c64, RPO=0) | 143.8 TPS | **4,314.9 TPS** | **30.01x** (线协议体积 -99.98%) |
| SQL HTAP `code_grapher` 200k 聚合 | 6.901 ms | **0.102 ms** | **67.4x** |
| PGWire 点查 (c16) / MySQL 写 (c32, RPO=0) | — | **343,611.2 QPS** / **25,453.3 QPS** | 贴近 ZFS 硬件 `fdatasync` 下限 |
| HNSW 100k×768d 并行构建 & SQ8 压缩 | 49.38 s / 318 MB | **5.678 s** / **-70.6% RAM** | **8.70x** 构建，p50 **0.114 ms** @ Recall@10=0.9975 |
| Live HTTP ES 100k Hybrid RRF & `_msearch` (c16) | 41.3k QPS | **p50=0.252 ms** / **1,291,637.0 subq/s** | **31.3x** |
| RESP Pipe64 读突发 (HGET/ZSCORE/ZRANGE/LRANGE/XRANGE) | 91.2k ops/s | **10,699,013** / **9,492,556** / **4,142,910** / **3,683,922** / **1,729,551** ops/s | 最高 **117.4x** |
| S3 10k `ListObjectsV2` & 16MiB 4-Part Multipart (RPO=0) | ~30 ms | **p50=0.141 ms** / **637.1 MB/s** | 冷重启字节级一致 |
| ORkv V5 HA3 组提交批复制 (c64, SemiSyncQuorumMem) | 14,800 ops/s | **175,799.4 ops/s** | **11.9x** (Follower RPO=0 + EpochFence 100%) |
| `orkv_native_log` 同分区并发组提交 (c64, RPO=0) | 7,500 ops/s | **185,458.3 ops/s** | **24.7x** (冷重启偏移 100% 一致) |
| Kafka 活跃生产-消费 Fetch p99 & AMQP `write_vectored` 投递 | 501.4 ms | **p99=6.490 ms** / **259,632.9 msg/s** | 消除 501ms 尾刺，零拷贝批量帧写出 |

- 全部 RPO=0 / 冷重启 / EpochFence / 零错帧校验：`PASS (1.0)`
