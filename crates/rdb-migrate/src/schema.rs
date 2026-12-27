//! SQLite schema introspection, FK topological sorting (gracefully handling
//! self-referencing FKs and cycles), and `rdb` DDL adaptation (pure functions).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use rdb_sql_client::RdbValue;

use crate::sqlite_ro::{query_all, SqliteRoDb};

/// Foreign-key reference metadata for one column of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeySpec {
    pub from_col: String,
    pub ref_table: String,
    pub ref_col: String,
}

/// Column definition metadata extracted from `PRAGMA table_info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColSpec {
    pub name: String,
    pub decl_type: String,
    pub pk_order: i64,
    pub not_null: bool,
}

/// Complete migration plan for one SQLite table.
#[derive(Debug, Clone)]
pub struct TableSchemaPlan {
    pub name: String,
    pub create_sql: String,
    pub columns: Vec<ColSpec>,
    pub pk_cols: Vec<String>,
    pub autoinc_col: Option<String>,
    pub foreign_keys: Vec<ForeignKeySpec>,
}

/// Secondary index definition.
#[derive(Debug, Clone)]
pub struct IndexPlan {
    pub name: String,
    pub table: String,
    pub create_sql: String,
}

/// Trigger definition.
#[derive(Debug, Clone)]
pub struct TriggerPlan {
    pub name: String,
    pub table: String,
    pub create_sql: String,
}

/// Topologically ordered migration plan for an entire offline SQLite snapshot.
#[derive(Debug, Clone)]
pub struct ExportPlan {
    pub tables: Vec<TableSchemaPlan>,
    pub indexes: Vec<IndexPlan>,
    pub triggers: Vec<TriggerPlan>,
    pub sequences: BTreeMap<String, i64>,
}

/// Inspect `sqlite_master`, `PRAGMA table_info`, `PRAGMA foreign_key_list`,
/// and `sqlite_sequence` from a strictly read-only [`SqliteRoDb`].
pub fn build_export_plan(db: &SqliteRoDb) -> Result<ExportPlan, String> {
    let raw_tables = query_all(
        db,
        "SELECT name, sql FROM sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '__turso_%' AND sql IS NOT NULL \
         ORDER BY name ASC",
    )?;
    let mut tables = Vec::with_capacity(raw_tables.len());
    for row in raw_tables {
        let name = as_text(&row[0])?;
        let orig_sql = as_text(&row[1])?;
        let cols = read_table_cols(db, &name)?;
        let mut pk_pairs: Vec<(i64, String)> = cols
            .iter()
            .filter(|c| c.pk_order > 0)
            .map(|c| (c.pk_order, c.name.clone()))
            .collect();
        pk_pairs.sort_by_key(|(ord, _)| *ord);
        let pk_cols: Vec<String> = pk_pairs.into_iter().map(|(_, c)| c).collect();
        let autoinc_col = detect_autoinc(&orig_sql, &pk_cols);
        let fks = read_foreign_keys(db, &name)?;
        let create_sql = adapt_sqlite_ddl(&orig_sql);
        tables.push(TableSchemaPlan {
            name,
            create_sql,
            columns: cols,
            pk_cols,
            autoinc_col,
            foreign_keys: fks,
        });
    }
    let tables = topo_sort_tables(tables);

    let raw_indexes = query_all(
        db,
        "SELECT name, tbl_name, sql FROM sqlite_master \
         WHERE type = 'index' AND sql IS NOT NULL AND name NOT LIKE 'sqlite_%' \
         ORDER BY tbl_name ASC, name ASC",
    )?;
    let mut indexes = Vec::with_capacity(raw_indexes.len());
    for row in raw_indexes {
        indexes.push(IndexPlan {
            name: as_text(&row[0])?,
            table: as_text(&row[1])?,
            create_sql: as_text(&row[2])?,
        });
    }

    let raw_triggers = query_all(
        db,
        "SELECT name, tbl_name, sql FROM sqlite_master \
         WHERE type = 'trigger' AND sql IS NOT NULL \
         ORDER BY tbl_name ASC, name ASC",
    )?;
    let mut triggers = Vec::with_capacity(raw_triggers.len());
    for row in raw_triggers {
        triggers.push(TriggerPlan {
            name: as_text(&row[0])?,
            table: as_text(&row[1])?,
            create_sql: as_text(&row[2])?,
        });
    }

    let sequences = read_sequences(db);
    Ok(ExportPlan {
        tables,
        indexes,
        triggers,
        sequences,
    })
}

