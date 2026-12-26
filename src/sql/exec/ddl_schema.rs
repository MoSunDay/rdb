//! Table schema validation & construction helpers (split from `ddl.rs` in `20-4`).

use crate::sql::exec::show;
use crate::sql::parse::ast::ColumnSpec;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType, TableSchema};

/// Validate a CREATE TABLE body and build its schema (id supplied by
/// the caller: 0 while validating, the allocated id before the put).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_table_schema(
    id: u32,
    name: &str,
    columns: &[ColumnSpec],
    pk: Vec<String>,
    engine: Engine,
    starrocks: Option<&crate::sql::parse::starrocks::StarRocksModel>,
    checks: Vec<crate::sql::storage::schema::CheckDef>,
    foreign_keys: Vec<crate::sql::storage::schema::ForeignKeyDef>,
) -> SqlResult<TableSchema> {
    let mut s = build_schema(id, name, columns, &pk, engine, starrocks)?;
    for fk in &foreign_keys {
        for col_name in &fk.columns {
            if let Some(c) = s
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_name))
            {
                if matches!(
                    c.sql_type,
                    crate::sql::storage::schema::SqlType::Vector { .. }
                ) {
                    return Err(SqlError::new(
                        ErrorCode::NotSupported,
                        format!("foreign key on VECTOR column '{}' is not supported", c.name),
                    ));
                }
            }
        }
    }
    s.checks = checks;
    s.foreign_keys = foreign_keys;
    Ok(s)
}

