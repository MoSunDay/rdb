//! PRAGMA metadata queries (`table_info`, `index_list`, `index_info`,
//! `foreign_key_list`, `integrity_check`) and PRAGMA value parsers (`03-3`).

use crate::sql::exec::{ColMeta, ExecOutcome};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{ColumnDefault, SqlType, Value};
use crate::state::Shared;

pub(crate) fn pragma_table_info(
    shared: &Shared,
    txn: Option<&crate::sql::tx::Txn>,
    arg: Option<&Value>,
) -> SqlResult<ExecOutcome> {
    let table = require_name(arg, "table_info")?;
    let columns = vec![
        ColMeta::computed("", "cid", SqlType::Int),
        ColMeta::computed("", "name", SqlType::VarChar),
        ColMeta::computed("", "type", SqlType::VarChar),
        ColMeta::computed("", "notnull", SqlType::Int),
        ColMeta::computed("", "dflt_value", SqlType::VarChar),
        ColMeta::computed("", "pk", SqlType::Int),
    ];
    let Some(schema) = crate::sql::exec::txn_ddl::lookup_effective(shared, txn, &table)? else {
        return Ok(ExecOutcome::Rows {
            columns,
            rows: Vec::new(),
        });
    };
    let explicit_nn = explicit_not_null_columns(schema.raw_sql.as_deref());
    let mut rows = Vec::with_capacity(schema.columns.len());
    for (cid, col) in schema
        .columns
        .iter()
        .filter(|c| c.name != "_rdb_rowid")
        .enumerate()
    {
        let pk_pos = schema
            .pk
            .iter()
            .position(|p| p.eq_ignore_ascii_case(&col.name))
            .map(|i| (i + 1) as i64)
            .unwrap_or(0);
        let dflt = match &col.default {
            None | Some(ColumnDefault::Literal(Value::Null)) => Value::Null,
            Some(ColumnDefault::DatetimeNow) => Value::Str("datetime('now')".into()),
            Some(ColumnDefault::Literal(Value::Str(s))) => Value::Str(format!("'{s}'")),
            Some(ColumnDefault::Literal(Value::Int(i))) => Value::Str(i.to_string()),
            Some(ColumnDefault::Literal(Value::Double(d))) => Value::Str(d.to_string()),
            Some(ColumnDefault::Literal(Value::Bool(b))) => {
                Value::Str(if *b { "1" } else { "0" }.into())
            }
            Some(ColumnDefault::Literal(other)) => Value::Str(format!("{other:?}")),
        };
        let notnull = if pk_pos > 0 {
            explicit_nn
                .as_ref()
                .map(|set| set.contains(&col.name.to_ascii_lowercase()))
                .unwrap_or(!col.nullable)
        } else {
            !col.nullable
        };
        rows.push(vec![
            Value::Int(cid as i64),
            Value::Str(col.name.clone()),
            Value::Str(sqlite_type_label(col.sql_type)),
            Value::Int(i64::from(notnull)),
            dflt,
            Value::Int(pk_pos),
        ]);
    }
    Ok(ExecOutcome::Rows { columns, rows })
}

pub(crate) fn pragma_index_list(
    shared: &Shared,
    txn: Option<&crate::sql::tx::Txn>,
    arg: Option<&Value>,
) -> SqlResult<ExecOutcome> {
    let table = require_name(arg, "index_list")?;
    let columns = vec![
        ColMeta::computed("", "seq", SqlType::Int),
        ColMeta::computed("", "name", SqlType::VarChar),
        ColMeta::computed("", "unique", SqlType::Int),
        ColMeta::computed("", "origin", SqlType::VarChar),
        ColMeta::computed("", "partial", SqlType::Int),
    ];
    let Some(schema) = crate::sql::exec::txn_ddl::lookup_effective(shared, txn, &table)? else {
        return Ok(ExecOutcome::Rows {
            columns,
            rows: Vec::new(),
        });
    };
    let rows = schema
        .indexes
        .iter()
        .enumerate()
        .map(|(seq, idx)| {
            vec![
                Value::Int(seq as i64),
                Value::Str(idx.name.clone()),
                Value::Int(i64::from(idx.unique)),
                Value::Str("c".into()),
                Value::Int(i64::from(idx.predicate.is_some())),
            ]
        })
        .collect();
    Ok(ExecOutcome::Rows { columns, rows })
}

pub(crate) fn pragma_index_info(shared: &Shared, arg: Option<&Value>) -> SqlResult<ExecOutcome> {
    let idx_name = require_name(arg, "index_info")?;
    let columns = vec![
        ColMeta::computed("", "seqno", SqlType::Int),
        ColMeta::computed("", "cid", SqlType::Int),
        ColMeta::computed("", "name", SqlType::VarChar),
    ];
    for schema in catalog::list_tables(shared) {
        if let Some(idx) = schema
            .indexes
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(&idx_name))
        {
            let rows = idx
                .effective_columns()
                .into_iter()
                .enumerate()
                .map(|(seqno, c)| {
                    let cid = schema.column_index(&c.name).map(|i| i as i64).unwrap_or(-1);
                    vec![
                        Value::Int(seqno as i64),
                        Value::Int(cid),
                        Value::Str(c.name),
                    ]
                })
                .collect();
            return Ok(ExecOutcome::Rows { columns, rows });
        }
    }
    Ok(ExecOutcome::Rows {
        columns,
        rows: Vec::new(),
    })
}

