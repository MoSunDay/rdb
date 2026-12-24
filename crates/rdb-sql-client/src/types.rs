//! Public SQL values, structured errors, row/rowset cursors, typed extraction
//! (`FromRdbValue`), and positional parameter conversions (`IntoParams` /
//! `params_from_iter`).

use std::fmt;

use rdb::embedded::{EmbeddedError, EmbeddedRow, EmbeddedRows, EmbeddedValue};

/// Typed SQL value mirrored across Embedded, UnixSocket, and Cluster modes.
#[derive(Debug, Clone, PartialEq)]
pub enum RdbValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<i64> for RdbValue {
    fn from(v: i64) -> Self {
        Self::Integer(v)
    }
}
impl From<i32> for RdbValue {
    fn from(v: i32) -> Self {
        Self::Integer(i64::from(v))
    }
}
impl From<u32> for RdbValue {
    fn from(v: u32) -> Self {
        Self::Integer(i64::from(v))
    }
}
impl From<bool> for RdbValue {
    fn from(v: bool) -> Self {
        Self::Integer(i64::from(v))
    }
}
impl From<f64> for RdbValue {
    fn from(v: f64) -> Self {
        Self::Real(v)
    }
}
impl From<f32> for RdbValue {
    fn from(v: f32) -> Self {
        Self::Real(f64::from(v))
    }
}
impl From<i16> for RdbValue {
    fn from(v: i16) -> Self {
        Self::Integer(i64::from(v))
    }
}
impl From<u16> for RdbValue {
    fn from(v: u16) -> Self {
        Self::Integer(i64::from(v))
    }
}
impl From<usize> for RdbValue {
    fn from(v: usize) -> Self {
        Self::Integer(v as i64)
    }
}
impl From<&String> for RdbValue {
    fn from(v: &String) -> Self {
        Self::Text(v.clone())
    }
}
impl From<String> for RdbValue {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}
impl From<&str> for RdbValue {
    fn from(v: &str) -> Self {
        Self::Text(v.to_string())
    }
}
impl From<Vec<u8>> for RdbValue {
    fn from(v: Vec<u8>) -> Self {
        Self::Blob(v)
    }
}
impl From<&[u8]> for RdbValue {
    fn from(v: &[u8]) -> Self {
        Self::Blob(v.to_vec())
    }
}
impl<T: Into<RdbValue>> From<Option<T>> for RdbValue {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(x) => x.into(),
            None => Self::Null,
        }
    }
}

pub(crate) fn to_embedded_value(v: &RdbValue) -> EmbeddedValue {
    match v {
        RdbValue::Null => EmbeddedValue::Null,
        RdbValue::Integer(i) => EmbeddedValue::Integer(*i),
        RdbValue::Real(f) => EmbeddedValue::Real(*f),
        RdbValue::Text(s) => EmbeddedValue::Text(s.clone()),
        RdbValue::Blob(b) => EmbeddedValue::Blob(b.clone()),
    }
}

pub(crate) fn from_embedded_value(v: EmbeddedValue) -> RdbValue {
    match v {
        EmbeddedValue::Null => RdbValue::Null,
        EmbeddedValue::Integer(i) => RdbValue::Integer(i),
        EmbeddedValue::Real(f) => RdbValue::Real(f),
        EmbeddedValue::Text(s) => RdbValue::Text(s),
        EmbeddedValue::Blob(b) => RdbValue::Blob(b),
    }
}

/// Structured driver error covering Turso / libSQL failure taxonomy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RdbError {
    Busy(String),
    BusySnapshot(String),
    Constraint(String),
    Corrupt(String),
    Io(String),
    QueryReturnedNoRows,
    ReadOnly(String),
    Auth(String),
    InvalidArgument(String),
    Protocol(String),
    Sql(String),
}

impl fmt::Display for RdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy(m) => write!(f, "busy: {m}"),
            Self::BusySnapshot(m) => write!(f, "busy snapshot: {m}"),
            Self::Constraint(m) => write!(f, "constraint violation: {m}"),
            Self::Corrupt(m) => write!(f, "corrupt database: {m}"),
            Self::Io(m) => write!(f, "io error: {m}"),
            Self::QueryReturnedNoRows => write!(f, "query returned no rows"),
            Self::ReadOnly(m) => write!(f, "read-only database: {m}"),
            Self::Auth(m) => write!(f, "auth error: {m}"),
            Self::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            Self::Protocol(m) => write!(f, "protocol error: {m}"),
            Self::Sql(m) => write!(f, "sql error: {m}"),
        }
    }
}

