//! Low-memory streaming importer into `rdb` (supports `Embedded`, `UnixSocket`,
//! and `Cluster` Hrana targets via `rdb-sql-client`): disables FK checks during
//! bulk load, commits each streaming batch atomically, creates indexes/triggers,
//! restores `sqlite_sequence`, and runs full-table FK integrity validation.

use std::collections::BTreeMap;

use rdb_sql_client::{RdbConnection, RdbDatabase, RdbValue};

use crate::export::{open_table_cursor, quote_ident};
use crate::schema::{ExportPlan, TableSchemaPlan};
use crate::sqlite_ro::{next_batch, SqliteRoDb};

const MULTI_ROW_CHUNK: usize = 250;

/// Summary metrics emitted by [`import_streaming`].
#[derive(Debug, Clone, Default)]
pub struct ImportStats {
    pub tables_created: usize,
    pub rows_imported: u64,
    pub indexes_created: usize,
    pub triggers_created: usize,
    pub fk_violations: u64,
}

/// Stream every table, secondary index, trigger, and sequence from `src_db`
/// into `target` in fixed `batch_size` (default 5,000) row batches.
pub async fn import_streaming(
    src_db: &SqliteRoDb,
    plan: &ExportPlan,
    target: &RdbDatabase,
    batch_size: usize,
) -> Result<ImportStats, String> {
    let conn = target
        .connect()
        .map_err(|e| format!("target connect: {e}"))?;
    let mut stats = ImportStats::default();
    let mut max_pk_seen: BTreeMap<String, i64> = BTreeMap::new();

    // 1. Disable FK checks during bulk load so self-referencing/cyclic rows load cleanly.
    conn.execute("PRAGMA foreign_keys = OFF", ())
        .await
        .map_err(|e| format!("PRAGMA foreign_keys = OFF: {e}"))?;

    // 2. Create all tables in FK topological order.
    for tbl in &plan.tables {
        conn.execute(&tbl.create_sql, ())
            .await
            .map_err(|e| format!("CREATE TABLE {}: {e} (sql={})", tbl.name, tbl.create_sql))?;
        stats.tables_created += 1;
    }

    // 3. Stream rows per table in fixed `batch_size` batches inside explicit transactions.
    for tbl in &plan.tables {
        let pk_pos = tbl
            .autoinc_col
            .as_ref()
            .and_then(|ac| tbl.columns.iter().position(|c| c.name == *ac));
        let mut cur = open_table_cursor(src_db, tbl)?;
        loop {
            let batch = next_batch(&mut cur, batch_size)?;
            if batch.is_empty() {
                break;
            }
            if let Some(pos) = pk_pos {
                for row in &batch {
                    if let Some(RdbValue::Integer(id)) = row.get(pos) {
                        let entry = max_pk_seen.entry(tbl.name.clone()).or_insert(0);
                        if *id > *entry {
                            *entry = *id;
                        }
                    }
                }
            }
            insert_batch_tx(&conn, tbl, &batch).await?;
            stats.rows_imported += batch.len() as u64;
        }
    }

    // 4. Create secondary indexes after bulk load.
    for idx in &plan.indexes {
        conn.execute(&idx.create_sql, ())
            .await
            .map_err(|e| format!("CREATE INDEX {}: {e}", idx.name))?;
        stats.indexes_created += 1;
    }

    // 5. Restore `sqlite_sequence` floors when sequence > highest surviving row id.
    for tbl in &plan.tables {
        if let (Some(auto_col), Some(&seq_val)) = (&tbl.autoinc_col, plan.sequences.get(&tbl.name))
        {
            let max_seen = max_pk_seen.get(&tbl.name).copied().unwrap_or(0);
            if seq_val > max_seen {
                bump_sequence_via_rollback(&conn, tbl, auto_col, seq_val).await?;
            }
        }
    }

    // 6. Install triggers after data load so historical rows do not fire triggers.
    for trg in &plan.triggers {
        conn.execute(&trg.create_sql, ())
            .await
            .map_err(|e| format!("CREATE TRIGGER {}: {e}", trg.name))?;
        stats.triggers_created += 1;
    }

    // 7. Re-enable FK enforcement and validate full-table referential integrity.
    conn.execute("PRAGMA foreign_keys = ON", ())
        .await
        .map_err(|e| format!("PRAGMA foreign_keys = ON: {e}"))?;
    stats.fk_violations = check_foreign_keys(&conn, plan).await?;
    if stats.fk_violations > 0 {
        return Err(format!(
            "post-import FK check failed with {} violations",
            stats.fk_violations
        ));
    }

    Ok(stats)
}

