//! Embedded SQL value, row, rowset, transaction behavior, and structured error
//! types aligned with Turso / libSQL ergonomics (plain data + pure functions).

use std::fmt;

use crate::sql::parse::error::{ErrorCode, SqlError};
use crate::sql::storage::schema::{format_decimal, Value};
use crate::sql::temporal;

/// Transaction start mode aligned with SQLite / Turso / libSQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TxBehavior {
    #[default]
    Deferred,
    Immediate,
    Exclusive,
    Concurrent,
}

/// Typed SQL value exchanged across the `rdb::embedded` API.
#[derive(Debug, Clone, PartialEq)]
pub enum EmbeddedValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// Structured embedded SQL error covering Turso / libSQL failure classes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddedError {
    Busy(String),
    BusySnapshot(String),
    Constraint(String),
    Corrupt(String),
    Io(String),
    ReadOnly(String),
    QueryReturnedNoRows,
    InvalidArgument(String),
    Sql(String),
}

impl fmt::Display for EmbeddedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy(m) => write!(f, "database busy: {m}"),
            Self::BusySnapshot(m) => write!(f, "snapshot conflict: {m}"),
            Self::Constraint(m) => write!(f, "constraint violation: {m}"),
            Self::Corrupt(m) => write!(f, "database corrupt: {m}"),
            Self::Io(m) => write!(f, "io error: {m}"),
            Self::ReadOnly(m) => write!(f, "read-only database: {m}"),
            Self::QueryReturnedNoRows => write!(f, "query returned no rows"),
            Self::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            Self::Sql(m) => write!(f, "sql error: {m}"),
        }
    }
}

impl std::error::Error for EmbeddedError {}

/// One materialized result row with column names.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedRow {
    pub columns: Vec<String>,
    pub values: Vec<EmbeddedValue>,
}

/// Materialized query rowset cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedRows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<EmbeddedValue>>,
    pub cursor: usize,
}

/// Advance `rows` by one row, returning `None` when exhausted.
pub fn next_row(rows: &mut EmbeddedRows) -> Option<EmbeddedRow> {
    if rows.cursor >= rows.rows.len() {
        return None;
    }
    let idx = rows.cursor;
    rows.cursor += 1;
    Some(EmbeddedRow {
        columns: rows.columns.clone(),
        values: rows.rows[idx].clone(),
    })
}

/// Convert an [`EmbeddedValue`] into an `rdb` SQL engine [`Value`].
pub fn to_sql_value(v: &EmbeddedValue) -> Value {
    match v {
        EmbeddedValue::Null => Value::Null,
        EmbeddedValue::Integer(i) => Value::Int(*i),
        EmbeddedValue::Real(f) => {
            if f.is_finite() {
                Value::Double(*f)
            } else {
                Value::Null
            }
        }
        EmbeddedValue::Text(s) => Value::Str(s.clone()),
        EmbeddedValue::Blob(b) => Value::Bytes(b.clone()),
    }
}

/// Convert an `rdb` SQL engine [`Value`] into an [`EmbeddedValue`].
/// `Value::Vector` encodes as raw little-endian f32 bytes (`Blob`).
pub fn from_sql_value(v: &Value) -> EmbeddedValue {
    match v {
        Value::Null => EmbeddedValue::Null,
        Value::Bool(b) => EmbeddedValue::Integer(i64::from(*b)),
        Value::Int(i) => EmbeddedValue::Integer(*i),
        Value::Double(f) => {
            if f.is_finite() {
                EmbeddedValue::Real(*f)
            } else {
                EmbeddedValue::Null
            }
        }
        Value::Decimal(m, s) => EmbeddedValue::Text(format_decimal(*m, *s)),
        Value::Date(d) => EmbeddedValue::Text(temporal::format_date(*d)),
        Value::DateTime(us) => EmbeddedValue::Text(temporal::format_datetime(*us)),
        Value::Str(s) => EmbeddedValue::Text(s.clone()),
        Value::Bytes(b) => EmbeddedValue::Blob(b.clone()),
        Value::Vector(vals) => {
            EmbeddedValue::Blob(vals.iter().flat_map(|f| f.to_le_bytes()).collect())
        }
    }
}

/// Map an `rdb` [`SqlError`] onto a structured [`EmbeddedError`].
pub fn map_sql_error(err: &SqlError) -> EmbeddedError {
    match err.code {
        ErrorCode::WriteConflict => EmbeddedError::BusySnapshot(err.msg.clone()),
        ErrorCode::LockWaitTimeout => EmbeddedError::Busy(err.msg.clone()),
        ErrorCode::DupEntry
        | ErrorCode::BadNull
        | ErrorCode::RowIsReferenced
        | ErrorCode::NoReferencedRow
        | ErrorCode::CheckConstraintViolated => EmbeddedError::Constraint(err.msg.clone()),
        ErrorCode::ReadOnly => EmbeddedError::ReadOnly(err.msg.clone()),
        ErrorCode::WrongValue | ErrorCode::WrongValueCount | ErrorCode::WrongParamCount => {
            EmbeddedError::InvalidArgument(err.msg.clone())
        }
        _ => EmbeddedError::Sql(err.msg.clone()),
    }
}
