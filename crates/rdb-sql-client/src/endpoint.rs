//! Endpoint configuration, read preference, transaction behavior, hot-backup
//! summary, and `RDB_DATABASE_URL` / `TURSO_DATABASE_URL` URL parsing.

use std::path::PathBuf;

use rdb::embedded::TxBehavior;
use rdb::storage_port::types::BackupSummary;

use crate::types::RdbError;

/// Cluster read-routing policy for [`RdbEndpoint::Cluster`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadPreference {
    #[default]
    Primary,
    PreferReplica,
    ReplicaOnly,
}

/// Transaction start behavior aligned with SQLite / Turso / libSQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransactionBehavior {
    #[default]
    Deferred,
    Immediate,
    Exclusive,
    Concurrent,
}

impl From<TransactionBehavior> for TxBehavior {
    fn from(b: TransactionBehavior) -> Self {
        match b {
            TransactionBehavior::Deferred => TxBehavior::Deferred,
            TransactionBehavior::Immediate => TxBehavior::Immediate,
            TransactionBehavior::Exclusive => TxBehavior::Exclusive,
            TransactionBehavior::Concurrent => TxBehavior::Concurrent,
        }
    }
}

/// Target connection endpoint for [`crate::RdbDatabase::open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RdbEndpoint {
    Embedded {
        path: PathBuf,
        read_only: bool,
    },
    Memory,
    UnixSocket {
        path: PathBuf,
        token: String,
    },
    Cluster {
        urls: Vec<String>,
        token: String,
        read_preference: ReadPreference,
    },
}

/// Hot-backup metadata returned by [`crate::RdbDatabase::hot_backup_to`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    pub dest_dir: String,
    pub last_seq: u64,
    pub file_count: usize,
    pub total_bytes: u64,
}

impl From<BackupSummary> for BackupInfo {
    fn from(s: BackupSummary) -> Self {
        Self {
            dest_dir: s.dest_dir,
            last_seq: s.last_seq,
            file_count: s.file_count,
            total_bytes: s.total_bytes,
        }
    }
}

/// Parse a connection URL string into [`RdbEndpoint`]:
/// - `:memory:` / `memory` -> `RdbEndpoint::Memory`
/// - `unix:///path/to/rdb.sock` -> `RdbEndpoint::UnixSocket`
/// - `http://...`, `https://...`, `libsql://...` (comma-separated cluster URLs) -> `RdbEndpoint::Cluster`
/// - `file:///path` or plain filesystem path -> `RdbEndpoint::Embedded`
pub fn parse_database_url(
    url: &str,
    token: &str,
    read_preference: ReadPreference,
) -> Result<RdbEndpoint, RdbError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(RdbError::InvalidArgument("empty database URL".into()));
    }
    if trimmed == ":memory:" || trimmed.eq_ignore_ascii_case("memory") {
        return Ok(RdbEndpoint::Memory);
    }
    if let Some(sock) = trimmed.strip_prefix("unix://") {
        return Ok(RdbEndpoint::UnixSocket {
            path: PathBuf::from(sock),
            token: token.to_string(),
        });
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("libsql://")
        || trimmed.starts_with("rdb://")
        || trimmed.starts_with("rdbs://")
    {
        let urls: Vec<String> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if let Some(rest) = s.strip_prefix("libsql://") {
                    format!("http://{rest}")
                } else if let Some(rest) = s.strip_prefix("rdb://") {
                    format!("http://{rest}")
                } else if let Some(rest) = s.strip_prefix("rdbs://") {
                    format!("https://{rest}")
                } else {
                    s.to_string()
                }
            })
            .collect();
        return Ok(RdbEndpoint::Cluster {
            urls,
            token: token.to_string(),
            read_preference,
        });
    }
    let local = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    Ok(RdbEndpoint::Embedded {
        path: PathBuf::from(local),
        read_only: false,
    })
}

/// Resolve [`RdbEndpoint`] from `RDB_DATABASE_URL` (falling back to
/// `TURSO_DATABASE_URL`), `RDB_AUTH_TOKEN` (falling back to `TURSO_AUTH_TOKEN`),
/// and optional `RDB_READ_PREFERENCE` (`primary` / `prefer_replica` / `replica_only`).
pub fn from_env() -> Result<RdbEndpoint, RdbError> {
    let url = std::env::var("RDB_DATABASE_URL")
        .or_else(|_| std::env::var("TURSO_DATABASE_URL"))
        .map_err(|_| {
            RdbError::InvalidArgument(
                "neither RDB_DATABASE_URL nor TURSO_DATABASE_URL is set".into(),
            )
        })?;
    let token = std::env::var("RDB_AUTH_TOKEN")
        .or_else(|_| std::env::var("TURSO_AUTH_TOKEN"))
        .unwrap_or_default();
    let pref = match std::env::var("RDB_READ_PREFERENCE")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "prefer_replica" | "prefer-replica" => ReadPreference::PreferReplica,
        "replica_only" | "replica-only" => ReadPreference::ReplicaOnly,
        _ => ReadPreference::Primary,
    };
    parse_database_url(&url, &token, pref)
}
