//! Unified multi-mode SQL client driver for `rdb` (`Embedded` / `Memory` /
//! `UnixSocket` / `Cluster` Hrana HTTP v2/v3).
//!
//! Aligned with `turso 0.9` and `libsql 0.10` ergonomics (`RdbDatabase`,
//! `RdbConnection`, `RdbTransaction`, `RdbRows`, `RdbRow`, `RdbValue`,
//! `RdbError`, `params!`, `params_from_iter`) with **zero `turso` or `libsql`
//! runtime dependencies**.

pub mod database;
mod database_util;
pub mod endpoint;
pub mod hrana_bin_codec;
pub mod hrana_client;
pub mod hrana_http_codec;
pub mod hrana_pool;
pub mod hrana_wire;
pub mod types;

#[cfg(test)]
mod hrana_wire_tests;
#[cfg(test)]
mod tests;

pub use database::{RdbConnection, RdbDatabase, RdbTransaction};
pub use endpoint::{
    from_env, parse_database_url, BackupInfo, RdbEndpoint, ReadPreference, TransactionBehavior,
};
pub use hrana_client::PipelineStmtResult;
#[cfg(unix)]
pub use rdb::embedded::UdsServerGuard as RdbUdsGuard;
pub use rdb::store::SyncMode;
pub use types::{params_from_iter, FromRdbValue, IntoParams, RdbError, RdbRow, RdbRows, RdbValue};

/// Construct positional SQL parameters ergonomically (`params![1, "alice", 3.5]`),
/// mirroring `turso::params!` / `libsql::params!`.
#[macro_export]
macro_rules! params {
    () => {
        Vec::<$crate::RdbValue>::new()
    };
    ($($val:expr),+ $(,)?) => {
        vec![$($crate::RdbValue::from($val)),+]
    };
}