impl std::error::Error for RdbError {}

impl From<EmbeddedError> for RdbError {
    fn from(e: EmbeddedError) -> Self {
        match e {
            EmbeddedError::Busy(m) => Self::Busy(m),
            EmbeddedError::BusySnapshot(m) => Self::BusySnapshot(m),
            EmbeddedError::Constraint(m) => Self::Constraint(m),
            EmbeddedError::Corrupt(m) => Self::Corrupt(m),
            EmbeddedError::Io(m) => Self::Io(m),
            EmbeddedError::ReadOnly(m) => Self::ReadOnly(m),
            EmbeddedError::QueryReturnedNoRows => Self::QueryReturnedNoRows,
            EmbeddedError::InvalidArgument(m) => Self::InvalidArgument(m),
            EmbeddedError::Sql(m) => Self::Sql(m),
        }
    }
}

/// Typed extraction trait for [`RdbRow::get`].
pub trait FromRdbValue: Sized {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError>;
}

impl FromRdbValue for RdbValue {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        Ok(val.clone())
    }
}
impl FromRdbValue for i64 {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        match val {
            RdbValue::Integer(i) => Ok(*i),
            other => Err(RdbError::InvalidArgument(format!(
                "expected integer, got {other:?}"
            ))),
        }
    }
}
impl FromRdbValue for i32 {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        i64::from_rdb_value(val)?
            .try_into()
            .map_err(|_| RdbError::InvalidArgument("integer out of i32 range".into()))
    }
}
impl FromRdbValue for u64 {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        i64::from_rdb_value(val)?
            .try_into()
            .map_err(|_| RdbError::InvalidArgument("negative integer for u64".into()))
    }
}
impl FromRdbValue for bool {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        Ok(i64::from_rdb_value(val)? != 0)
    }
}
impl FromRdbValue for f64 {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        match val {
            RdbValue::Real(f) => Ok(*f),
            RdbValue::Integer(i) => Ok(*i as f64),
            other => Err(RdbError::InvalidArgument(format!(
                "expected float, got {other:?}"
            ))),
        }
    }
}
impl FromRdbValue for String {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        match val {
            RdbValue::Text(s) => Ok(s.clone()),
            other => Err(RdbError::InvalidArgument(format!(
                "expected text, got {other:?}"
            ))),
        }
    }
}
impl FromRdbValue for Vec<u8> {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        match val {
            RdbValue::Blob(b) => Ok(b.clone()),
            other => Err(RdbError::InvalidArgument(format!(
                "expected blob, got {other:?}"
            ))),
        }
    }
}
impl<T: FromRdbValue> FromRdbValue for Option<T> {
    fn from_rdb_value(val: &RdbValue) -> Result<Self, RdbError> {
        match val {
            RdbValue::Null => Ok(None),
            other => T::from_rdb_value(other).map(Some),
        }
    }
}

/// One materialized result row.
#[derive(Debug, Clone, PartialEq)]
pub struct RdbRow {
    pub columns: Vec<String>,
    pub values: Vec<RdbValue>,
}

impl RdbRow {
    pub fn get<T: FromRdbValue>(&self, idx: usize) -> Result<T, RdbError> {
        T::from_rdb_value(self.get_value(idx)?)
    }
    pub fn get_value(&self, idx: usize) -> Result<&RdbValue, RdbError> {
        self.values
            .get(idx)
            .ok_or_else(|| RdbError::InvalidArgument(format!("column index {idx} out of bounds")))
    }
    pub fn column_count(&self) -> usize {
        self.values.len()
    }
    pub fn column_name(&self, idx: usize) -> Option<&str> {
        self.columns.get(idx).map(String::as_str)
    }
}

impl From<EmbeddedRow> for RdbRow {
    fn from(r: EmbeddedRow) -> Self {
        Self {
            columns: r.columns,
            values: r.values.into_iter().map(from_embedded_value).collect(),
        }
    }
}

/// Materialized rowset cursor mirroring `turso::Rows` / `libsql::Rows`.
#[derive(Debug, Clone, PartialEq)]
pub struct RdbRows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<RdbValue>>,
    pub cursor: usize,
}

