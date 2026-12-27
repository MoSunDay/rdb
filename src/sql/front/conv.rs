//! Value conversion between the MySQL wire protocol and the engine's
//! [`Value`] domain, plus resultset column metadata.
//!
//! Parameter direction: prepared-statement [`ParamValue`]s are decoded by
//! opensrv into a small typed enum; [`param_to_value`] narrows it to what
//! the engine stores. DATE/DATETIME parameters arrive as the binary
//! protocol payloads (length byte already consumed by opensrv) and are
//! decoded into the engine's day/microsecond integers; the zero date has
//! no civil spelling here and TIME has no representation at all, so both
//! are loud rejections.
//!
//! Row direction: [`write_value`] feeds each [`Value`] variant to opensrv's
//! `write_col`. Temporal cells ride the local [`DateCell`]/[`DateTimeCell`]
//! newtypes (foreign trait, local type) so the binary protocol sees the
//! typed encoders for the column type (see [`sql_type_to_mysql`]; the
//! UNSIGNED_FLAG stays unset because the i64 encoder asserts signedness).

use std::io::{self, Write};

use crate::sql::exec::ColMeta;
use crate::sql::storage::schema::{format_decimal, SqlType, Value};
use crate::sql::temporal::{self, MICROS_PER_DAY};
use opensrv_mysql::{Column, ColumnFlags, ColumnType, ParamValue, ToMysqlValue, ValueInner};

/// Engine type of one decoded parameter, or a human-readable rejection
/// reason for the temporal types the engine cannot store.
pub fn param_to_value(pv: &ParamValue) -> Result<Value, String> {
    inner_to_value(pv.value.into_inner(), pv.coltype)
}

/// Core mapping, split out so every [`ValueInner`] variant is directly
/// constructible in unit tests (`ParamValue` has no public constructor).
fn inner_to_value(inner: ValueInner<'_>, coltype: ColumnType) -> Result<Value, String> {
    match inner {
        ValueInner::NULL => Ok(Value::Null),
        ValueInner::Int(i) => Ok(Value::Int(i)),
        ValueInner::UInt(u) => {
            // BIGINT UNSIGNED above i64::MAX loses exactness; degrade to
            // DOUBLE rather than wrapping (mirrors MySQL's own lossy cast).
            if u <= i64::MAX as u64 {
                Ok(Value::Int(u as i64))
            } else {
                Ok(Value::Double(u as f64))
            }
        }
        ValueInner::Double(f) => Ok(Value::Double(f)),
        ValueInner::Bytes(b) if coltype == ColumnType::MYSQL_TYPE_NEWDECIMAL => {
            let s = std::str::from_utf8(b)
                .map_err(|_| "Incorrect DECIMAL value: parameter is not utf8".to_string())?;
            Value::parse_decimal(s)
        }
        ValueInner::Bytes(b) => match std::str::from_utf8(b) {
            Ok(s) => Ok(Value::Str(s.to_string())),
            Err(_) => Ok(Value::Bytes(b.to_vec())),
        },
        // opensrv already consumed the length byte; the payloads are the
        // date/datetime binary forms (see opensrv value/decode.rs).
        ValueInner::Date(b) => date_param(b),
        ValueInner::Datetime(b) => datetime_param(b),
        // TIME has no engine representation; keep the rejection loud.
        ValueInner::Time(_) => Err(format!(
            "TIME parameters are not supported (column type {:?})",
            coltype
        )),
    }
}

/// The MySQL zero date ('0000-00-00') has no year-0001..=9999 civil
/// spelling in the engine's model, so it cannot be stored faithfully.
const ZERO_DATE_PARAM: &str = "zero DATE/DATETIME parameters are not supported";

/// Binary DATE parameter: 0 bytes (the zero date) or 4 bytes
/// `u16 year LE, u8 month, u8 day`.
fn date_param(b: &[u8]) -> Result<Value, String> {
    let ymd = ymd_param(b, "DATE")?;
    match b.len() {
        0 => Err(ZERO_DATE_PARAM.to_string()),
        4 => temporal::days_from_civil(ymd.0, ymd.1, ymd.2)
            .map(Value::Date)
            .ok_or_else(|| incorrect_param("DATE", ymd)),
        n => Err(format!("malformed DATE parameter: {n} bytes")),
    }
}

/// Binary DATETIME/TIMESTAMP parameter: the y/m/d prefix (4 bytes),
/// optionally followed by `h, mi, s` (7 bytes) and `u32 micros LE`
/// (11 bytes); 0 bytes is the zero date.
fn datetime_param(b: &[u8]) -> Result<Value, String> {
    let (y, m, d) = ymd_param(b, "DATETIME")?;
    let (secs, micros) = match b.len() {
        0 => return Err(ZERO_DATE_PARAM.to_string()),
        4 => (0, 0),
        7 => (hms_param(b)?, 0),
        11 => (
            hms_param(b)?,
            u32::from_le_bytes([b[7], b[8], b[9], b[10]]),
        ),
        n => return Err(format!("malformed DATETIME parameter: {n} bytes")),
    };
    let days =
        temporal::days_from_civil(y, m, d).ok_or_else(|| incorrect_param("DATETIME", (y, m, d)))?;
    Ok(Value::DateTime(
        days * MICROS_PER_DAY + secs * 1_000_000 + i64::from(micros),
    ))
}

