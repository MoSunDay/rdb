//! PostgreSQL v3 Wire Protocol (`PGWire`) frontend:
//! - `wire`: PGv3 binary framing (16 MiB cap), Startup/SSLRequest/Cancel,
//!   Cleartext & MD5 constant-time password auth, and backend message writers.
//! - `types`: PostgreSQL type OIDs (INT8/FLOAT8/TEXT/BYTEA/BOOL/NUMERIC/DATE/
//!   TIMESTAMP), text & binary value codecs, command tags, and SQLSTATE mapping.
//! - `params`: PG `$1..$N` lexical parameter rewriter and Describe column inference.
//! - `exec` / `extended`: Simple Query (`Q`) + Extended Query (`Parse`/`Bind`/
//!   `Describe`/`Execute`/`Sync`/`Close`), `I`/`T`/`E` transaction states, and
//!   disconnect MVCC snapshot + row-latch cleanup guard.
//! - `serve`: TCP listener (`MAX_PG_CONNS = 1024`, `allow_ip_list`, `TCP_NODELAY`,
//!   64 KiB `BufWriter`, 10s pre-auth timeout).

pub mod cancel;
pub mod exec;
pub mod fast_pipeline;
pub mod fast_wire;
pub mod fast_wire_cache;
pub mod extended;
pub mod param_infer;
pub mod params;
pub mod serve;
pub mod types;
pub mod wire;

#[cfg(test)]
mod cancel_tests;
#[cfg(test)]
mod pg_tests;
#[cfg(test)]
mod fast_wire_tests;

pub use serve::{bind, serve};

#[cfg(test)]
pub(crate) mod fast_pipeline_tests;
