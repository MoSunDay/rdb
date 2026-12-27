//! Core data carriers & error contracts for the Multi-Node Append-Only Extent Store (`22-1`).
//!
//! Pure data structures + free helper functions (zero OOP, zero POSIX random-write or
//! directory-tree locks). Extents strictly follow: Append-Only -> Sealed Immutable ->
//! Zero-Copy Range Read -> O(1) Segment Unlink.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Globally unique identifier for one Append-Only Segment/Extent.
pub type ExtentId = u64;

/// Default maximum bytes per segment before sealing (128 MiB; valid range 64–256 MiB).
pub const DEFAULT_SEGMENT_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// Default streaming chunk size for direct zero-copy Range Read (256 KiB).
pub const DEFAULT_STREAM_CHUNK_BYTES: usize = 256 * 1024;
/// Hard per-frame payload cap for `RDBEXT1` wire transport (32 MiB).
pub const MAX_EXTENT_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Lifecycle state of an Append-Only Extent segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ExtentState {
    /// Actively accepting sequential appends (single active leader epoch).
    Open = 0,
    /// Immutable once full or explicitly sealed; safe for lock-free caching & EC.
    Sealed = 1,
    /// Marked for asynchronous O(1) segment unlink & space reclamation.
    Deleting = 2,
}

impl ExtentState {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Open),
            1 => Some(Self::Sealed),
            2 => Some(Self::Deleting),
            _ => None,
        }
    }
}

/// Durability sync policy for segment appends (`Full` = `fdatasync` before ACK, `RPO=0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SyncMode {
    /// Mandatory `fdatasync` before returning ACK (`RPO=0`, default).
    #[default]
    Full,
    /// Skip `fdatasync` (explicitly reserved for synthetic unit micro-tests only).
    NoSyncForTest,
}

/// Exact immutable byte slice locating a stored chunk inside an Extent segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkSlice {
    pub extent_id: ExtentId,
    /// Exact byte offset of the raw payload inside the segment file (`pread` offset).
    pub offset: u64,
    pub len: u32,
    pub crc32c: u32,
}

/// Network endpoint of one Extent replica node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaTarget {
    pub node_id: u64,
    pub addr: String,
}

/// Point-in-time metadata summary of one local Extent segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtentStat {
    pub extent_id: ExtentId,
    pub state: ExtentState,
    pub epoch: u64,
    pub len: u64,
    pub chunk_count: u64,
}

/// Tuning parameters for local Extent storage & `RDBEXT1` 3-replica transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtentConfig {
    pub segment_max_bytes: u64,
    pub stream_chunk_bytes: usize,
    pub sync_mode: SyncMode,
    pub lz4_enabled: bool,
    pub pool_lanes: usize,
    pub io_timeout_ms: u64,
}

impl Default for ExtentConfig {
    fn default() -> Self {
        Self {
            segment_max_bytes: DEFAULT_SEGMENT_MAX_BYTES,
            stream_chunk_bytes: DEFAULT_STREAM_CHUNK_BYTES,
            sync_mode: SyncMode::Full,
            lz4_enabled: true,
            pool_lanes: 4,
            io_timeout_ms: 5_000,
        }
    }
}

/// Unified error type across local segment storage & multi-node replication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtentError {
    Io(String),
    StaleEpoch { current_epoch: u64, req_epoch: u64 },
    Sealed(ExtentId),
    NotFound(ExtentId),
    OutOfRange { extent_id: ExtentId, offset: u64, len: u64, avail: u64 },
    ChecksumMismatch { extent_id: ExtentId, offset: u64, expected: u32, actual: u32 },
    QuorumFailed { acked: usize, needed: usize, detail: String },
    Protocol(String),
    InvalidArg(String),
}

