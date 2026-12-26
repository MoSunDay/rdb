//! SQL table schemas: the catalog payload replicated through raft.
//!
//! Pure data types only; loading/persisting lives in `catalog.rs`, physical
//! row encoding in `row.rs`. Types are deliberately narrowed for v1: the
//! temporal domain is DATE/DATETIME (TIMESTAMP parses as DATETIME) via
//! `temporal`, and DECIMAL stores exact fixed-point `i128` mantissas (the
//! exact-arithmetic executor paths land in a follow-up batch); TIME is
//! still rejected at parse time with a clear unsupported error instead of
//! mis-storing it.

use serde::{Deserialize, Serialize};

pub use super::constraints_schema::*;

/// Max scale of a DECIMAL value (mantissa stays inside `i128`).
pub const MAX_DECIMAL_SCALE: u8 = 38;

/// Column value domain of the SQL engine (v1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SqlType {
    Bool,
    Int,
    Double,
    /// Exact fixed-point decimal. `scale` digits live behind the point;
    /// `precision` is the declared column width (1..=38, validated at
    /// DDL time) and is metadata only -- stored values are bounded by
    /// the `i128` mantissa, not by precision.
    Decimal {
        precision: u8,
        scale: u8,
    },
    Date,
    DateTime,
    VarChar,
    Blob,
    /// Fixed-width float vector of exactly `dim` f32 elements
    /// (1..=4096, validated at DDL time). Equality-only domain: no
    /// pk/index membership, no ordering (see `storage::vector`).
    Vector {
        dim: u32,
    },
}

/// A runtime value. `Null` is its own variant (SQL three-valued logic).
///
/// `PartialEq` is hand-rolled (not derived) so vectors compare
/// BYTEWISE on their f32 payloads: two vectors are equal only when
/// every element's bit pattern matches (0.0 != -0.0, NaN-vectors never
/// equal). Every other variant keeps derived semantics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    /// Fixed-point decimal: mantissa already scaled by `10^scale`
    /// (`1.23` at scale 2 is `123`). `scale <= MAX_DECIMAL_SCALE`.
    Decimal(i128, u8),
    /// Days since 1970-01-01 (see `temporal`).
    Date(i64),
    /// Microseconds since the epoch (see `temporal`).
    DateTime(i64),
    Str(String),
    Bytes(Vec<u8>),
    /// Fixed-width float vector; the dimension lives in the column
    /// schema, the value carries only the elements.
    Vector(Vec<f32>),
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        use Value::*;
        match (self, other) {
            (Vector(a), Vector(b)) => super::vector::bits_equal(a, b),
            (Null, Null) => true,
            (Bool(a), Bool(b)) => a == b,
            (Int(a), Int(b)) => a == b,
            (Double(a), Double(b)) => a == b,
            (Decimal(a, sa), Decimal(b, sb)) => a == b && sa == sb,
            (Date(a), Date(b)) => a == b,
            (DateTime(a), DateTime(b)) => a == b,
            (Str(a), Str(b)) => a == b,
            (Bytes(a), Bytes(b)) => a == b,
            _ => false,
        }
    }
}

/// Render one fixed-point decimal in canonical SQL form: integer digits,
/// a `.` and exactly `scale` fraction digits (zero-padded). `scale 0`
/// has no point, and `-0` never appears (the mantissa carries the
/// sign). Pure formatting, shared by result rendering, literal display
/// and the MySQL wire layer.
pub fn format_decimal(mantissa: i128, scale: u8) -> String {
    if scale == 0 {
        return mantissa.to_string();
    }
    let neg = mantissa < 0;
    let digits = mantissa.unsigned_abs().to_string();
    let scale = scale as usize;
    let int_len = digits.len().saturating_sub(scale);
    let mut out = String::with_capacity(digits.len() + 3);
    if neg {
        out.push('-');
    }
    if int_len == 0 {
        out.push('0');
    } else {
        out.push_str(&digits[..int_len]);
    }
    out.push('.');
    for _ in digits.len()..scale {
        out.push('0');
    }
    out.push_str(&digits[int_len..]);
    out
}

