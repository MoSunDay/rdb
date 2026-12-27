//! PostgreSQL type OID mappings (INT8/FLOAT8/TEXT/BYTEA/BOOL/NUMERIC/DATE/
//! TIMESTAMP), text & binary value encoders/decoders, command tags, and
//! SQLSTATE error mapping (pure functions).

use crate::sql::parse::ast::Statement;
use crate::sql::parse::error::{ErrorCode, SqlError};
use crate::sql::storage::schema::{format_decimal, SqlType, Value};
use crate::sql::temporal;

pub const OID_BOOL: i32 = 16;
pub const OID_BYTEA: i32 = 17;
pub const OID_INT8: i32 = 20;
pub const OID_INT2: i32 = 21;
pub const OID_INT4: i32 = 23;
pub const OID_TEXT: i32 = 25;
pub const OID_FLOAT4: i32 = 700;
pub const OID_FLOAT8: i32 = 701;
pub const OID_VARCHAR: i32 = 1043;
pub const OID_DATE: i32 = 1082;
pub const OID_TIMESTAMP: i32 = 1114;
pub const OID_NUMERIC: i32 = 1700;

/// Days between 1970-01-01 (Unix epoch) and 2000-01-01 (PostgreSQL epoch).
const PG_EPOCH_DAYS: i64 = 10_957;
/// Microseconds between 1970-01-01 and 2000-01-01.
const PG_EPOCH_MICROS: i64 = PG_EPOCH_DAYS * 86_400 * 1_000_000;

/// Map an `rdb` [`SqlType`] to `(pg_oid, pg_typlen)`.
pub fn sql_type_to_pg(ty: SqlType) -> (i32, i16) {
    match ty {
        SqlType::Bool => (OID_BOOL, 1),
        SqlType::Int => (OID_INT8, 8),
        SqlType::Double => (OID_FLOAT8, 8),
        SqlType::Decimal { .. } => (OID_NUMERIC, -1),
        SqlType::Date => (OID_DATE, 4),
        SqlType::DateTime => (OID_TIMESTAMP, 8),
        SqlType::VarChar => (OID_TEXT, -1),
        SqlType::Blob | SqlType::Vector { .. } => (OID_BYTEA, -1),
    }
}

/// Encode one [`Value`] as a PG `DataRow` cell in text (`fmt == 0`) or binary
/// (`fmt == 1`) format. `None` represents SQL `NULL`.
pub fn encode_pg_value(v: &Value, fmt: i16) -> Option<Vec<u8>> {
    if fmt == 1 {
        return encode_pg_binary(v);
    }
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { b"t".to_vec() } else { b"f".to_vec() }),
        Value::Int(i) => Some(i.to_string().into_bytes()),
        Value::Double(f) => Some(f.to_string().into_bytes()),
        Value::Decimal(m, s) => Some(format_decimal(*m, *s).into_bytes()),
        Value::Date(d) => Some(temporal::format_date(*d).into_bytes()),
        Value::DateTime(us) => Some(temporal::format_datetime(*us).into_bytes()),
        Value::Str(s) => Some(s.as_bytes().to_vec()),
        Value::Bytes(b) => Some(encode_pg_bytea_text(b)),
        Value::Vector(vals) => {
            let raw: Vec<u8> = vals.iter().flat_map(|f| f.to_le_bytes()).collect();
            Some(encode_pg_bytea_text(&raw))
        }
    }
}

fn encode_pg_binary(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(vec![u8::from(*b)]),
        Value::Int(i) => Some(i.to_be_bytes().to_vec()),
        Value::Double(f) => Some(f.to_be_bytes().to_vec()),
        Value::Date(d) => Some(((d - PG_EPOCH_DAYS) as i32).to_be_bytes().to_vec()),
        Value::DateTime(us) => Some((us - PG_EPOCH_MICROS).to_be_bytes().to_vec()),
        Value::Decimal(m, s) => Some(format_decimal(*m, *s).into_bytes()),
        Value::Str(s) => Some(s.as_bytes().to_vec()),
        Value::Bytes(b) => Some(b.clone()),
        Value::Vector(vals) => Some(vals.iter().flat_map(|f| f.to_le_bytes()).collect()),
    }
}

