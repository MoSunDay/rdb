//! Pure-Rust in-process embedded SQL engine (`rdb::embedded`):
//! zero network sockets, zero Raft threads, zero `turso`/`libsql` runtime
//! dependencies. Uses `KeyspaceLayout::OrderedNative` + `ClusterMode::Standalone`
//! over `StoragePort` with 256-stripe MVCC commit latches so multiple concurrent
//! [`EmbeddedConn`] handles run parallel MVCC transactions without any global
//! `tx_lock()` bottleneck.

pub mod conn;
pub mod db;
pub mod tx;
pub mod value;

#[cfg(test)]
mod embedded_tests;

pub use crate::storage_port::types::BackupSummary;
pub use crate::store::SyncMode;
pub use conn::EmbeddedConn;
#[cfg(unix)]
pub use db::UdsServerGuard;
pub use db::{open, open_memory, open_reader, EmbeddedDb, EmbeddedOpts};
pub use tx::EmbeddedTx;
pub use value::{EmbeddedError, EmbeddedRow, EmbeddedRows, EmbeddedValue, TxBehavior};