impl Value {
    /// SQL type of a non-null value (Null has none; callers decide).
    /// Decimal reports the nominal maximum precision: a value carries
    /// only its scale, and precision is column metadata (see
    /// [`SqlType::Decimal`]).
    pub fn sql_type(&self) -> Option<SqlType> {
        match self {
            Value::Null => None,
            Value::Bool(_) => Some(SqlType::Bool),
            Value::Int(_) => Some(SqlType::Int),
            Value::Double(_) => Some(SqlType::Double),
            Value::Decimal(_, scale) => Some(SqlType::Decimal {
                precision: MAX_DECIMAL_SCALE,
                scale: *scale,
            }),
            Value::Date(_) => Some(SqlType::Date),
            Value::DateTime(_) => Some(SqlType::DateTime),
            Value::Str(_) => Some(SqlType::VarChar),
            Value::Bytes(_) => Some(SqlType::Blob),
            // The nominal dimension of THIS value; column widths are
            // checked where the schema is known (see `vector::coerce`).
            Value::Vector(v) => Some(SqlType::Vector {
                dim: v.len() as u32,
            }),
        }
    }

    /// Parse a fixed-point decimal string (`[-]digits[.digits]`) into a
    /// [`Value::Decimal`]: the scale is the fraction digit count and the
    /// mantissa is the digits scaled by `10^scale`. Pure function, shared
    /// by literal coercion and the MySQL wire layer. Errors name the
    /// offender; scale beyond [`MAX_DECIMAL_SCALE`] is rejected.
    pub fn parse_decimal(s: &str) -> Result<Value, String> {
        let body = s
            .strip_prefix('+')
            .or_else(|| s.strip_prefix('-'))
            .unwrap_or(s);
        let neg = s.starts_with('-');
        let (int_part, frac_part) = match body.split_once('.') {
            Some((i, f)) => (i, f),
            None => (body, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return Err(format!("truncated DECIMAL value: '{s}'"));
        }
        if !int_part
            .bytes()
            .chain(frac_part.bytes())
            .all(|b| b.is_ascii_digit())
        {
            return Err(format!("incorrect DECIMAL value: '{s}'"));
        }
        let scale = frac_part.len() as u64;
        if scale > MAX_DECIMAL_SCALE as u64 {
            return Err(format!(
                "DECIMAL scale {} exceeds maximum {}",
                scale, MAX_DECIMAL_SCALE
            ));
        }
        // The digit fold over int+frac parts is already scaled: "12.345"
        // folds to 12345 at scale 3.
        let mantissa: u128 = int_part
            .bytes()
            .chain(frac_part.bytes())
            .try_fold(0u128, |acc, b| {
                acc.checked_mul(10)?.checked_add(u128::from(b - b'0'))
            })
            .ok_or_else(|| format!("DECIMAL value out of range: '{s}'"))?;
        let signed = if neg {
            // `1u128 << 127` has no positive i128 representation; the
            // unsigned fold still reaches it, so map it to i128::MIN.
            if mantissa == 1u128 << 127 {
                Some(i128::MIN)
            } else {
                i128::try_from(mantissa).ok().and_then(|m| m.checked_neg())
            }
        } else {
            i128::try_from(mantissa).ok()
        };
        let mantissa = signed.ok_or_else(|| format!("DECIMAL value out of range: '{s}'"))?;
        Ok(Value::Decimal(mantissa, scale as u8))
    }
}

/// Persisted column DEFAULT specification (03-2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ColumnDefault {
    Literal(Value),
    DatetimeNow,
}

/// Format current UTC wall-clock timestamp as SQLite `datetime('now')` (`YYYY-MM-DD HH:MM:SS`).
pub fn format_utc_datetime_now() -> String {
    let whole_sec_us = (crate::sql::temporal::now_micros() / 1_000_000) * 1_000_000;
    crate::sql::temporal::format_datetime(whole_sec_us)
}

/// Evaluate a column's DEFAULT expression for INSERT omission or ALTER TABLE ADD COLUMN lazy read.
pub fn eval_column_default(col: &ColumnDef) -> Option<Value> {
    match col.default.as_ref()? {
        ColumnDefault::Literal(v) => Some(v.clone()),
        ColumnDefault::DatetimeNow => Some(match col.sql_type {
            SqlType::DateTime => Value::DateTime(crate::sql::temporal::now_micros()),
            SqlType::Date => Value::Date(crate::sql::temporal::today_days()),
            _ => Value::Str(format_utc_datetime_now()),
        }),
    }
}

/// One column of a table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    #[serde(rename = "type")]
    pub sql_type: SqlType,
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<ColumnDefault>,
}

fn default_true() -> bool {
    true
}

/// One column specification inside an index key (03-1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexColDef {
    pub name: String,
    #[serde(default = "default_true")]
    pub asc: bool,
    /// Optional SQL expression text for SQLite expression indexes (e.g. `json_extract(body, '$.k')`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr_sql: Option<String>,
}

