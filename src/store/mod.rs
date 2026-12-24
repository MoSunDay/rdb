//! Storage layer backed by ORkv (default in Stage 2 `06-1`) with optional
//! `backend-rocksdb` comparison fallback.

pub mod backup;
pub mod batch;
pub mod group_commit;
pub mod ops;
#[cfg(feature = "backend-orkv")]
pub mod orkv_store;
#[cfg(feature = "backend-rocksdb")]
pub mod rocks_legacy;
pub mod rocksdb;

pub use batch::WriteBatch;
pub use ops::*;
pub use rocksdb::*;
