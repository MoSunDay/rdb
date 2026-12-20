//! SQL error type and its MySQL error-code mapping.

use opensrv_mysql::ErrorKind;

/// Errors surfaced by parse/plan/execute; `code` picks the MySQL error the
/// client sees, `msg` is the human-readable detail.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlError {
    pub code: ErrorCode,
    pub msg: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Parse,
    NoSuchTable,
    TableExists,
    BadField,
    DupEntry,
    BadNull,
    WrongValueCount,
    NotSupported,
    AccessDenied,
    /// Another transaction committed a newer version of a key this
    /// transaction also wrote (first committer wins).
    WriteConflict,
    /// DDL attempted while an explicit transaction is open.
    TxnDdl,
    /// A scatter-gather read could not reach a cluster node. Fails the
    /// whole query (v1 never serves partial results); HA failover of
    /// SQL reads is future work.
    NodeUnreachable,
    /// ROLLBACK TO / RELEASE of a savepoint that does not exist
    /// (MySQL 1305: `SAVEPOINT x does not exist`).
    UnknownSavepoint,
    /// A locking read (FOR UPDATE / FOR SHARE) hit a row latch held by
    /// another live transaction (MySQL 1205; rdb fails fast instead of
    /// waiting out `innodb_lock_wait_timeout`).
    LockWaitTimeout,
    /// MySQL 1075/1063: bad AUTO_INCREMENT table definition (more than
    /// one auto column, non-integer type, or not defined as a key).
    WrongAutoKey,
    /// MySQL 1292 (ER_TRUNCATED_WRONG_VALUE): a literal cannot be
    /// interpreted in the column's domain (e.g. "Incorrect DATE value").
    WrongValue,
    /// MySQL 1582 (ER_WRONG_PARAMCOUNT_TO_NATIVE_FNC): a scalar
    /// function called with an argument count outside its signature.
    WrongParamCount,
    /// MySQL 1007 (ER_DB_CREATE_EXISTS): `CREATE DATABASE` of a name
    /// that already exists (the turso-engine library file).
    DbCreateExists,
    /// MySQL 1008 (ER_DB_DROP_EXISTS): `DROP DATABASE` of a name that
    /// does not exist.
    DbDropExists,
    /// MySQL 1049 (ER_BAD_DB_ERROR): USE of an unknown database (the
    /// exec-layer twin of the frontend handshake check).
    UnknownDb,
    /// MySQL 1290 (ER_OPTION_PREVENTS_STATEMENT): a write attempted
    /// against storage opened read-only (the turso engine's
    /// permission-decided read-only library files).
    ReadOnly,
    /// MySQL 1451 (ER_ROW_IS_REFERENCED_2): parent delete/update blocked by FK.
    RowIsReferenced,
    /// MySQL 1452 (ER_NO_REFERENCED_ROW_2): child insert/update references missing parent.
    NoReferencedRow,
    /// CHECK constraint / trigger RAISE(ABORT) violation.
    CheckConstraintViolated,
    Unknown,
}

impl SqlError {
    pub fn new(code: ErrorCode, msg: impl Into<String>) -> SqlError {
        SqlError {
            code,
            msg: msg.into(),
        }
    }

    pub fn parse(msg: impl Into<String>) -> SqlError {
        Self::new(ErrorCode::Parse, msg)
    }

    pub fn unsupported(msg: impl Into<String>) -> SqlError {
        Self::new(
            ErrorCode::NotSupported,
            format!("not supported in this version: {}", msg.into()),
        )
    }

    pub fn no_such_table(name: &str) -> SqlError {
        Self::new(
            ErrorCode::NoSuchTable,
            format!("table '{name}' doesn't exist"),
        )
    }

    /// MySQL 1049 wording, shared by the frontend handshake check and
    /// the exec layer (the turso-engine USE tightening).
    pub fn unknown_db(name: &str) -> SqlError {
        Self::new(ErrorCode::UnknownDb, format!("Unknown database '{name}'"))
    }