/// One secondary/unique index (single-column, multi-column composite, or partial WHERE).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexDef {
    pub id: u32,
    pub name: String,
    /// Leading column name (retained for v1 JSON & single-column backward compatibility).
    pub column: String,
    /// Ordered key columns (empty in v1 catalog JSON => single ASC `column`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<IndexColDef>,
    pub unique: bool,
    /// Optional partial-index `WHERE` predicate SQL expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<String>,
    /// Present iff this is a vector (ANN) index: plain CREATE INDEX
    /// rejects VECTOR columns, so the two families never overlap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<crate::sql::index::vector::VectorIndexParams>,
    /// Verbatim CREATE [UNIQUE] INDEX SQL for SQLite `sqlite_schema` parity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_sql: Option<String>,
    /// Force `COMPOSITE_INDEX_NS_BIT | id` namespace when sharing a column with another index.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force_index_id_ns: bool,
}

impl IndexDef {
    /// Ordered key columns (falls back to single ASC `column` for v1 schemas).
    pub fn effective_columns(&self) -> Vec<IndexColDef> {
        if self.columns.is_empty() {
            vec![IndexColDef {
                name: self.column.clone(),
                asc: true,
                expr_sql: None,
            }]
        } else {
            self.columns.clone()
        }
    }

    /// True when the index uses the composite multi-column / directional / expression key codec.
    pub fn uses_composite_codec(&self) -> bool {
        self.columns.len() > 1 || self.columns.iter().any(|c| !c.asc || c.expr_sql.is_some())
    }

    /// True when physical keys use `COMPOSITE_INDEX_NS_BIT | id` instead of `col_pos`.
    pub fn uses_index_id_ns(&self) -> bool {
        self.uses_composite_codec() || self.predicate.is_some() || self.force_index_id_ns
    }
}

/// Table storage engine. Row = the MVCC row-store in RocksDB (the
/// default); Columnar = append-only versioned segment files + RocksDB
/// segment meta (kind 0x23). Old catalog JSON without the field
/// decodes as Row (`#[serde(default)]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Row,
    Columnar,
}

impl Engine {
    pub fn is_columnar(self) -> bool {
        matches!(self, Engine::Columnar)
    }
}

/// StarRocks table model of a table (Phase 3). `MySql` is the default
/// of pre-Phase-3 catalog JSON (`#[serde(default)]`): plain row-store
/// tables whose INSERT keeps the historical last-write-wins behavior.
/// `PrimaryKey` = StarRocks PK model mapped onto the row engine with
/// upsert INSERT (same pk -> whole-row replace, old index entries
/// cleared). `Duplicate` = StarRocks duplicate model mapped onto the
/// append-only columnar engine (no pk dedup; the first DUPLICATE KEY
/// column is recorded as the schema pk for metadata only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyModel {
    #[default]
    MySql,
    PrimaryKey,
    Duplicate,
}

/// `DISTRIBUTED BY HASH(cols) BUCKETS n` recorded in the schema.
/// Metadata only: rdb's physical distribution stays the engine's own
/// crc16 slot hashing (documented deviation, COMPAT.md) -- no bucket
/// scheduler and no partition pruning runs on these fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Distribution {
    pub columns: Vec<String>,
    pub buckets: u32,
}

/// Deserialize `pk`: new catalogs write an array (`["a","b"]`), old
/// catalogs wrote the single-column name as a bare string. Both load;
/// mixed-version rollout depends on exactly this widening (see
/// COMPAT.md).
fn de_string_or_vec<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        One(String),
        Many(Vec<String>),
    }
    match StringOrVec::deserialize(d)? {
        StringOrVec::One(s) => Ok(vec![s]),
        StringOrVec::Many(v) => Ok(v),
    }
}

/// A table schema, stored as JSON under `sql_catalog/<table>` (see
/// `catalog.rs`). `id` namespaces physical row keys: RENAME keeps it
/// (a catalog-only move, zero data copy) while TRUNCATE swaps it (the
/// old id's keys become unreachable, like a drop+recreate), so a
/// recreated or truncated table never reads the old table's rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableSchema {
    pub id: u32,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    /// Primary-key columns in declaration order (one for the classic
    /// single-column pk, more for `PRIMARY KEY(a,b)`; enforced at DDL
    /// time). Serialized as an array; old catalog JSON that carried a
    /// bare string decodes as the one-element vector.
    #[serde(deserialize_with = "de_string_or_vec")]
    pub pk: Vec<String>,

    /// AUTO_INCREMENT column name, when the table has one (MySQL
    /// server-side id allocation on INSERT; see `exec/sequence.rs`).
    /// Old catalog JSON without the field decodes as `None`.
    #[serde(default)]
    pub auto_increment: Option<String>,
    #[serde(default)]
    pub engine: Engine,
    #[serde(default)]
    pub indexes: Vec<IndexDef>,
    /// StarRocks table model (see [`KeyModel`]); old catalog JSON
    /// without the field decodes as `MySql` (the pre-Phase-3 engine).
    #[serde(default)]
    pub key_model: KeyModel,
    /// Parsed `DISTRIBUTED BY HASH(...) BUCKETS n`, metadata only.
    #[serde(default)]
    pub distribution: Option<Distribution>,
    /// Slot-free contiguous ordered keyspace flag (02-2): rows use `0x1F` and
    /// indexes use `0x1E` (zero 16,384 CRC16 slot scatter; aligned with ORkv).
    #[serde(default)]
    pub ordered_native: bool,
    /// Original column count recorded before the first `ALTER TABLE ADD COLUMN` (03-2),
    /// enabling O(1) lazy default padding for pre-ALTER `HEADER_LIVE` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_column_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<CheckDef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_keys: Vec<ForeignKeyDef>,
    /// Verbatim CREATE TABLE SQL for SQLite `sqlite_schema` / `PRAGMA table_info` parity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_sql: Option<String>,
}

