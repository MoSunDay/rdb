//! Pure Hrana value conversion, column `decltype`, `ExecOutcome -> StmtResult`,
//! SQL error mapping, and RFC 4648 base64 codec.

use crate::sql::exec::ExecOutcome;
use crate::sql::parse::error::{ErrorCode, SqlError};
use crate::sql::storage::schema::{format_decimal, SqlType, Value};
use crate::sql::temporal;

use super::proto::{ColMetaResp, HranaError, HranaValue, StmtResult};

/// Convert a Hrana input value into an `rdb` SQL engine [`Value`].
pub fn hrana_to_value(v: &HranaValue) -> Value {
    match v {
        HranaValue::Null => Value::Null,
        HranaValue::Integer { value } => Value::Int(*value),
        HranaValue::Float { value } => {
            if value.is_finite() {
                Value::Double(*value)
            } else {
                Value::Null
            }
        }
        HranaValue::Text { value } => Value::Str(value.clone()),
        HranaValue::Blob { base64 } => Value::Bytes(base64.clone()),
    }
}

/// Move an `rdb` SQL engine [`Value`] into a Hrana wire [`HranaValue`] without
/// cloning owned strings or byte buffers (`10-4` T16).
pub fn value_into_hrana(v: Value) -> HranaValue {
    match v {
        Value::Null => HranaValue::Null,
        Value::Bool(b) => HranaValue::Integer {
            value: i64::from(b),
        },
        Value::Int(i) => HranaValue::Integer { value: i },
        Value::Double(f) => {
            if f.is_finite() {
                HranaValue::Float { value: f }
            } else {
                HranaValue::Null
            }
        }
        Value::Decimal(m, s) => HranaValue::Text {
            value: format_decimal(m, s),
        },
        Value::Date(d) => HranaValue::Text {
            value: temporal::format_date(d),
        },
        Value::DateTime(us) => HranaValue::Text {
            value: temporal::format_datetime(us),
        },
        Value::Str(s) => HranaValue::Text { value: s },
        Value::Bytes(b) => HranaValue::Blob { base64: b },
        Value::Vector(vals) => {
            let mut raw = Vec::with_capacity(vals.len() * 4);
            for f in vals {
                raw.extend_from_slice(&f.to_le_bytes());
            }
            HranaValue::Blob { base64: raw }
        }
    }
}

/// Convert an `rdb` SQL engine [`Value`] into a Hrana wire [`HranaValue`].
/// `Value::Vector` encodes as raw little-endian IEEE-754 `f32` bytes (`blob`),
/// matching Turso / libSQL `F32_BLOB(N)` wire semantics.
pub fn value_to_hrana(v: &Value) -> HranaValue {
    match v {
        Value::Null => HranaValue::Null,
        Value::Bool(b) => HranaValue::Integer {
            value: i64::from(*b),
        },
        Value::Int(i) => HranaValue::Integer { value: *i },
        Value::Double(f) => {
            if f.is_finite() {
                HranaValue::Float { value: *f }
            } else {
                HranaValue::Null
            }
        }
        Value::Decimal(m, s) => HranaValue::Text {
            value: format_decimal(*m, *s),
        },
        Value::Date(d) => HranaValue::Text {
            value: temporal::format_date(*d),
        },
        Value::DateTime(us) => HranaValue::Text {
            value: temporal::format_datetime(*us),
        },
        Value::Str(s) => HranaValue::Text { value: s.clone() },
        Value::Bytes(b) => HranaValue::Blob { base64: b.clone() },
        Value::Vector(vals) => {
            let mut raw = Vec::with_capacity(vals.len() * 4);
            for f in vals {
                raw.extend_from_slice(&f.to_le_bytes());
            }
            HranaValue::Blob { base64: raw }
        }
    }
}