    pub fn kind(&self) -> ErrorKind {
        match self.code {
            ErrorCode::Parse => ErrorKind::ER_PARSE_ERROR,
            ErrorCode::NoSuchTable => ErrorKind::ER_NO_SUCH_TABLE,
            ErrorCode::TableExists => ErrorKind::ER_TABLE_EXISTS_ERROR,
            ErrorCode::BadField => ErrorKind::ER_BAD_FIELD_ERROR,
            ErrorCode::DupEntry => ErrorKind::ER_DUP_ENTRY,
            ErrorCode::BadNull => ErrorKind::ER_BAD_NULL_ERROR,
            ErrorCode::WrongValueCount => ErrorKind::ER_WRONG_VALUE_COUNT_ON_ROW,
            ErrorCode::NotSupported => ErrorKind::ER_NOT_SUPPORTED_YET,
            ErrorCode::AccessDenied => ErrorKind::ER_ACCESS_DENIED_ERROR,
            // 1027 (ER_FILE_USED): reads must not silently degrade to
            // partial results when a band owner cannot be reached.
            ErrorCode::NodeUnreachable => ErrorKind::ER_FILE_USED,
            // 1305 (ER_SP_DOES_NOT_EXIST): MySQL's code for unknown
            // savepoints ("SAVEPOINT %s does not exist").
            ErrorCode::UnknownSavepoint => ErrorKind::ER_SP_DOES_NOT_EXIST,
            // 1205 (ER_LOCK_WAIT_TIMEOUT): the MySQL lock-wait error
            // clients recognize and retry on.
            ErrorCode::LockWaitTimeout => ErrorKind::ER_LOCK_WAIT_TIMEOUT,
            // 1075: "there can be only one auto column and it must be
            // defined as a key" (also used for the 1063-style
            // incorrect-column-specifier rejection).
            ErrorCode::WrongAutoKey => ErrorKind::ER_WRONG_AUTO_KEY,
            // 1292: "Incorrect %s value: '%s'" — MySQL's own code for
            // unparseable temporal (and similar) literals.
            ErrorCode::WrongValue => ErrorKind::ER_TRUNCATED_WRONG_VALUE,
            // 1582: "Incorrect parameter count in the call to native
            // function '%s'" -- arity errors surface at prepare time.
            ErrorCode::WrongParamCount => ErrorKind::ER_WRONG_PARAMCOUNT_TO_NATIVE_FCT,
            ErrorCode::DbCreateExists => ErrorKind::ER_DB_CREATE_EXISTS,
            ErrorCode::DbDropExists => ErrorKind::ER_DB_DROP_EXISTS,
            ErrorCode::UnknownDb => ErrorKind::ER_BAD_DB_ERROR,
            // 1290: "The MySQL server is running with the --read-only
            // option so it cannot execute this statement" -- the errno
            // MySQL clients recognize for write-in-read-only rejections.
            ErrorCode::ReadOnly => ErrorKind::ER_OPTION_PREVENTS_STATEMENT,
            // 1213: the MySQL serialization-failure error clients retry on.
            ErrorCode::WriteConflict => ErrorKind::ER_LOCK_DEADLOCK,
            ErrorCode::TxnDdl => ErrorKind::ER_NOT_SUPPORTED_YET,
            ErrorCode::RowIsReferenced => ErrorKind::ER_ROW_IS_REFERENCED_2,
            ErrorCode::NoReferencedRow => ErrorKind::ER_NO_REFERENCED_ROW_2,
            ErrorCode::CheckConstraintViolated => ErrorKind::ER_TRUNCATED_WRONG_VALUE,
            ErrorCode::Unknown => ErrorKind::ER_UNKNOWN_ERROR,
        }
    }
}

impl From<String> for SqlError {
    fn from(storage_err: String) -> Self {
        SqlError::new(ErrorCode::Unknown, storage_err)
    }
}

impl std::fmt::Display for SqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}

impl std::error::Error for SqlError {}

pub type SqlResult<T> = Result<T, SqlError>;