/// Topological sort (Kahn's algorithm) placing referenced parent tables before
/// child tables. Self-referencing FKs are ignored as cycle edges, and mutual
/// cycles are broken deterministically in alphabetical order.
pub fn topo_sort_tables(tables: Vec<TableSchemaPlan>) -> Vec<TableSchemaPlan> {
    let known: BTreeSet<String> = tables.iter().map(|t| t.name.clone()).collect();
    let mut by_name: HashMap<String, TableSchemaPlan> =
        tables.into_iter().map(|t| (t.name.clone(), t)).collect();
    let mut indeg: BTreeMap<String, usize> = BTreeMap::new();
    let mut children: HashMap<String, Vec<String>> = HashMap::new();

    for name in &known {
        indeg.insert(name.clone(), 0);
    }
    for (name, tbl) in &by_name {
        let mut parents = BTreeSet::new();
        for fk in &tbl.foreign_keys {
            if fk.ref_table != *name && known.contains(&fk.ref_table) {
                parents.insert(fk.ref_table.clone());
            }
        }
        for p in parents {
            children.entry(p).or_default().push(name.clone());
            *indeg.entry(name.clone()).or_insert(0) += 1;
        }
    }
    for list in children.values_mut() {
        list.sort();
    }

    let mut ready: VecDeque<String> = indeg
        .iter()
        .filter(|(_, &d)| d == 0)
        .map(|(n, _)| n.clone())
        .collect();
    let mut out = Vec::with_capacity(by_name.len());

    while !by_name.is_empty() {
        let next = match ready.pop_front() {
            Some(n) => n,
            None => {
                // Break mutual FK cycle deterministically on remaining table.
                let Some(pick) = indeg
                    .iter()
                    .filter(|(k, _)| by_name.contains_key(*k))
                    .min_by_key(|(k, &d)| (d, (*k).clone()))
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                pick
            }
        };
        if let Some(tbl) = by_name.remove(&next) {
            out.push(tbl);
            if let Some(kids) = children.get(&next) {
                for kid in kids {
                    if let Some(d) = indeg.get_mut(kid) {
                        *d = d.saturating_sub(1);
                        if *d == 0 && by_name.contains_key(kid) {
                            ready.push_back(kid.clone());
                        }
                    }
                }
            }
        }
    }
    out
}

/// Adapt SQLite `CREATE TABLE` DDL idioms for `rdb` (rewrites
/// `INTEGER PRIMARY KEY AUTOINCREMENT` -> `BIGINT AUTO_INCREMENT PRIMARY KEY`).
pub fn adapt_sqlite_ddl(ddl: &str) -> String {
    let quoted = convert_double_quoted_idents(ddl);
    let lower = quoted.to_ascii_lowercase();
    let needle = "integer primary key autoincrement";
    if let Some(pos) = lower.find(needle) {
        let mut out = String::with_capacity(quoted.len() + 8);
        out.push_str(&quoted[..pos]);
        out.push_str("BIGINT AUTO_INCREMENT PRIMARY KEY");
        out.push_str(&quoted[pos + needle.len()..]);
        return out;
    }
    quoted
}

fn convert_double_quoted_idents(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut in_single = false;
    while let Some(c) = chars.next() {
        if in_single {
            out.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    if let Some(q2) = chars.next() {
                        out.push(q2);
                    }
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        if c == '\'' {
            in_single = true;
            out.push(c);
        } else if c == '"' {
            out.push('`');
            while let Some(ic) = chars.next() {
                if ic == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        out.push('"');
                    } else {
                        break;
                    }
                } else {
                    out.push(ic);
                }
            }
            out.push('`');
        } else {
            out.push(c);
        }
    }
    out
}

fn read_table_cols(db: &SqliteRoDb, table: &str) -> Result<Vec<ColSpec>, String> {
    let q = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
    let rows = query_all(db, &q)?;
    let mut cols = Vec::with_capacity(rows.len());
    for r in rows {
        cols.push(ColSpec {
            name: as_text(&r[1])?,
            decl_type: as_text(&r[2]).unwrap_or_default(),
            not_null: as_int(&r[3]).unwrap_or(0) != 0,
            pk_order: as_int(&r[5]).unwrap_or(0),
        });
    }
    Ok(cols)
}

fn read_foreign_keys(db: &SqliteRoDb, table: &str) -> Result<Vec<ForeignKeySpec>, String> {
    let q = format!(
        "PRAGMA foreign_key_list(\"{}\")",
        table.replace('"', "\"\"")
    );
    let rows = query_all(db, &q)?;
    let mut fks = Vec::with_capacity(rows.len());
    for r in rows {
        let ref_table = as_text(&r[2])?;
        let from_col = as_text(&r[3])?;
        let ref_col = as_text(&r[4]).unwrap_or_default();
        if !ref_table.is_empty() && !from_col.is_empty() {
            fks.push(ForeignKeySpec {
                from_col,
                ref_table,
                ref_col,
            });
        }
    }
    Ok(fks)
}

fn read_sequences(db: &SqliteRoDb) -> BTreeMap<String, i64> {
    let mut map = BTreeMap::new();
    let Ok(rows) = query_all(db, "SELECT name, seq FROM sqlite_sequence") else {
        return map;
    };
    for r in rows {
        if let (Ok(name), Ok(seq)) = (as_text(&r[0]), as_int(&r[1])) {
            map.insert(name, seq);
        }
    }
    map
}

fn detect_autoinc(ddl: &str, pk_cols: &[String]) -> Option<String> {
    if pk_cols.len() == 1 && ddl.to_ascii_lowercase().contains("autoincrement") {
        Some(pk_cols[0].clone())
    } else {
        None
    }
}

fn as_text(v: &RdbValue) -> Result<String, String> {
    match v {
        RdbValue::Text(s) => Ok(s.clone()),
        RdbValue::Null => Ok(String::new()),
        other => Err(format!("expected text, got {other:?}")),
    }
}

fn as_int(v: &RdbValue) -> Result<i64, String> {
    match v {
        RdbValue::Integer(i) => Ok(*i),
        other => Err(format!("expected integer, got {other:?}")),
    }
}