impl RdbRows {
    pub fn next_row(&mut self) -> Option<RdbRow> {
        if self.cursor >= self.rows.len() {
            return None;
        }
        let idx = self.cursor;
        self.cursor += 1;
        Some(RdbRow {
            columns: self.columns.clone(),
            values: self.rows[idx].clone(),
        })
    }
    pub async fn next(&mut self) -> Result<Option<RdbRow>, RdbError> {
        Ok(self.next_row())
    }
    pub fn collect_all(mut self) -> Vec<RdbRow> {
        let mut out = Vec::with_capacity(self.rows.len().saturating_sub(self.cursor));
        while let Some(r) = self.next_row() {
            out.push(r);
        }
        out
    }
    pub fn columns(&self) -> &[String] {
        &self.columns
    }
    pub fn column_names(&self) -> Vec<String> {
        self.columns.clone()
    }
}

impl From<EmbeddedRows> for RdbRows {
    fn from(r: EmbeddedRows) -> Self {
        Self {
            columns: r.columns,
            rows: r
                .rows
                .into_iter()
                .map(|row| row.into_iter().map(from_embedded_value).collect())
                .collect(),
            cursor: r.cursor,
        }
    }
}

/// Positional parameter conversion trait (`()`, `params![...]`, `Vec<RdbValue>`,
/// `&[RdbValue]`, `params_from_iter(...)`).
pub trait IntoParams {
    fn into_params(self) -> Vec<RdbValue>;
}

impl IntoParams for () {
    fn into_params(self) -> Vec<RdbValue> {
        Vec::new()
    }
}
impl IntoParams for Vec<RdbValue> {
    fn into_params(self) -> Vec<RdbValue> {
        self
    }
}
impl IntoParams for &[RdbValue] {
    fn into_params(self) -> Vec<RdbValue> {
        self.to_vec()
    }
}
impl<T: Into<RdbValue>, const N: usize> IntoParams for [T; N] {
    fn into_params(self) -> Vec<RdbValue> {
        self.into_iter().map(Into::into).collect()
    }
}
impl From<&i64> for RdbValue {
    fn from(v: &i64) -> Self {
        Self::Integer(*v)
    }
}
impl From<&i32> for RdbValue {
    fn from(v: &i32) -> Self {
        Self::Integer(i64::from(*v))
    }
}
impl From<&bool> for RdbValue {
    fn from(v: &bool) -> Self {
        Self::Integer(i64::from(*v))
    }
}
impl From<&f64> for RdbValue {
    fn from(v: &f64) -> Self {
        Self::Real(*v)
    }
}
impl From<&&str> for RdbValue {
    fn from(v: &&str) -> Self {
        Self::Text((*v).to_string())
    }
}
impl<T: Clone + Into<RdbValue>> From<&Option<T>> for RdbValue {
    fn from(v: &Option<T>) -> Self {
        match v {
            Some(x) => x.clone().into(),
            None => Self::Null,
        }
    }
}

/// Build a positional parameter list from any iterator (mirrors `libsql::params_from_iter`).
pub fn params_from_iter<I, T>(iter: I) -> Vec<RdbValue>
where
    I: IntoIterator<Item = T>,
    T: Into<RdbValue>,
{
    iter.into_iter().map(Into::into).collect()
}

macro_rules! impl_tuple_params {
    ($($name:ident : $idx:tt),+) => {
        impl<$($name: Into<RdbValue>),+> IntoParams for ($($name,)+) {
            fn into_params(self) -> Vec<RdbValue> {
                vec![$(self.$idx.into()),+]
            }
        }
    };
}
impl_tuple_params!(A: 0);
impl_tuple_params!(A: 0, B: 1);
impl_tuple_params!(A: 0, B: 1, C: 2);
impl_tuple_params!(A: 0, B: 1, C: 2, D: 3);
impl_tuple_params!(A: 0, B: 1, C: 2, D: 3, E: 4);
impl_tuple_params!(A: 0, B: 1, C: 2, D: 3, E: 4, F: 5);
impl_tuple_params!(A: 0, B: 1, C: 2, D: 3, E: 4, F: 5, G: 6);
impl_tuple_params!(A: 0, B: 1, C: 2, D: 3, E: 4, F: 5, G: 6, H: 7);
