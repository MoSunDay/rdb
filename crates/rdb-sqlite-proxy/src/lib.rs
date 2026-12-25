//! SQLite file-handle proxy & drop-in `libsqlite3` C-ABI forwarding layer
//! over `rdb` Server / ORkv (`11-4`), with zero `libsqlite3`/`turso`/`libsql`
//! dependencies.

pub mod cabi;
pub mod cabi_bind;
pub mod descriptor;
pub mod session;
pub mod sql_lex;

pub use descriptor::{
    derive_database_id, read_descriptor, remove_proxy_file, resolve_auth_token,
    write_descriptor_atomic, ProxyDescriptor, PROXY_MAGIC,
};
pub use session::{ProxyQueryResult, SqliteFileProxy};
pub use sql_lex::{is_mutating_sql, split_sql_statements};