/// Convert an `rdb` [`ExecOutcome`] into a wire [`StmtResult`].
pub fn outcome_to_stmt_result(
    outcome: ExecOutcome,
    is_insert: bool,
    prev_last_id: i64,
    curr_last_id: i64,
    want_rows: bool,
    query_duration_ms: f64,
) -> StmtResult {
    match outcome {
        ExecOutcome::Rows { columns, rows } => {
            let row_count = rows.len() as u64;
            let (cols, out_rows) = if want_rows {
                let cols = columns
                    .into_iter()
                    .map(|c| ColMetaResp {
                        name: Some(c.name),
                        decltype: Some(col_decltype(c.sql_type)),
                    })
                    .collect();
                let out_rows = rows
                    .into_iter()
                    .map(|r| r.into_iter().map(value_into_hrana).collect())
                    .collect();
                (cols, out_rows)
            } else {
                (Vec::new(), Vec::new())
            };
            let last_insert_rowid = (is_insert && curr_last_id > 0 && curr_last_id != prev_last_id)
                .then(|| curr_last_id.to_string());
            StmtResult {
                cols,
                rows: out_rows,
                affected_row_count: if is_insert { row_count } else { 0 },
                last_insert_rowid,
                replication_index: None,
                rows_read: row_count,
                rows_written: if is_insert { row_count } else { 0 },
                query_duration_ms,
            }
        }
        ExecOutcome::Affected(n) => StmtResult {
            cols: Vec::new(),
            rows: Vec::new(),
            affected_row_count: n,
            last_insert_rowid: (is_insert && n > 0 && curr_last_id > 0)
                .then(|| curr_last_id.to_string()),
            replication_index: None,
            rows_read: 0,
            rows_written: n,
            query_duration_ms,
        },
        ExecOutcome::Ok => StmtResult {
            cols: Vec::new(),
            rows: Vec::new(),
            affected_row_count: 0,
            last_insert_rowid: None,
            replication_index: None,
            rows_read: 0,
            rows_written: 0,
            query_duration_ms,
        },
    }
}

/// Render an `rdb` [`SqlType`] as a SQLite/libSQL `decltype` label.
pub fn col_decltype(ty: SqlType) -> String {
    match ty {
        SqlType::Bool => "BOOLEAN".to_string(),
        SqlType::Int => "INTEGER".to_string(),
        SqlType::Double => "REAL".to_string(),
        SqlType::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
        SqlType::Date => "DATE".to_string(),
        SqlType::DateTime => "DATETIME".to_string(),
        SqlType::VarChar => "TEXT".to_string(),
        SqlType::Blob => "BLOB".to_string(),
        SqlType::Vector { dim } => format!("F32_BLOB({dim})"),
    }
}

/// Map an `rdb` [`SqlError`] onto a structured [`HranaError`].
pub fn sql_error_to_hrana(err: &SqlError) -> HranaError {
    let code = match err.code {
        ErrorCode::Parse
        | ErrorCode::NoSuchTable
        | ErrorCode::TableExists
        | ErrorCode::BadField
        | ErrorCode::WrongValueCount
        | ErrorCode::WrongValue
        | ErrorCode::WrongParamCount => "SQL_INPUT_ERROR",
        ErrorCode::DupEntry => "SQLITE_CONSTRAINT_UNIQUE",
        ErrorCode::BadNull => "SQLITE_CONSTRAINT_NOTNULL",
        ErrorCode::RowIsReferenced | ErrorCode::NoReferencedRow => "SQLITE_CONSTRAINT_FOREIGNKEY",
        ErrorCode::CheckConstraintViolated => "SQLITE_CONSTRAINT_CHECK",
        ErrorCode::WriteConflict | ErrorCode::LockWaitTimeout => "SQLITE_BUSY",
        ErrorCode::AccessDenied => "AUTH_ERROR",
        ErrorCode::ReadOnly => "SQLITE_READONLY",
        ErrorCode::NotSupported => "SQL_UNSUPPORTED",
        _ => "SQL_ERROR",
    };
    HranaError {
        message: err.msg.clone(),
        code: code.to_string(),
    }
}

/// Standard RFC 4648 base64 encoder.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Standard RFC 4648 base64 decoder (tolerates ASCII whitespace and optional padding).
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let unpadded = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(&bytes);
    if unpadded.len() % 4 == 1 {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity((unpadded.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in unpadded {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 byte: 0x{b:02x}")),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}
