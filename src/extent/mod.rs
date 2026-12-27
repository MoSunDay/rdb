//! Multi-Node Append-Only Chunk / Extent Store Data Plane (`22-1`).
//!
//! Provides a zero-LSM-compaction, append-only immutable segment storage engine
//! designed for large file/stream/snapshot payloads (S3 objects, Kafka/AMQP log
//! segments, HNSW/columnar snapshots) paired with ORkv as the strongly consistent
//! Meta Plane:
//! - `types`: `ExtentId`, `ExtentState`, `ChunkSlice`, `ReplicaTarget`, `ExtentConfig`;
//! - `local_store`: CRC32C segment engine, coalesced `fdatasync` (`RPO=0`), lock-free
//!   `FileExt::read_at` Range Read, crash-recovery tail truncation, `seal()` & `unlink()`;
//! - `repl_proto` / `repl_server` / `repl_client`: `RDBEXT1` binary wire protocol with
//!   persistent multi-lane TCP pool, optional LZ4 compression, 3-replica parallel
//!   exact-offset `AppendAt`, `EpochFence`, and automatic failover Range Read.

pub mod erasure;
mod erasure_matrix;
pub(crate) mod erasure_simd;
pub mod gc;
pub(crate) mod dir_sync;
pub mod local_store;
pub mod log_bridge;
mod log_codec;
pub mod meta_coalesce;
mod meta_coalesce_ops;
pub mod meta_plane;
pub mod meta_schema;
pub mod placement;
pub mod read_router;
pub(crate) mod segment_codec;
pub mod repl_client;
pub(crate) mod repl_pool;
pub(crate) mod par_pool;
pub(crate) mod wire_lz4;
pub mod repl_proto;
pub mod repl_server;
pub mod runtime;
pub mod snapshot_store;
pub mod tiering;
pub mod types;
pub mod write_coalesce;

#[cfg(test)]
mod ec_perf_tests;
#[cfg(test)]
mod erasure_tests;
#[cfg(test)]
mod gc_tiering_fix_tests;
#[cfg(test)]
mod meta_tests;
#[cfg(test)]
mod read_router_tests;
#[cfg(test)]
mod runtime_tests;
#[cfg(test)]
mod gc_perf_tests;
#[cfg(test)]
mod round8_30_1_tests;
#[cfg(test)]
mod snapshot_perf_tests;
#[cfg(test)]
mod stream_bridge_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_coalesce_tests;

pub use local_store::{
    local_append, local_append_at, local_extent_file_path, local_fence_epoch, local_list_extents,
    local_read_range, local_seal, local_stat, local_unlink, open_local_extent_store,
    LocalExtentStore,
};
pub use repl_client::{
    extent_rpc, new_extent_client_pool, new_replicated_extent_cluster, replicated_append,
    replicated_fence_epoch, replicated_read_range, replicated_read_stream, replicated_seal,
    replicated_unlink, ExtentClientPool, ReplicatedExtentCluster,
};
pub use repl_server::{start_extent_server, stop_extent_server, ExtentServerHandle};
pub use types::{
    extent_crc32c, ChunkSlice, ExtentConfig, ExtentError, ExtentId, ExtentResult, ExtentStat,
    ExtentState, ReplicaTarget, SyncMode, DEFAULT_SEGMENT_MAX_BYTES, DEFAULT_STREAM_CHUNK_BYTES,
};
