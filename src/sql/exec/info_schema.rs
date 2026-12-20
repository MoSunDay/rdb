//! MySQL `information_schema.tables` and `information_schema.columns` live
//! metadata views (`03-4`), ensuring full MySQL driver/ORM introspection.

use crate::sql::exec::scan::{FromScope, ScopeSide, Source};
use crate::sql::exec::show::type_name;
use crate::sql::exec::txn_ddl::list_effective_tables;
use crate::sql::storage::schema::{ColumnDefault, SqlType, Value};
use crate::sql::tx::Txn;
use crate::state::Shared;

/// If `name` is `information_schema.tables` or `information_schema.columns`,
/// materialize its live rows; otherwise return `None`.
pub(crate) fn maybe_materialize(
    shared: &Shared,
    txn: Option<&Txn>,
    name: &str,
    alias: Option<&str>,
) -> Option<Source> {
    if name.eq_ignore_ascii_case("information_schema.tables") {
        return Some(materialize_tables(shared, txn, alias));
    }
    if name.eq_ignore_ascii_case("information_schema.columns") {
        return Some(materialize_columns(shared, txn, alias));
    }
    None
}

fn materialize_tables(shared: &Shared, txn: Option<&Txn>, alias: Option<&str>) -> Source {
    let qualifier = alias.unwrap_or("tables").to_string();
    let cols = [
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "TABLE_TYPE",
        "ENGINE",
    ];
    let side = ScopeSide {
        qualifier,
        table: "information_schema.tables".to_string(),
        columns: cols.iter().map(|s| s.to_string()).collect(),
        types: vec![SqlType::VarChar; cols.len()],
        nullable: vec![false; cols.len()],
        key_pos: Vec::new(),
        offset: 0,
    };
    let mut tables = list_effective_tables(shared, txn);
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    let db = crate::sql::exec::DEFAULT_DB.to_string();
    let rows = tables
        .into_iter()
        .map(|s| {
            let eng = if s.engine.is_columnar() {
                "Columnar"
            } else {
                "InnoDB"
            };
            vec![
                Value::Str("def".into()),
                Value::Str(db.clone()),
                Value::Str(s.name),
                Value::Str("BASE TABLE".into()),
                Value::Str(eng.into()),
            ]
        })
        .collect();
    Source {
        scope: FromScope { sides: vec![side] },
        rows,
    }
}

fn materialize_columns(shared: &Shared, txn: Option<&Txn>, alias: Option<&str>) -> Source {
    let qualifier = alias.unwrap_or("columns").to_string();
    let cols = [
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "COLUMN_NAME",
        "ORDINAL_POSITION",
        "COLUMN_DEFAULT",
        "IS_NULLABLE",
        "DATA_TYPE",
        "COLUMN_KEY",
        "EXTRA",
    ];
    let side = ScopeSide {
        qualifier,
        table: "information_schema.columns".to_string(),
        columns: cols.iter().map(|s| s.to_string()).collect(),
        types: vec![
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::Int,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
        ],
        nullable: vec![
            false, false, false, false, false, true, false, false, false, false,
        ],
        key_pos: Vec::new(),
        offset: 0,
    };
    let mut tables = list_effective_tables(shared, txn);
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    let db = crate::sql::exec::DEFAULT_DB.to_string();
    let mut rows = Vec::new();
    for s in tables {
        for (idx, col) in s.columns.iter().enumerate() {
            let is_pk = s.pk.iter().any(|p| p.eq_ignore_ascii_case(&col.name));
            let key_tag = if is_pk {
                "PRI"
            } else if s
                .indexes
                .iter()
                .any(|i| i.unique && i.column.eq_ignore_ascii_case(&col.name))
            {
                "UNI"
            } else if s
                .indexes
                .iter()
                .any(|i| i.column.eq_ignore_ascii_case(&col.name))
            {
                "MUL"
            } else {
                ""
            };
            let extra = if s
                .auto_increment
                .as_ref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&col.name))
            {
                "auto_increment"
            } else {
                ""
            };
            let dflt = match &col.default {
                None | Some(ColumnDefault::Literal(Value::Null)) => Value::Null,
                Some(ColumnDefault::DatetimeNow) => Value::Str("CURRENT_TIMESTAMP".into()),
                Some(ColumnDefault::Literal(Value::Str(x))) => Value::Str(x.clone()),
                Some(ColumnDefault::Literal(Value::Int(x))) => Value::Str(x.to_string()),
                Some(ColumnDefault::Literal(Value::Double(x))) => Value::Str(x.to_string()),
                Some(ColumnDefault::Literal(Value::Bool(b))) => {
                    Value::Str(if *b { "1" } else { "0" }.into())
                }
                Some(ColumnDefault::Literal(other)) => Value::Str(format!("{other:?}")),
            };
            rows.push(vec![
                Value::Str("def".into()),
                Value::Str(db.clone()),
                Value::Str(s.name.clone()),
                Value::Str(col.name.clone()),
                Value::Int((idx + 1) as i64),
                dflt,
                Value::Str(if col.nullable { "YES" } else { "NO" }.into()),
                Value::Str(type_name(col.sql_type).to_ascii_lowercase()),
                Value::Str(key_tag.into()),
                Value::Str(extra.into()),
            ]);
        }
    }
    Source {
        scope: FromScope { sides: vec![side] },
        rows,
    }
}
