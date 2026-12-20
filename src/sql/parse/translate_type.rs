//! Column typing of CREATE TABLE: sqlparser data types and column
//! options to the engine's narrow `SqlType`/`ColumnSpec` IR (split out
//! of `translate.rs` to keep file sizes in budget).
//!
//! Anything the engine cannot store is rejected here with a loud
//! unsupported error naming the accepted set, so the executor only ever
//! sees representable shapes.

use sqlparser::ast::{
    ColumnDef as SqlColumnDef, ColumnOption, DataType, ExactNumberInfo, ObjectName, ObjectNamePart,
};

use crate::sql::parse::ast::ColumnSpec;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::schema::SqlType;
use crate::sql::storage::vector::MAX_VECTOR_DIM;

/// One column of a CREATE TABLE: the typed spec plus `(is_pk, is_unique)`
/// flags for inline `PRIMARY KEY` / `UNIQUE` column constraints.
pub fn translate_column(col: &SqlColumnDef) -> SqlResult<(ColumnSpec, bool, bool)> {
    let sql_type = translate_type(&col.data_type)?;
    let mut nullable = true;
    let mut pk = false;
    let mut unique = false;
    let mut auto_increment = false;
    let mut default = None;
    let mut checks = Vec::new();
    let mut foreign_keys = Vec::new();
    for opt in &col.options {
        match &opt.option {
            ColumnOption::Null => nullable = true,
            ColumnOption::NotNull => nullable = false,
            ColumnOption::PrimaryKey(pkc) => {
                pk = true;
                nullable = false;
                if pkc
                    .index_name
                    .as_ref()
                    .is_some_and(|n| n.value.eq_ignore_ascii_case("AUTOINCREMENT"))
                {
                    auto_increment = true;
                }
            }
            ColumnOption::Unique(_) => {
                unique = true;
            }
            ColumnOption::Default(expr) => {
                default = Some(
                    crate::sql::parse::translate_sqlite::translate_column_default(expr, sql_type)?,
                );
            }
            ColumnOption::Comment(_) => {}
            ColumnOption::Check(chk) => {
                checks.push(crate::sql::storage::schema::CheckDef {
                    name: chk.name.as_ref().map(|n| n.value.clone()),
                    expr_sql: chk.expr.to_string(),
                });
            }
            ColumnOption::ForeignKey(fk) => {
                foreign_keys.push(
                    crate::sql::parse::translate_trigger::translate_fk_constraint(
                        fk,
                        Some(&col.name.value),
                    )?,
                );
            }
            ColumnOption::DialectSpecific(_)
                if opt.to_string().eq_ignore_ascii_case("AUTO_INCREMENT")
                    || opt.to_string().eq_ignore_ascii_case("AUTOINCREMENT") =>
            {
                auto_increment = true;
            }
            _ => {
                return Err(SqlError::unsupported(format!(
                    "column option {}",
                    opt.option
                )))
            }
        }
    }
    if nullable
        && matches!(
            default,
            Some(crate::sql::storage::schema::ColumnDefault::Literal(
                crate::sql::storage::schema::Value::Null
            ))
        )
    {
        default = None;
    }
    Ok((
        ColumnSpec {
            name: col.name.value.clone(),
            sql_type,
            nullable,
            auto_increment,
            default,
            checks,
            foreign_keys,
        },
        pk,
        unique,
    ))
}

pub fn translate_type(t: &DataType) -> SqlResult<SqlType> {
    use DataType::*;
    Ok(match t {
        Bool | Boolean => SqlType::Bool,
        TinyInt(_) | Int2(_) | SmallInt(_) | MediumInt(_) | Int(_) | Int4(_) | Integer(_)
        | Int8(_) | BigInt(_) => SqlType::Int,
        Float(_) | Float4 | Real | Double(_) | Float8 | DoublePrecision => SqlType::Double,
        Varchar(_) | CharVarying(_) | Char(_) | Character(_) | CharacterVarying(_) | Text
        | TinyText | MediumText | LongText | String(_) => SqlType::VarChar,
        Varbinary(_) | Binary(_) | Blob(_) | TinyBlob | MediumBlob | LongBlob | Bytea => {
            SqlType::Blob
        }
        // DATE is days since the epoch, DATETIME microseconds (see
        // `temporal`); TIMESTAMP parses as DATETIME. The optional fsp
        // is ignored -- storage is always microsecond precision.
        Date => SqlType::Date,
        Datetime(_) | Timestamp(_, _) => SqlType::DateTime,
        // DECIMAL/DEC/NUMERIC share one exact fixed-point type. A bare
        // DECIMAL is MySQL's DECIMAL(10,0); precision must fit the i128
        // mantissa (<= 38 digits) and scale must not exceed precision.
        Decimal(info) | Dec(info) | Numeric(info) => decimal_type(info)?,
        // sqlparser hands types it does not know (VECTOR(N)) over as
        // `Custom(ObjectName, modifiers)`; vector is the one custom
        // spelling the engine accepts.
        Custom(name, mods) => custom_type(name, mods)?,
        other => {
            return Err(SqlError::unsupported(format!(
                "column type {other} (v1: BOOL/INT/DOUBLE/DECIMAL/VARCHAR/BLOB/DATE/DATETIME/TIMESTAMP/VECTOR)"
            )))
        }
    })
}

/// Custom (unknown-to-sqlparser) type names: `VECTOR(N)` (any letter
/// case) with exactly one dimension argument maps to the engine's
/// vector type; anything else stays the loud unsupported error.
fn custom_type(name: &ObjectName, mods: &[String]) -> SqlResult<SqlType> {
    let single = match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => id.value.clone(),
        _ => String::new(),
    };
    if !single.eq_ignore_ascii_case("vector") && !single.eq_ignore_ascii_case("f32_blob") {
        return Err(SqlError::unsupported(format!(
            "column type {single} (v1: BOOL/INT/DOUBLE/DECIMAL/VARCHAR/BLOB/DATE/DATETIME/TIMESTAMP/VECTOR)"
        )));
    }
    let [dim] = mods else {
        return Err(SqlError::unsupported(
            "column type VECTOR needs exactly one dimension: VECTOR(N)",
        ));
    };
    let dim: u32 = dim
        .trim()
        .parse()
        .map_err(|_| SqlError::unsupported(format!("VECTOR dimension '{dim}' is not a number")))?;
    if !(1..=MAX_VECTOR_DIM).contains(&dim) {
        return Err(SqlError::unsupported(format!(
            "VECTOR dimension {dim} out of range 1..={MAX_VECTOR_DIM}"
        )));
    }
    Ok(SqlType::Vector { dim })
}

/// DECIMAL width/scale: bare = (10,0); precision 1..=38, scale 0..=precision.
fn decimal_type(info: &ExactNumberInfo) -> SqlResult<SqlType> {
    let (precision, scale) = match info {
        ExactNumberInfo::None => (10i64, 0i64),
        ExactNumberInfo::Precision(p) => (*p as i64, 0),
        ExactNumberInfo::PrecisionAndScale(p, s) => (*p as i64, *s),
    };
    if !(1..=38).contains(&precision) {
        return Err(SqlError::unsupported(format!(
            "DECIMAL precision {precision} out of range 1..=38"
        )));
    }
    if !(0..=precision).contains(&scale) {
        return Err(SqlError::unsupported(format!(
            "DECIMAL scale {scale} out of range 0..={precision}"
        )));
    }
    Ok(SqlType::Decimal {
        precision: precision as u8,
        scale: scale as u8,
    })
}