impl TableSchema {
    /// Column position by (case-insensitive) name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        if let Some(pos) = self
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
        {
            return Some(pos);
        }
        if name.eq_ignore_ascii_case("rowid")
            || name.eq_ignore_ascii_case("_rowid_")
            || name.eq_ignore_ascii_case("oid")
        {
            if let Some(pos) = self.columns.iter().position(|c| c.name == "_rdb_rowid") {
                return Some(pos);
            }
            if self.pk.len() == 1 {
                if let Some(pos) = self
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&self.pk[0]))
                {
                    if self.columns[pos].sql_type == SqlType::Int {
                        return Some(pos);
                    }
                }
            }
        }
        None
    }

    pub fn column(&self, idx: usize) -> &ColumnDef {
        &self.columns[idx]
    }

    /// Primary-key column positions in declaration order.
    pub fn pk_indices(&self) -> Vec<usize> {
        self.pk
            .iter()
            .map(|p| {
                self.column_index(p)
                    .expect("schema validated at DDL: every pk column exists")
            })
            .collect()
    }

    /// True for a multi-column `PRIMARY KEY(a,b)`.
    pub fn is_composite_pk(&self) -> bool {
        self.pk.len() > 1
    }

    /// Position of the AUTO_INCREMENT column, if any (the name is
    /// validated to exist at DDL time, so this never misses).
    pub fn auto_increment_index(&self) -> Option<usize> {
        self.auto_increment
            .as_ref()
            .and_then(|c| self.column_index(c))
    }

    /// Storage type of the single primary-key column. Panics on a
    /// composite pk -- callers that must handle both use
    /// [`TableSchema::pk_types`]; a silent first-column pick would
    /// mis-decode every physical key.
    pub fn pk_type(&self) -> SqlType {
        assert!(
            self.pk.len() == 1,
            "pk_type() on a composite pk: use pk_types()"
        );
        self.columns[self.pk_indices()[0]].sql_type
    }

    /// Storage types of all pk columns, in pk order.
    pub fn pk_types(&self) -> Vec<SqlType> {
        self.pk_indices()
            .iter()
            .map(|&i| self.columns[i].sql_type)
            .collect()
    }

    pub fn index(&self, name: &str) -> Option<&IndexDef> {
        self.indexes
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(name))
    }

    pub fn index_of_column(&self, column: &str) -> Option<&IndexDef> {
        self.indexes
            .iter()
            .find(|i| i.column.eq_ignore_ascii_case(column))
    }

    /// MySQL `NOT NULL` flag helper for resultset column metadata.
    pub fn mysql_type(&self, idx: usize) -> opensrv_mysql::ColumnType {
        use opensrv_mysql::ColumnType as T;
        match self.columns[idx].sql_type {
            SqlType::Bool => T::MYSQL_TYPE_TINY,
            SqlType::Int => T::MYSQL_TYPE_LONGLONG,
            SqlType::Double => T::MYSQL_TYPE_DOUBLE,
            SqlType::Decimal { .. } => T::MYSQL_TYPE_NEWDECIMAL,
            SqlType::Date => T::MYSQL_TYPE_DATE,
            SqlType::DateTime => T::MYSQL_TYPE_DATETIME,
            SqlType::VarChar => T::MYSQL_TYPE_VAR_STRING,
            SqlType::Blob => T::MYSQL_TYPE_BLOB,
            // No MySQL wire type for vectors yet (the binary protocol
            // layer lands later): cells ship as the '[e,e,...]' text.
            SqlType::Vector { .. } => T::MYSQL_TYPE_BLOB,
        }
    }
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod schema_tests;