/// `u16 year LE, u8 month, u8 day` at the head of a temporal parameter
/// (all-zero at length 0, the zero date).
fn ymd_param(b: &[u8], domain: &str) -> Result<(i64, u32, u32), String> {
    if b.is_empty() {
        return Ok((0, 0, 0));
    }
    let head: [u8; 4] = b
        .get(..4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| format!("malformed {domain} parameter: {} bytes", b.len()))?;
    Ok((
        i64::from(u16::from_le_bytes([head[0], head[1]])),
        u32::from(head[2]),
        u32::from(head[3]),
    ))
}

/// Seconds-of-day of the `h, mi, s` bytes at 4..=6 of a 7/11-byte
/// temporal parameter (None-equivalent becomes a loud rejection).
fn hms_param(b: &[u8]) -> Result<i64, String> {
    let (h, m, s) = (b[4], b[5], b[6]);
    if h > 23 || m > 59 || s > 59 {
        return Err(format!("Incorrect DATETIME value: {h:02}:{m:02}:{s:02}"));
    }
    Ok(i64::from(h) * 3600 + i64::from(m) * 60 + i64::from(s))
}

fn incorrect_param(domain: &str, (y, m, d): (i64, u32, u32)) -> String {
    format!("Incorrect {domain} value: '{y:04}-{m:02}-{d:02}'")
}

/// Wire type for one engine type. Mirrors `TableSchema::mysql_type`
/// (schema.rs) without reaching into per-table state.
pub fn sql_type_to_mysql(t: SqlType) -> ColumnType {
    match t {
        SqlType::Bool => ColumnType::MYSQL_TYPE_TINY,
        SqlType::Int => ColumnType::MYSQL_TYPE_LONGLONG,
        SqlType::Double => ColumnType::MYSQL_TYPE_DOUBLE,
        // DECIMAL rides MySQL's own NEWDECIMAL wire type; cells are the
        // fixed-point text spelling in both protocols.
        SqlType::Decimal { .. } => ColumnType::MYSQL_TYPE_NEWDECIMAL,
        SqlType::Date => ColumnType::MYSQL_TYPE_DATE,
        SqlType::DateTime => ColumnType::MYSQL_TYPE_DATETIME,
        SqlType::VarChar => ColumnType::MYSQL_TYPE_VAR_STRING,
        SqlType::Blob => ColumnType::MYSQL_TYPE_BLOB,
        // No dedicated MySQL vector wire type yet: vector columns
        // announce as BLOB and cells ride the canonical text form
        // (see `conv_bin::Cell`); a typed binary form is future work.
        SqlType::Vector { .. } => ColumnType::MYSQL_TYPE_BLOB,
    }
}

/// One resultset column descriptor: engine type -> wire type, no flags.
/// Used where nothing is known about nullability (placeholders) and by
/// the tests; real result columns go through [`colmetas_to_columns`],
/// which mirrors the schema's declared flags.
pub fn sql_type_column(name: &str, table: &str, t: SqlType) -> Column {
    column_with(name, table, t, ColumnFlags::empty())
}

/// One resultset column descriptor with explicit wire flags. Flags must
/// never overclaim: opensrv's binary encoder rejects a NULL cell for a
/// NOT_NULL-flagged column, so only plain table columns with known
/// schema flags may set them.
///
/// opensrv-mysql 0.7.0's `Column` carries no `column_length`/`decimals`
/// fields -- its writer hardcodes length 1024 and decimals 0x00 -- so
/// NEWDECIMAL columns announce themselves by type alone; clients read
/// the scale off the cell text (MySQL's own NEWDECIMAL wire form).
fn column_with(name: &str, table: &str, t: SqlType, colflags: ColumnFlags) -> Column {
    Column {
        table: table.to_string(),
        column: name.to_string(),
        coltype: sql_type_to_mysql(t),
        colflags,
    }
}

/// Resultset descriptors for an executor `ColMeta` list. The wire flags
/// mirror the metadata exactly: a non-nullable column is NOT_NULL, a
/// primary-key column is PRI_KEY (which a pk always is, being NOT NULL).
pub fn colmetas_to_columns(cols: &[ColMeta]) -> Vec<Column> {
    cols.iter()
        .map(|c| {
            let mut flags = ColumnFlags::empty();
            if !c.nullable {
                flags |= ColumnFlags::NOT_NULL_FLAG;
            }
            if c.primary {
                flags |= ColumnFlags::PRI_KEY_FLAG;
            }
            column_with(&c.name, &c.table, c.sql_type, flags)
        })
        .collect()
}

