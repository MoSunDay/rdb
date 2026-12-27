//! Multi-node Extent Store + ORkv Meta Plane full-stack integration E2E suite (`25-1`).
//!
//! Exercises public crate APIs across real multi-node TCP `RDBEXT1` clusters with
//! isolated `TempDir` storage and `:0` ephemeral ports (safe under `--test-threads=8`):
//! - `cluster_s3_ec_e2e`: 6-node HTTP/1.1 cluster S3, cross-node consistency, RS(4,2) dual-kill & GC
//! - `cluster_kafka_amqp_failover_e2e`: 3/6-node Kafka/AMQP coalescing, fencing, O(1) reclaim & EC
//! - `cluster_snapshot_gc_chaos_e2e`: 9-node HNSW/Columnar snapshots, GC & RS(6,3) 3-fault healing

mod cluster_kafka_amqp_failover_e2e;
mod cluster_s3_ec_e2e;
mod cluster_snapshot_gc_chaos_e2e;