pub fn build_schema(
    id: u32,
    name: &str,
    columns: &[ColumnSpec],
    pk: &[String],
    engine: Engine,
    starrocks: Option<&crate::sql::parse::starrocks::StarRocksModel>,
) -> SqlResult<TableSchema> {
    // StarRocks table models (Phase 3): DUPLICATE implies the
    // append-only columnar engine; PRIMARY KEY is the row-store upsert
    // model and cannot ride the columnar engine.
    let key_model = starrocks.map(|m| m.kind).unwrap_or(KeyModel::MySql);
    let engine = match (key_model, engine) {
        (KeyModel::Duplicate, _) => Engine::Columnar,
        (KeyModel::PrimaryKey, Engine::Columnar) => {
            return Err(SqlError::new(
                ErrorCode::NotSupported,
                "StarRocks PRIMARY KEY tables are row-store upsert tables \
                 (ENGINE=columnar is not supported)",
            ))
        }
        (_, e) => e,
    };
    // DISTRIBUTED BY columns must exist; buckets must be positive.
    // (Distribution is recorded metadata -- placement stays crc16.)
    if let Some(d) = starrocks.and_then(|m| m.distribution.as_ref()) {
        if d.buckets == 0 {
            return Err(SqlError::new(
                ErrorCode::Parse,
                "BUCKETS must be at least 1",
            ));
        }
        for c in &d.columns {
            if !columns.iter().any(|col| col.name.eq_ignore_ascii_case(c)) {
                return Err(SqlError::new(
                    ErrorCode::BadField,
                    format!("unknown column '{c}' in DISTRIBUTED BY"),
                ));
            }
        }
    }
    let pk_indices: Vec<usize> = pk
        .iter()
        .map(|p| {
            columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(p))
                .ok_or_else(|| {
                    SqlError::new(
                        ErrorCode::Parse,
                        format!("primary key column '{p}' not found"),
                    )
                })
        })
        .collect::<SqlResult<Vec<_>>>()?;
    // DECIMAL storage/encoding exists (W2.0 batch 1), but the key
    // encodings are not decimal-aware yet, so a DECIMAL pk is a loud
    // 1235 rejection rather than a mis-ordered keyspace.
    if pk_indices.len() == 1 && matches!(columns[pk_indices[0]].sql_type, SqlType::Decimal { .. }) {
        return Err(SqlError::unsupported(
            "DECIMAL primary key is not supported (use an integer pk)",
        ));
    }
    // Vectors are an equality-only domain with no key encoding (see
    // `codec::encode_key`), so pk membership is a loud 1235 rejection
    // (single or composite).
    for &i in &pk_indices {
        if matches!(columns[i].sql_type, SqlType::Vector { .. }) {
            return Err(SqlError::unsupported(format!(
                "PRIMARY KEY column '{}' has type vector; vector primary keys are not supported",
                columns[i].name
            )));
        }
    }
    // Composite pk column types are narrowed to the fixed-width and
    // varlen key components that concatenate unambiguously: Bool and
    // Double have no composite key support, Decimal is rejected above
    // for single pks too, and Blob is rejected outright.
    if pk_indices.len() > 1 {
        for &i in &pk_indices {
            let c = &columns[i];
            if !matches!(
                c.sql_type,
                SqlType::Int | SqlType::Date | SqlType::DateTime | SqlType::VarChar
            ) {
                return Err(SqlError::unsupported(format!(
                    "composite PRIMARY KEY column '{}' has type {}; allowed types: \
                     TINYINT/SMALLINT/INT/BIGINT, VARCHAR, DATE, DATETIME",
                    c.name,
                    show::type_name(c.sql_type)
                )));
            }
        }
    }
    // Same guard for the append-only columnar engine: its segment
    // pages have no decimal encoding (see `columnar::encode`).
    if engine.is_columnar()
        && columns
            .iter()
            .any(|c| matches!(c.sql_type, SqlType::Decimal { .. }))
    {
        return Err(SqlError::unsupported(
            "DECIMAL columns are not supported on columnar tables",
        ));
    }
    // ... and no vector encoding either.
    if engine.is_columnar()
        && columns
            .iter()
            .any(|c| matches!(c.sql_type, SqlType::Vector { .. }))
    {
        return Err(SqlError::unsupported(
            "VECTOR columns are not supported on columnar tables",
        ));
    }
    // AUTO_INCREMENT validation (MySQL 1075/1063): at most one auto
    // column, integer type (TINYINT/SMALLINT/INT/BIGINT all translate
    // to SqlType::Int; BOOL is a distinct engine type and rejected),
    // and the column must be the entire primary key -- the only key
    // the engine supports, so MySQL's "must be defined as a key"
    // narrows to "must be THE pk" (a composite pk containing the auto
    // column therefore rejects).
    let auto_cols: Vec<&ColumnSpec> = columns.iter().filter(|c| c.auto_increment).collect();
    let auto_increment = match auto_cols.as_slice() {
        [] => None,
        [one] => {
            // Vectors have no sequence semantics; reject with the type
            // named before the generic integer-key rule below.
            if matches!(one.sql_type, SqlType::Vector { .. }) {
                return Err(SqlError::unsupported(format!(
                    "AUTO_INCREMENT on VECTOR column '{}'",
                    one.name
                )));
            }
            if one.sql_type != SqlType::Int {
                return Err(SqlError::new(
                    ErrorCode::WrongAutoKey,
                    format!(
                        "Incorrect column specifier for column '{}'; AUTO_INCREMENT \
                         requires an integer column (TINYINT/SMALLINT/INT/BIGINT)",
                        one.name
                    ),
                ));
            }
            if one.name != "_rdb_rowid" && (pk.len() != 1 || !one.name.eq_ignore_ascii_case(&pk[0]))
            {
                return Err(SqlError::new(
                    ErrorCode::WrongAutoKey,
                    "Incorrect table definition; there can be only one auto column \
                     and it must be defined as a key"
                        .to_string(),
                ));
            }
            Some(one.name.clone())
        }
        many => {
            let _ = many;
            return Err(SqlError::new(
                ErrorCode::WrongAutoKey,
                "Incorrect table definition; there can be only one auto column \
                 and it must be defined as a key"
                    .to_string(),
            ));
        }
    };
    let mut defs = Vec::with_capacity(columns.len());
    for (i, c) in columns.iter().enumerate() {
        if defs
            .iter()
            .any(|d: &ColumnDef| d.name.eq_ignore_ascii_case(&c.name))
        {
            return Err(SqlError::new(
                ErrorCode::Parse,
                format!("duplicate column '{}'", c.name),
            ));
        }
        // Every primary-key column is implicitly NOT NULL (MySQL
        // semantics), even if the body said NULL. DUPLICATE-model
        // tables keep the declared nullability: their "pk" is recorded
        // metadata of the first dup-key column, not a dedup key.
        let pk_not_null = key_model != KeyModel::Duplicate && pk_indices.contains(&i);
        defs.push(ColumnDef {
            name: c.name.clone(),
            sql_type: c.sql_type,
            nullable: c.nullable && !pk_not_null,
            default: c.default.clone(),
        });
    }
    // Canonical pk names (the column list's casing, not the
    // constraint's) keep catalog lookups and SHOW output stable.
    let pk = pk_indices
        .into_iter()
        .map(|i| columns[i].name.clone())
        .collect();
    Ok(TableSchema {
        id,
        name: name.to_string(),
        columns: defs,
        pk,
        auto_increment,
        engine,
        indexes: Vec::new(),
        key_model,
        distribution: starrocks.and_then(|m| m.distribution.clone()),
        ordered_native: false,
        base_column_count: None,
        checks: Vec::new(),
        foreign_keys: Vec::new(),
        raw_sql: None,
    })
}