/// Decode one PG `Bind` parameter in text (`fmt == 0`) or binary (`fmt == 1`)
/// format into an `rdb` [`Value`].
pub fn decode_pg_param(raw: Option<&[u8]>, fmt: i16, oid: i32) -> Result<Value, String> {
    let Some(bytes) = raw else {
        return Ok(Value::Null);
    };
    if fmt == 1 {
        return decode_pg_binary_param(bytes, oid);
    }
    let text =
        std::str::from_utf8(bytes).map_err(|_| "parameter is not valid UTF-8".to_string())?;
    match oid {
        OID_BOOL => parse_pg_bool(text).map(Value::Bool),
        OID_INT2 | OID_INT4 | OID_INT8 => text
            .trim()
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|e| format!("invalid integer parameter '{text}': {e}")),
        OID_FLOAT4 | OID_FLOAT8 => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(Value::Double)
            .ok_or_else(|| format!("invalid float parameter '{text}'")),
        OID_BYTEA => decode_pg_bytea_text(text).map(Value::Bytes),
        OID_DATE => temporal::parse_date(text)
            .map(Value::Date)
            .ok_or_else(|| format!("invalid date parameter '{text}'")),
        OID_TIMESTAMP => temporal::parse_datetime(text)
            .map(Value::DateTime)
            .ok_or_else(|| format!("invalid timestamp parameter '{text}'")),
        OID_NUMERIC => Value::parse_decimal(text.trim())
            .map_err(|e| format!("invalid numeric parameter '{text}': {e}")),
        _ => Ok(Value::Str(text.to_string())),
    }
}

fn decode_pg_binary_param(bytes: &[u8], oid: i32) -> Result<Value, String> {
    let bad = || format!("invalid binary parameter length {} for oid={oid}", bytes.len());
    match oid {
        OID_BOOL if bytes.len() == 1 => Ok(Value::Bool(bytes[0] != 0)),
        OID_INT2 if bytes.len() == 2 => Ok(Value::Int(i64::from(i16::from_be_bytes(
            bytes.try_into().map_err(|_| bad())?,
        )))),
        OID_INT4 if bytes.len() == 4 => Ok(Value::Int(i64::from(i32::from_be_bytes(
            bytes.try_into().map_err(|_| bad())?,
        )))),
        OID_INT8 if bytes.len() == 8 => {
            Ok(Value::Int(i64::from_be_bytes(bytes.try_into().map_err(|_| bad())?)))
        }
        OID_FLOAT4 if bytes.len() == 4 => {
            let f = f64::from(f32::from_be_bytes(bytes.try_into().map_err(|_| bad())?));
            f.is_finite()
                .then_some(Value::Double(f))
                .ok_or_else(|| "non-finite float4 parameter".to_string())
        }
        OID_FLOAT8 if bytes.len() == 8 => {
            let f = f64::from_be_bytes(bytes.try_into().map_err(|_| bad())?);
            f.is_finite()
                .then_some(Value::Double(f))
                .ok_or_else(|| "non-finite float8 parameter".to_string())
        }
        OID_DATE if bytes.len() == 4 => {
            let days = i64::from(i32::from_be_bytes(bytes.try_into().map_err(|_| bad())?))
                + PG_EPOCH_DAYS;
            Ok(Value::Date(days))
        }
        OID_TIMESTAMP if bytes.len() == 8 => {
            let us = i64::from_be_bytes(bytes.try_into().map_err(|_| bad())?) + PG_EPOCH_MICROS;
            Ok(Value::DateTime(us))
        }
        OID_BYTEA => Ok(Value::Bytes(bytes.to_vec())),
        OID_TEXT | OID_VARCHAR | OID_NUMERIC | 0 => match std::str::from_utf8(bytes) {
            Ok(s) => Ok(Value::Str(s.to_string())),
            Err(_) => Ok(Value::Bytes(bytes.to_vec())),
        },
        _ => Err(format!(
            "unsupported binary parameter oid={oid} len={}",
            bytes.len()
        )),
    }
}

fn parse_pg_bool(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "1" | "y" | "yes" | "on" => Ok(true),
        "f" | "false" | "0" | "n" | "no" | "off" => Ok(false),
        _ => Err(format!("invalid boolean parameter '{s}'")),
    }
}