/// Placeholder-parameter descriptors (`?` markers have no declared type
/// until EXECUTE supplies values).
pub fn placeholder_columns(n: usize) -> Vec<Column> {
    (0..n)
        .map(|_| sql_type_column("?", "", SqlType::VarChar))
        .collect()
}

/// One DATE cell: days since 1970-01-01. Text protocol emits the
/// canonical `YYYY-MM-DD`; binary requires a MYSQL_TYPE_DATE column
/// (mirrors opensrv's own chrono `NaiveDate` impl).
#[derive(Debug)]
pub(super) struct DateCell(pub i64);

impl ToMysqlValue for DateCell {
    fn to_mysql_text<W: Write>(&self, w: &mut W) -> io::Result<()> {
        write_lenenc_text(w, temporal::format_date(self.0).as_bytes())
    }

    fn to_mysql_bin<W: Write>(&self, w: &mut W, c: &Column) -> io::Result<()> {
        match c.coltype {
            ColumnType::MYSQL_TYPE_DATE => {
                let Some((y, m, d)) = temporal::civil_from_days(self.0) else {
                    return Err(bad_col(self, c));
                };
                w.write_all(&[4u8])?;
                w.write_all(&(y as u16).to_le_bytes())?;
                w.write_all(&[m as u8, d as u8])
            }
            _ => Err(bad_col(self, c)),
        }
    }
}

/// One DATETIME/TIMESTAMP cell: microseconds since the epoch. Fraction
/// is omitted from both wire forms when zero (opensrv's `NaiveDateTime`
/// behavior).
#[derive(Debug)]
pub(super) struct DateTimeCell(pub i64);

impl ToMysqlValue for DateTimeCell {
    fn to_mysql_text<W: Write>(&self, w: &mut W) -> io::Result<()> {
        write_lenenc_text(w, temporal::format_datetime(self.0).as_bytes())
    }

    fn to_mysql_bin<W: Write>(&self, w: &mut W, c: &Column) -> io::Result<()> {
        match c.coltype {
            ColumnType::MYSQL_TYPE_DATETIME | ColumnType::MYSQL_TYPE_TIMESTAMP => {
                let days = self.0.div_euclid(MICROS_PER_DAY);
                let rem = self.0.rem_euclid(MICROS_PER_DAY);
                let (secs, micros) = (rem / 1_000_000, rem % 1_000_000);
                let Some((y, m, d)) = temporal::civil_from_days(days) else {
                    return Err(bad_col(self, c));
                };
                w.write_all(&[if micros == 0 { 7u8 } else { 11u8 }])?;
                w.write_all(&(y as u16).to_le_bytes())?;
                w.write_all(&[
                    m as u8,
                    d as u8,
                    (secs / 3600) as u8,
                    ((secs / 60) % 60) as u8,
                    (secs % 60) as u8,
                ])?;
                if micros != 0 {
                    w.write_all(&(micros as u32).to_le_bytes())?;
                }
                Ok(())
            }
            _ => Err(bad_col(self, c)),
        }
    }
}

/// One DECIMAL cell: fixed-point mantissa + scale. Both wire forms
/// carry the canonical decimal text (`schema::format_decimal`), exactly
/// how MySQL ships NEWDECIMAL -- the binary protocol also embeds the
/// length-prefixed string.
#[derive(Debug)]
pub(super) struct DecimalCell(pub i128, pub u8);

impl ToMysqlValue for DecimalCell {
    fn to_mysql_text<W: Write>(&self, w: &mut W) -> io::Result<()> {
        write_lenenc_text(w, format_decimal(self.0, self.1).as_bytes())
    }

    fn to_mysql_bin<W: Write>(&self, w: &mut W, c: &Column) -> io::Result<()> {
        match c.coltype {
            ColumnType::MYSQL_TYPE_NEWDECIMAL => {
                write_lenenc_text(w, format_decimal(self.0, self.1).as_bytes())
            }
            _ => Err(bad_col(self, c)),
        }
    }
}

/// Length-prefixed text cell: one length byte + payload. Temporal
/// spellings are at most 26 bytes and decimal cells at most ~41, well
/// inside the one-byte lenenc range (< 252), which is exactly what
/// opensrv's `write_lenenc_str` emits for our sizes.
pub(super) fn write_lenenc_text<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() >= 252 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "text cell exceeds one-byte lenenc length",
        ));
    }
    w.write_all(&[bytes.len() as u8])?;
    w.write_all(bytes)
}

/// opensrv's own value/column-type mismatch error style (encode.rs).
pub(super) fn bad_col(v: &impl std::fmt::Debug, c: &Column) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("tried to use {v:?} as {:?}", c.coltype),
    )
}

#[cfg(test)]
#[path = "conv_tests.rs"]
mod tests;