impl fmt::Display for ExtentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "extent io error: {m}"),
            Self::StaleEpoch { current_epoch, req_epoch } => {
                write!(f, "extent stale epoch: req={req_epoch} < current={current_epoch}")
            }
            Self::Sealed(id) => write!(f, "extent {id} is sealed and immutable"),
            Self::NotFound(id) => write!(f, "extent {id} not found"),
            Self::OutOfRange { extent_id, offset, len, avail } => {
                write!(f, "extent {extent_id} out of range: [{offset}..+{len}) > {avail}")
            }
            Self::ChecksumMismatch { extent_id, offset, expected, actual } => {
                write!(f, "extent {extent_id} crc32c mismatch at {offset}: expected={expected:#x} actual={actual:#x}")
            }
            Self::QuorumFailed { acked, needed, detail } => {
                write!(f, "extent quorum failed: acked={acked}/{needed} ({detail})")
            }
            Self::Protocol(m) => write!(f, "extent wire protocol error: {m}"),
            Self::InvalidArg(m) => write!(f, "extent invalid argument: {m}"),
        }
    }
}

impl std::error::Error for ExtentError {}

pub type ExtentResult<T> = Result<T, ExtentError>;

/// Compute hardware-accelerated / pure-Rust CRC32C checksum over `data`.
#[inline]
pub fn extent_crc32c(data: &[u8]) -> u32 {
    crate::kafka::record::crc32c(data)
}

/// Wire error code mapping for `RDBEXT1` protocol responses.
pub fn error_to_code(err: &ExtentError) -> u8 {
    match err {
        ExtentError::StaleEpoch { .. } => 1,
        ExtentError::Sealed(_) => 2,
        ExtentError::NotFound(_) => 3,
        ExtentError::OutOfRange { .. } => 4,
        ExtentError::ChecksumMismatch { .. } => 5,
        ExtentError::InvalidArg(_) => 6,
        ExtentError::Protocol(_) => 7,
        ExtentError::QuorumFailed { .. } => 8,
        ExtentError::Io(_) => 9,
    }
}

const fn gf2_matrix_times(mat: &[u32; 32], mut vec: u32) -> u32 {
    let mut sum = 0u32;
    let mut idx = 0usize;
    while vec != 0 {
        if (vec & 1) != 0 {
            sum ^= mat[idx];
        }
        vec >>= 1;
        idx += 1;
    }
    sum
}

const fn gf2_matrix_square(mat: &[u32; 32]) -> [u32; 32] {
    let mut sq = [0u32; 32];
    let mut n = 0usize;
    while n < 32 {
        sq[n] = gf2_matrix_times(mat, mat[n]);
        n += 1;
    }
    sq
}

/// Precomputed GF(2) Castagnoli (`0x82F63B78`) shift matrices for `2^k` zero-bytes (`k = 0..32`).
const CRC32C_POW2_MATS: [[u32; 32]; 32] = {
    const POLY_CRC32C: u32 = 0x82F6_3B78;
    let mut m1 = [0u32; 32];
    m1[0] = POLY_CRC32C;
    let mut i = 1usize;
    while i < 32 {
        m1[i] = 1u32 << (i - 1);
        i += 1;
    }
    // 1 byte = 8 bits -> 3 squarings from 1-bit operator
    let m2 = gf2_matrix_square(&m1);
    let m4 = gf2_matrix_square(&m2);
    let mut cur = gf2_matrix_square(&m4);
    let mut table = [[0u32; 32]; 32];
    let mut bit = 0usize;
    while bit < 32 {
        table[bit] = cur;
        cur = gf2_matrix_square(&cur);
        bit += 1;
    }
    table
};

/// Exact GF(2) Castagnoli CRC-32C combination (`crc32c(concat(a, b))`) using compile-time
/// precomputed shift matrices (`O(popcount(len2))`, ~10 ns for power-of-2 chunk sizes, `27-1`).
#[inline]
pub fn extent_crc32c_combine(mut crc1: u32, crc2: u32, mut len2: usize) -> u32 {
    let mut bit = 0usize;
    while len2 != 0 && bit < 32 {
        if (len2 & 1) != 0 {
            crc1 = gf2_matrix_times(&CRC32C_POW2_MATS[bit], crc1);
        }
        len2 >>= 1;
        bit += 1;
    }
    crc1 ^ crc2
}