/// PostgreSQL hex `bytea` text representation (`\x<lowercase-hex>`).
pub fn encode_pg_bytea_text(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + bytes.len() * 2);
    out.extend_from_slice(b"\\x");
    out.extend_from_slice(hex::encode(bytes).as_bytes());
    out
}

/// Decode PostgreSQL hex (`\x...`) or raw text `bytea` parameter.
pub fn decode_pg_bytea_text(s: &str) -> Result<Vec<u8>, String> {
    if let Some(hex_part) = s.strip_prefix("\\x").or_else(|| s.strip_prefix("\\X")) {
        hex::decode(hex_part).map_err(|e| format!("invalid hex bytea: {e}"))
    } else {
        Ok(s.as_bytes().to_vec())
    }
}

/// Map an `rdb` [`SqlError`] onto a standard 5-character PostgreSQL `SQLSTATE`.
pub fn sql_error_to_sqlstate(err: &SqlError) -> &'static str {
    match err.code {
        ErrorCode::Parse => "42601",
        ErrorCode::NoSuchTable => "42P01",
        ErrorCode::TableExists => "42P07",
        ErrorCode::BadField => "42703",
        ErrorCode::DupEntry => "23505",
        ErrorCode::BadNull => "23502",
        ErrorCode::RowIsReferenced | ErrorCode::NoReferencedRow => "23503",
        ErrorCode::CheckConstraintViolated => "23514",
        ErrorCode::WriteConflict => "40001",
        ErrorCode::LockWaitTimeout => "55P03",
        ErrorCode::WrongValue | ErrorCode::WrongValueCount | ErrorCode::WrongParamCount => "22P02",
        ErrorCode::NotSupported => "0A000",
        ErrorCode::AccessDenied => "28P01",
        ErrorCode::ReadOnly => "25006",
        ErrorCode::TxnDdl => "25001",
        ErrorCode::UnknownSavepoint => "3B001",
        ErrorCode::UnknownDb => "3D000",
        _ => "XX000",
    }
}

/// Format a standard PostgreSQL `CommandComplete` tag for one executed statement.
pub fn command_tag(stmt: &Statement, rows_or_affected: u64) -> String {
    match stmt {
        Statement::Select(_) | Statement::SelectCompound(_) => format!("SELECT {rows_or_affected}"),
        Statement::Insert { .. } => format!("INSERT 0 {rows_or_affected}"),
        Statement::Update { .. } => format!("UPDATE {rows_or_affected}"),
        Statement::Delete { .. } => format!("DELETE {rows_or_affected}"),
        Statement::Begin => "BEGIN".to_string(),
        Statement::Commit => "COMMIT".to_string(),
        Statement::Rollback => "ROLLBACK".to_string(),
        Statement::Savepoint(_) => "SAVEPOINT".to_string(),
        Statement::RollbackTo { .. } => "ROLLBACK".to_string(),
        Statement::ReleaseSavepoint { .. } => "RELEASE".to_string(),
        Statement::CreateTable { .. } => "CREATE TABLE".to_string(),
        Statement::DropTable { .. } => "DROP TABLE".to_string(),
        Statement::CreateIndex { .. } | Statement::CreateVectorIndex { .. } => {
            "CREATE INDEX".to_string()
        }
        Statement::DropIndex { .. } => "DROP INDEX".to_string(),
        Statement::TruncateTable { .. } => "TRUNCATE TABLE".to_string(),
        Statement::RenameTable { .. }
        | Statement::AddColumn { .. }
        | Statement::DropColumn { .. }
        | Statement::RenameColumn { .. } => "ALTER TABLE".to_string(),
        Statement::SetIgnored | Statement::SetIsolation { .. } => "SET".to_string(),
        Statement::Explain(_) | Statement::ExplainQueryPlan(_) => "EXPLAIN".to_string(),
        Statement::ShowTables
        | Statement::ShowColumns(_)
        | Statement::ShowFullColumns(_)
        | Statement::ShowIndexes(_)
        | Statement::ShowCreateTable(_)
        | Statement::ShowDatabases
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. } => "SHOW".to_string(),
        _ => "OK".to_string(),
    }
}