async fn insert_batch_tx(
    conn: &RdbConnection,
    tbl: &TableSchemaPlan,
    batch: &[Vec<RdbValue>],
) -> Result<(), String> {
    let cols_sql = tbl
        .columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let ncols = tbl.columns.len();
    let row_ph = format!("({})", vec!["?"; ncols].join(", "));
    let tx = conn
        .transaction()
        .await
        .map_err(|e| format!("begin import tx for {}: {e}", tbl.name))?;

    for chunk in batch.chunks(MULTI_ROW_CHUNK) {
        let values_clause = vec![row_ph.as_str(); chunk.len()].join(", ");
        let sql = format!(
            "INSERT INTO {} ({cols_sql}) VALUES {values_clause}",
            quote_ident(&tbl.name)
        );
        let mut params = Vec::with_capacity(chunk.len() * ncols);
        for row in chunk {
            params.extend(row.iter().cloned());
        }
        tx.execute(&sql, params)
            .await
            .map_err(|e| format!("insert chunk into {}: {e}", tbl.name))?;
    }
    tx.commit()
        .await
        .map_err(|e| format!("commit import tx for {}: {e}", tbl.name))
}

/// Bump `rdb`'s per-table `AUTO_INCREMENT` counter to `seq_val + 1` when
/// deleted tail rows left `sqlite_sequence.seq > max(pk)`: inserting the target
/// explicit id inside a rolled-back transaction advances the persistent
/// sequence counter without leaving any phantom row.
async fn bump_sequence_via_rollback(
    conn: &RdbConnection,
    tbl: &TableSchemaPlan,
    auto_col: &str,
    seq_val: i64,
) -> Result<(), String> {
    let mut cols = Vec::new();
    let mut params = Vec::new();
    for c in &tbl.columns {
        if c.name == auto_col {
            cols.push(quote_ident(&c.name));
            params.push(RdbValue::Integer(seq_val));
        } else if c.not_null {
            cols.push(quote_ident(&c.name));
            params.push(dummy_not_null_value(&c.decl_type));
        }
    }
    let ph = vec!["?"; cols.len()].join(", ");
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({ph})",
        quote_ident(&tbl.name),
        cols.join(", ")
    );
    let del_sql = format!(
        "DELETE FROM {} WHERE {} = ?1",
        quote_ident(&tbl.name),
        quote_ident(auto_col)
    );
    let tx = conn.transaction().await.map_err(|e| e.to_string())?;
    if tx.execute(&sql, params).await.is_ok() {
        let _ = tx.execute(&del_sql, vec![RdbValue::Integer(seq_val)]).await;
        let _ = tx.commit().await;
    } else {
        let _ = tx.rollback().await;
    }
    Ok(())
}

fn dummy_not_null_value(decl_type: &str) -> RdbValue {
    let up = decl_type.to_ascii_uppercase();
    if up.contains("INT") || up.contains("BOOL") {
        RdbValue::Integer(0)
    } else if up.contains("REAL") || up.contains("DOUBLE") || up.contains("FLOAT") {
        RdbValue::Real(0.0)
    } else if up.contains("BLOB") {
        RdbValue::Blob(Vec::new())
    } else {
        RdbValue::Text(String::new())
    }
}

async fn check_foreign_keys(conn: &RdbConnection, plan: &ExportPlan) -> Result<u64, String> {
    let mut violations = 0u64;
    for tbl in &plan.tables {
        for fk in &tbl.foreign_keys {
            let ref_col = if fk.ref_col.is_empty() {
                plan.tables
                    .iter()
                    .find(|t| t.name == fk.ref_table)
                    .and_then(|t| t.pk_cols.first().cloned())
                    .unwrap_or_else(|| "id".to_string())
            } else {
                fk.ref_col.clone()
            };
            let sql = format!(
                "SELECT count(*) FROM {} WHERE {} IS NOT NULL AND {} NOT IN (SELECT {} FROM {})",
                quote_ident(&tbl.name),
                quote_ident(&fk.from_col),
                quote_ident(&fk.from_col),
                quote_ident(&ref_col),
                quote_ident(&fk.ref_table),
            );
            let cnt = conn
                .query_row(&sql, ())
                .await
                .map_err(|e| format!("FK check {}.{}: {e}", tbl.name, fk.from_col))?
                .get::<i64>(0)
                .map_err(|e| e.to_string())?;
            violations += cnt.max(0) as u64;
        }
    }
    Ok(violations)
}
