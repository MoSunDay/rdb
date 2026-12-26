//! Turso / libSQL Hrana HTTP v2 & v3 protocol frontend (`POST /v2/pipeline`,
//! `POST /v3/pipeline`, `GET /health`, `GET /v2`, `GET /v3`).
//!
//! Protocol-only layer over `crate::sql::{parse, exec, tx}` with zero legacy
//! 16,384-slot routing dependencies:
//! - `proto`: Hrana JSON wire types (`execute`/`batch`/`sequence`/`describe`/
//!   `store_sql`/`close_sql`/`get_autocommit`/`close`) and typed value serde.
//! - `codec`: `Value <-> HranaValue` conversion (incl. `F32_BLOB` LE f32),
//!   SQL error-code mapping, and RFC 4648 base64 codec.
//! - `params`: SQL-lexer-aware positional (`?`, `?N`) and named (`:name`,
//!   `@name`, `$name`) parameter rewriter plus `;` sequence splitter.
//! - `baton`: bounded `baton` session registry, rotating tokens, and idle-TTL
//!   MVCC snapshot + row-latch reaper.
//! - `exec`: Hrana pipeline execution over `crate::sql::{parse, exec}`.
//! - `http` / `http_io`: HTTP/1.1 Keep-Alive/chunked/gzip transport with
//!   `allow_ip_list`, constant-time Bearer token auth, and 16 MiB body cap.

pub mod baton;
pub mod bin_codec;
pub mod codec;
pub mod exec;
pub mod http;
pub mod http_io;
pub mod namespace;
pub mod namespace_rewrite;
pub mod params;
pub mod proto;

#[cfg(test)]
mod hrana_tests;

pub use http::{bind, serve};