pub(crate) fn pragma_foreign_key_list(
    shared: &Shared,
    arg: Option<&Value>,
) -> SqlResult<ExecOutcome> {
    let table = require_name(arg, "foreign_key_list")?;
    let columns = vec![
        ColMeta::computed("", "id", SqlType::Int),
        ColMeta::computed("", "seq", SqlType::Int),
        ColMeta::computed("", "table", SqlType::VarChar),
        ColMeta::computed("", "from", SqlType::VarChar),
        ColMeta::computed("", "to", SqlType::VarChar),
        ColMeta::computed("", "on_update", SqlType::VarChar),
        ColMeta::computed("", "on_delete", SqlType::VarChar),
        ColMeta::computed("", "match", SqlType::VarChar),
    ];
    let Some(schema) = catalog::lookup(shared, &table).map_err(SqlError::from)? else {
        return Ok(ExecOutcome::Rows {
            columns,
            rows: Vec::new(),
        });
    };
    let mut rows = Vec::new();
    for (fk_id, fk) in schema.foreign_keys.iter().enumerate() {
        for (seq, from_col) in fk.columns.iter().enumerate() {
            let to_col = fk.ref_columns.get(seq).cloned().unwrap_or_default();
            rows.push(vec![
                Value::Int(fk_id as i64),
                Value::Int(seq as i64),
                Value::Str(fk.ref_table.clone()),
                Value::Str(from_col.clone()),
                Value::Str(to_col),
                Value::Str(fk.on_update.as_sql().into()),
                Value::Str(fk.on_delete.as_sql().into()),
                Value::Str("NONE".into()),
            ]);
        }
    }
    Ok(ExecOutcome::Rows { columns, rows })
}

pub(crate) fn pragma_integrity_check(shared: &Shared) -> SqlResult<ExecOutcome> {
    let ts = shared.sql_ts.now();
    let mut problems = Vec::new();
    for schema in catalog::list_tables(shared) {
        if !schema.engine.is_columnar() {
            if let Err(e) = crate::sql::exec::scan::visible_rows(&shared.store, &schema, ts) {
                problems.push(format!("table {}: {}", schema.name, e.msg));
            }
        }
    }
    let rows = if problems.is_empty() {
        vec![vec![Value::Str("ok".into())]]
    } else {
        problems.into_iter().map(|m| vec![Value::Str(m)]).collect()
    };
    Ok(ExecOutcome::Rows {
        columns: vec![ColMeta::computed("", "integrity_check", SqlType::VarChar)],
        rows,
    })
}

pub(crate) fn require_name(arg: Option<&Value>, pragma: &str) -> SqlResult<String> {
    match arg {
        Some(Value::Str(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(SqlError::parse(format!(
            "PRAGMA {pragma} requires a name argument"
        ))),
    }
}

fn sqlite_type_label(ty: SqlType) -> String {
    match ty {
        SqlType::Int => "INTEGER".into(),
        SqlType::Double => "REAL".into(),
        SqlType::VarChar => "TEXT".into(),
        SqlType::Blob => "BLOB".into(),
        SqlType::Bool => "BOOLEAN".into(),
        SqlType::Date => "DATE".into(),
        SqlType::DateTime => "DATETIME".into(),
        SqlType::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
        SqlType::Vector { dim } => format!("F32_BLOB({dim})"),
    }
}

pub(crate) fn pragma_str(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        Value::Bool(b) => if *b { "1" } else { "0" }.into(),
        other => format!("{other:?}"),
    }
}

pub(crate) fn parse_bool_pragma(v: &Value) -> SqlResult<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Int(i) => Ok(*i != 0),
        Value::Str(s) => match s.to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" => Ok(true),
            "0" | "off" | "false" | "no" => Ok(false),
            _ => Err(SqlError::new(
                ErrorCode::WrongValue,
                format!("invalid boolean PRAGMA value '{s}'"),
            )),
        },
        other => Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("invalid boolean PRAGMA value {other:?}"),
        )),
    }
}

pub(crate) fn parse_int_pragma(v: &Value) -> SqlResult<i64> {
    match v {
        Value::Int(i) => Ok(*i),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Str(s) => s.parse::<i64>().map_err(|_| {
            SqlError::new(
                ErrorCode::WrongValue,
                format!("invalid integer PRAGMA value '{s}'"),
            )
        }),
        other => Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("invalid integer PRAGMA value {other:?}"),
        )),
    }
}

pub(crate) fn parse_named_int(v: &Value, names: &[(&str, i64)], label: &str) -> SqlResult<i64> {
    if let Value::Str(s) = v {
        let up = s.to_ascii_uppercase();
        if let Some((_, n)) = names.iter().find(|(k, _)| *k == up) {
            return Ok(*n);
        }
        if let Ok(n) = s.parse::<i64>() {
            return Ok(n);
        }
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("invalid {label} '{s}'"),
        ));
    }
    parse_int_pragma(v)
}

fn explicit_not_null_columns(raw_sql: Option<&str>) -> Option<std::collections::HashSet<String>> {
    let sql = raw_sql?;
    let stmts = crate::sql::parse::translate_sqlite::parse_mysql_or_sqlite(sql).ok()?;
    let sqlparser::ast::Statement::CreateTable(ct) = stmts.into_iter().next()? else {
        return None;
    };
    let mut set = std::collections::HashSet::new();
    for c in &ct.columns {
        if c.options
            .iter()
            .any(|o| matches!(o.option, sqlparser::ast::ColumnOption::NotNull))
        {
            set.insert(c.name.value.to_ascii_lowercase());
        }
    }
    Some(set)
}
