//! Backend-agnostic value & batch types for [`super::StoragePort`] (02-2).
//!
//! Aligned with `orkv_core::OrkvError` and `orkv_lsm::LsmWriteBatch` so upper
//! protocol layers never depend directly on `rocksdb::*` types.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::keyspace::CfId;

/// Active storage engine backend behind [`super::StoragePort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortBackendKind {
    LegacyRocks,
    Orkv,
}

/// Unified storage port error mirroring `orkv_core::OrkvError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortError {
    NotFound,
    Conflict(String),
    Corruption(String),
    EpochStale {
        current_epoch: u64,
        leader_hint: Option<String>,
    },
    Io(String),
    InvalidArgument(String),
    Capacity(String),
}

pub type PortResult<T> = Result<T, PortError>;

/// `(pk_bytes, ts, payload)` tuple returned by ordered SQL table scans.
pub type SqlRowEntry = (Vec<u8>, u64, Vec<u8>);

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PortError::NotFound => write!(f, "not found"),
            PortError::Conflict(m) => write!(f, "conflict: {m}"),
            PortError::Corruption(m) => write!(f, "corruption: {m}"),
            PortError::EpochStale {
                current_epoch,
                leader_hint,
            } => write!(
                f,
                "stale epoch (current={current_epoch}, leader={leader_hint:?})"
            ),
            PortError::Io(m) => write!(f, "io: {m}"),
            PortError::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            PortError::Capacity(m) => write!(f, "capacity: {m}"),
        }
    }
}

impl std::error::Error for PortError {}

impl From<String> for PortError {
    fn from(s: String) -> Self {
        PortError::Io(s)
    }
}

/// Single atomic write operation targeting one ORkv-aligned Column Family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOp {
    Put {
        cf: CfId,
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Delete {
        cf: CfId,
        key: Vec<u8>,
    },
    DeleteRange {
        cf: CfId,
        start: Vec<u8>,
        end: Vec<u8>,
    },
}

/// Engine-agnostic atomic write batch (plain data carrier).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortWriteBatch {
    pub ops: Vec<WriteOp>,
}

pub fn new_batch() -> PortWriteBatch {
    PortWriteBatch::default()
}

pub fn batch_put(batch: &mut PortWriteBatch, cf: CfId, key: Vec<u8>, value: Vec<u8>) {
    batch.ops.push(WriteOp::Put { cf, key, value });
}

pub fn batch_delete(batch: &mut PortWriteBatch, cf: CfId, key: Vec<u8>) {
    batch.ops.push(WriteOp::Delete { cf, key });
}

pub fn batch_delete_range(batch: &mut PortWriteBatch, cf: CfId, start: Vec<u8>, end: Vec<u8>) {
    batch.ops.push(WriteOp::DeleteRange { cf, start, end });
}

pub fn batch_approx_bytes(batch: &PortWriteBatch) -> usize {
    batch
        .ops
        .iter()
        .map(|op| match op {
            WriteOp::Put { key, value, .. } => key.len() + value.len() + 8,
            WriteOp::Delete { key, .. } => key.len() + 8,
            WriteOp::DeleteRange { start, end, .. } => start.len() + end.len() + 8,
        })
        .sum()
}

/// Input payload for appending one entry to [`super::multimodel::log_append`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogAppendInput {
    pub ts_ms: i64,
    pub flags: u32,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub headers: Vec<(String, Vec<u8>)>,
}

/// Stored log entry carrying a strict monotonic physical offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    pub offset: u64,
    pub ts_ms: i64,
    pub flags: u32,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub headers: Vec<(String, Vec<u8>)>,
}

/// Monotonic log partition watermark: `[earliest_offset, next_offset)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogBounds {
    pub earliest_offset: u64,
    pub next_offset: u64,
}

/// Online hot-backup checkpoint result (mirrors `orkv_lsm::CheckpointMeta`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub dest_dir: String,
    pub last_seq: u64,
    pub file_count: usize,
    pub total_bytes: u64,
}

/// Stored search document envelope for `SearchPort`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchDoc {
    pub id: String,
    pub source_json: String,
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
}
