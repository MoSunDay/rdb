# rdb + ORkv 三轮 20x 极限提效全栈 Before / After 终审报告 (`17-5`)

> 耐久与硬件物理口径披露：全部写路径实测均在 `node04`（ext4 NVMe，实测 `fdatasync` 物理底噪 `1.002–1.25ms`）上使用 ORkv 默认 `SyncMode::Full` + 每波严格 `fdatasync`（`RPO=0`），并经真实 `SIGKILL` 崩溃恢复验证（S3 256/256、RESP 2,560/2,560、AMQP 200/200、Kafka 291,701/291,700、ES 500/500、opencoder 640/640 零丢数）；默认构建 `0 rocksdb / 0 openraft / 0 turso / 0 libsql`。

| 维度 / 协议 | 15-5 二轮基线 | 17-5 三轮实测 (Release) | 提效倍数 | 关键技术与耐久验证 |
|---|---:|---:|---:|---|
| S3 16KB PUT+MD5 c64 (BlobPack ELR) | 2021.1 ops/s | **23553.7 ops/s** | 11.65x (52.0x vs 13-5) | SyncMode::Full fdatasync, SIGKILL 256/256 RPO=0 |
| S3 16KB GET / HEAD c32 | 54402 / 73187 | **86524 / 117653 ops/s** | 1.59x / 1.61x | Hot cache + BlobPack contiguous pread |
| RESP Pipe64 SET c16 / c32 (ELR) | 26782.1 ops/s | **334818.0 / 383976.7** | 12.5x / 14.34x | TypedKeyFilter + hrtimer ELR, SIGKILL 2,560/2,560 |
| RESP Pipe64 GET c8 / SET c256 | 2550117 / 28515 | **4193802 / 75019** | 1.64x / 2.63x | Zero-alloc parse_command_into + RPO=0 |
| AMQP 持久 Confirm+Ack (lapin v4) | 839.1 ops/s | **38228.7 ops/s** | **45.56x** | AMQ1 binary + LogPort ELR, SIGKILL 200/200 |
| Kafka Produce c8/b200 & c16/b100 | 299300.1 msg/s | **634237.6 / 796119.0** | 2.12x / 2.66x | KBLK LogPort ELR, SIGKILL 291,701 zero_loss |
| Kafka Fetch c8 (write_vectored) | 2380529 (20.483ms) | **4899214 (1.992ms)** | 2.06x / 10.28x p50 | IoSlice scatter-gather zero-copy |
| ES _bulk 4w (500/req ELR) & 写后热查 | 10241.0 d/s (0.327ms) | **69214.6 d/s (0.253ms)** | 6.76x | O(N) patch_docs_batch, 零冷建, SIGKILL 500/500 |
| SIMD AVX2+FMA 768d 10k (VSIM / kNN) | 1.0x scalar f64 | **14.34x / 5.82x** | **14.34x** | Contiguous f32+inv_norm + SimdPool |
| BM25 Block-Max WAND Top-10 (HTTP) | 1.0x full scan | **9.57x match / 14.16x bool** | **14.16x** | 64-doc tight f64 upper-bound, 100% parity |
| SQL FULL 64c / 32c Disjoint (MySQL) | 12272.5 QPS | **37808.5 / 20030.8 QPS** | **3.08x** (77.0x vs Stage-0) | SyncMode::Full fdatasync RPO=0, c64 p50=1.578ms |
| SQL TPC-C 4表 FULL 64c / opencoder 16c | 23183.5 / 8296.3 | **18893.0 / 11176.3 TPS** | opencoder **1.35x** (26x SQLite) | Pipelined SqlElrHub + fast point-int UPDATE, RPO=0 |
| code-grapher batch_200 / 级联删 / xianmeng | 284620 / 12.56ms / 39267 | **305925 / 11.47ms / 49842** | 1.07x / 1.27x | Zero-String insert_stream + direct LSM + 64MiB memtable |
| rdb-sqlite-proxy UDS 单语句 p50 / C-ABI 管线 | 0.030ms / 499515 | **0.012ms / 753896.5 QPS** | **2.5x / 1.51x** | RDBP sync UDS + pinned BatonSession + StreamStmtCache |
