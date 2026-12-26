# rdb + ORkv 二轮 20x 提效攻坚全栈 Before / After 终审报告 (`15-5`)

| 维度 / 协议 | 13-5 基线 | 15-5 实测 (Release) | 提效倍数 | 对照 / 关键技术与耐久口径 |
|---|---:|---:|---:|---|
| SQL TPC-C FULL 64c (fdatasync RPO=0) | 5378.2 TPS | **23183.5 TPS** | 4.31x | MySQL 8 flush=1: 2666.2 TPS (8.7x) |
| code-grapher batch_200 INSERT | 152700.0 r/s | **284620.4 r/s** | 1.86x | LiteralValues + zero-alloc monotone PK |
| code-grapher 1-repo 级联删 | 204.85 ms | **12.56 ms** | 16.31x | BulkIndexDelete + 0x1C marker |
| xianmeng 64c / opencoder 16c FULL | 23313 / 5402 | **39267 / 8296 TPS** | 1.68x / 1.54x | vs SQLite WAL: 19.71x / 19.38x |
| RESP 跨连接强持久写 SET c64 (RPO=0) | 1500 ops/s | **28515.3 ops/s** | 19.01x | SIGKILL 1600/1600 RPO=0 |
| RESP Pipeline-64 GET (c8) | 141900 ops/s | **2550116.8 ops/s** | 17.97x | zero-copy multi_get_physical_bytes |
| S3 16KB PUT+MD5 / GET / HEAD | 453 / 985 / 1,427 | **2021 / 54402 / 73187** | 4.46x / 55.23x / 51.29x | Keep-Alive + coalesced dir.sync_all + meta_cache |
| ES aggs+highlight p50 / 混合读写 | 4.82 ms / 1x | **0.327 ms / 140.8x** | 14.74x / 140.8x | DocSlotTable columnar + patch_doc 强一致 |
| Kafka Produce c8 (acks=1 RPO=0) | 24300 (32.5ms) | **299300 (2.46ms)** | 12.32x / 13.22x | Aether ELR + DMA-staged LogPort |
| Kafka Fetch c8 (4MiB/fetch) | 183000 (513.6ms) | **2380529 (17.63ms)** | 13.01x / 29.14x | O(1) anchor seek + zero-alloc + SSE4.2 CRC32C |
| rdb-sqlite-proxy UDS C-ABI 池化管线 | 14200 QPS | **499515.2 QPS** | 35.18x | unix:// Keep-Alive pool + sqlite3_exec auto-pipeline |
| MySQL Wire 点查 / 写 (c16) | 154700 / 5300 | **209766 / 12272 QPS** | 1.36x / 2.32x | PGWire p50=0.027ms |
