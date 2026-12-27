//! SQLite virtual catalog tables (`03-3`):
//! - `sqlite_master` / `sqlite_schema`: `(type, name, tbl_name, rootpage, sql)`
//! - `sqlite_sequence`: `(name, seq)` tracking monotonic `AUTOINCREMENT` high-water marks.
//!
//! Materialized directly as normal [`Source`] relations in `exec::scan::materialize`
//! so arbitrary `WHERE`, `ORDER BY`, `JOIN`, and `COUNT(*)` queries work seamlessly.

use crate::sql::exec::scan::{FromScope, ScopeSide, Source};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{IndexDef, SqlType, TableSchema, Value};
use crate::state::Shared;

/// If `name` is a SQLite virtual catalog table (`sqlite_master`, `sqlite_schema`,
/// `sqlite_sequence`), materialize its live rows and scope; else return `None`.
pub(crate) fn is_meta_table(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sqlite_master"
            | "sqlite_schema"
            | "sqlite_temp_master"
            | "sqlite_temp_schema"
            | "sqlite_sequence"
    )
}

pub(crate) fn maybe_materialize(
    shared: &Shared,
    txn: Option<&crate::sql::tx::Txn>,
    name: &str,
    alias: Option<&str>,
) -> Option<Source> {
    if name.eq_ignore_ascii_case("sqlite_master") || name.eq_ignore_ascii_case("sqlite_schema") {
        return Some(materialize_master(shared, txn, name, alias));
    }
    if name.eq_ignore_ascii_case("sqlite_sequence") {
        return Some(materialize_sequence(shared, alias));
    }
    crate::sql::exec::info_schema::maybe_materialize(shared, txn, name, alias)
}

fn materialize_master(
    shared: &Shared,
    txn: Option<&crate::sql::tx::Txn>,
    raw_name: &str,
    alias: Option<&str>,
) -> Source {
    let qualifier = alias.unwrap_or(raw_name).to_string();
    let side = ScopeSide {
        qualifier,
        table: raw_name.to_ascii_lowercase(),
        columns: vec![
            "type".into(),
            "name".into(),
            "tbl_name".into(),
            "rootpage".into(),
            "sql".into(),
        ],
        types: vec![
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::VarChar,
            SqlType::Int,
            SqlType::VarChar,
        ],
        nullable: vec![false, false, false, false, true],
        key_pos: Vec::new(),
        offset: 0,
    };

    let mut tables = crate::sql::exec::txn_ddl::list_effective_tables(shared, txn);
    tables.sort_by(|a, b| a.name.cmp(&b.name));

    let mut rows = Vec::new();
    let mut has_autoinc = false;
    for schema in &tables {
        if schema.auto_increment.is_some() {
            has_autoinc = true;
        }
        let create_sql = schema
            .raw_sql
            .clone()
            .unwrap_or_else(|| crate::sql::exec::show::render_create_table(schema));
        rows.push(vec![
            Value::Str("table".into()),
            Value::Str(schema.name.clone()),
            Value::Str(schema.name.clone()),
            Value::Int(i64::from(schema.id)),
            Value::Str(create_sql),
        ]);
        for idx in &schema.indexes {
            rows.push(vec![
                Value::Str("index".into()),
                Value::Str(idx.name.clone()),
                Value::Str(schema.name.clone()),
                Value::Int(i64::from(idx.id)),
                Value::Str(
                    idx.raw_sql
                        .clone()
                        .unwrap_or_else(|| render_create_index(schema, idx)),
                ),
            ]);
        }
    }
    if has_autoinc {
        rows.push(vec![
            Value::Str("table".into()),
            Value::Str("sqlite_sequence".into()),
            Value::Str("sqlite_sequence".into()),
            Value::Int(0),
            Value::Str("CREATE TABLE sqlite_sequence(name,seq)".into()),
        ]);
    }

    for trig in crate::sql::exec::trigger::list_triggers(shared, None) {
        rows.push(vec![
            Value::Str("trigger".into()),
            Value::Str(trig.name),
            Value::Str(trig.table),
            Value::Int(0),
            Value::Str(trig.raw_sql),
        ]);
    }

    Source {
        scope: FromScope { sides: vec![side] },
        rows,
    }
}

fn materialize_sequence(shared: &Shared, alias: Option<&str>) -> Source {
    let qualifier = alias.unwrap_or("sqlite_sequence").to_string();
    let side = ScopeSide {
        qualifier,
        table: "sqlite_sequence".to_string(),
        columns: vec!["name".into(), "seq".into()],
        types: vec![SqlType::VarChar, SqlType::Int],
        nullable: vec![false, false],
        key_pos: Vec::new(),
        offset: 0,
    };

    let mut tables = catalog::list_tables(shared);
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    let raft = shared.raft.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut rows = Vec::new();
    for schema in tables {
        if schema.auto_increment.is_some() {
            let seq_key = catalog::sequence_key(&schema.name);
            if crate::state::raft_get(&raft, &seq_key).is_empty() {
                continue;
            }
            let hwm_key = format!("sql_sequence_hwm/{}", schema.name);
            let hwm_raw = crate::state::raft_get(&raft, &hwm_key);
            let seq = if !hwm_raw.is_empty() {
                hwm_raw.parse::<i64>().unwrap_or(0)
            } else {
                crate::state::raft_get(&raft, &seq_key)
                    .parse::<i64>()
                    .unwrap_or(1)
                    .saturating_sub(1)
                    .max(0)
            };
            if seq > 0 {
                rows.push(vec![Value::Str(schema.name), Value::Int(seq)]);
            }
        }
    }

    Source {
        scope: FromScope { sides: vec![side] },
        rows,
    }
}

fn render_create_index(schema: &TableSchema, idx: &IndexDef) -> String {
    let uniq = if idx.unique { "UNIQUE " } else { "" };
    let cols: Vec<String> = idx
        .effective_columns()
        .into_iter()
        .map(|c| {
            if !c.asc {
                format!("{} DESC", c.name)
            } else {
                c.name
            }
        })
        .collect();
    let mut sql = format!(
        "CREATE {uniq}INDEX {} ON {} ({})",
        idx.name,
        schema.name,
        cols.join(", ")
    );
    if let Some(pred) = &idx.predicate {
        sql.push_str(&format!(" WHERE {pred}"));
    }
    sql
}
