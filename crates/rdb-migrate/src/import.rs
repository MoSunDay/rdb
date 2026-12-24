//! Low-memory parallel streaming importer into `rdb` (`10-5` T17):
//! supports `Embedded`, `UnixSocket`, and `Cluster` Hrana targets via
//! `rdb-sql-client`. Disables FK checks during bulk load, runs up to 4 tables
//! concurrently with pipelined SQLite read threads + dynamic byte-bounded
//! multi-row chunks (`MULTI_ROW_CHUNK = 1000` embedded, `<= 4 MiB` frame cap)
//! with `PRAGMA synchronous = NORMAL`, creates indexes/triggers, restores
//! `sqlite_sequence`, and validates full-table FK integrity.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rdb_sql_client::{RdbConnection, RdbDatabase, RdbValue};
use tokio::sync::{mpsc, Semaphore};

use crate::export::{open_table_cursor, quote_ident};
use crate::schema::{ExportPlan, TableSchemaPlan};
use crate::sqlite_ro::{next_batch, SqliteRoDb};

const MULTI_ROW_CHUNK_EMBEDDED: usize = 1000;
const MULTI_ROW_CHUNK_REMOTE: usize = 500;
const MAX_CHUNK_EST_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMPORT_WORKERS: usize = 4;

/// Summary metrics emitted by [`import_streaming`] / [`import_streaming_parallel`].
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

    prepare_bulk_connection(&conn).await?;
    create_tables(&conn, plan, &mut stats).await?;

    let is_embedded = target.is_embedded();
    for tbl in &plan.tables {
        let pk_pos = autoinc_pos(tbl);
        let mut cur = open_table_cursor(src_db, tbl)?;
        let mut table_max = 0i64;
        loop {
            let batch = next_batch(&mut cur, batch_size)?;
            let blen = batch.len() as u64;
            if blen == 0 {
                break;
            }
            update_max_pk(&batch, pk_pos, &mut table_max);
            insert_batch_fast(&conn, tbl, batch, is_embedded).await?;
            stats.rows_imported += blen;
        }
        if pk_pos.is_some() {
            max_pk_seen.insert(tbl.name.clone(), table_max);
        }
    }

    finalize_import(&conn, plan, &max_pk_seen, &mut stats).await?;
    Ok(stats)
}

/// Parallel multi-table pipelined importer (`10-5` T17): opens independent
/// read-only SQLite handles on blocking reader threads feeding bounded async
/// channels into up to 4 concurrent `rdb` table writers.
pub async fn import_streaming_parallel(
    source_path: &Path,
    plan: &ExportPlan,
    target: &RdbDatabase,
    batch_size: usize,
) -> Result<ImportStats, String> {
    let conn = target
        .connect()
        .map_err(|e| format!("target connect: {e}"))?;
    let mut stats = ImportStats::default();

    prepare_bulk_connection(&conn).await?;
    create_tables(&conn, plan, &mut stats).await?;

    let is_embedded = target.is_embedded();
    let sem = Arc::new(Semaphore::new(MAX_IMPORT_WORKERS));
    let mut handles = Vec::with_capacity(plan.tables.len());

    for tbl in plan.tables.clone() {
        let sem_c = Arc::clone(&sem);
        let src_p = PathBuf::from(source_path);
        let db_c = target.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem_c
                .acquire_owned()
                .await
                .map_err(|e| format!("import semaphore closed: {e}"))?;
            import_one_table_pipelined(src_p, tbl, db_c, batch_size, is_embedded).await
        }));
    }

    let mut max_pk_seen: BTreeMap<String, i64> = BTreeMap::new();
    for h in handles {
        let (name, rows, max_pk) = h
            .await
            .map_err(|e| format!("import worker panicked: {e}"))??;
        stats.rows_imported += rows;
        if let Some(m) = max_pk {
            max_pk_seen.insert(name, m);
        }
    }

    finalize_import(&conn, plan, &max_pk_seen, &mut stats).await?;
    Ok(stats)
}

async fn import_one_table_pipelined(
    source_path: PathBuf,
    tbl: TableSchemaPlan,
    target: RdbDatabase,
    batch_size: usize,
    is_embedded: bool,
) -> Result<(String, u64, Option<i64>), String> {
    let pk_pos = autoinc_pos(&tbl);
    let (tx, mut rx) = mpsc::channel::<Result<Vec<Vec<RdbValue>>, String>>(2);
    let tbl_reader = tbl.clone();
    let reader_task = tokio::task::spawn_blocking(move || {
        let src_db = match crate::sqlite_ro::open_readonly(&source_path) {
            Ok(db) => db,
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
                return;
            }
        };
        let mut cur = match open_table_cursor(&src_db, &tbl_reader) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
                return;
            }
        };
        loop {
            match next_batch(&mut cur, batch_size) {
                Ok(batch) if batch.is_empty() => break,
                Ok(batch) => {
                    if tx.blocking_send(Ok(batch)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });

    let conn = target
        .connect()
        .map_err(|e| format!("table {} connect: {e}", tbl.name))?;
    prepare_bulk_connection(&conn).await?;

    let mut rows_imported = 0u64;
    let mut table_max = 0i64;
    while let Some(item) = rx.recv().await {
        let batch = item?;
        let blen = batch.len() as u64;
        update_max_pk(&batch, pk_pos, &mut table_max);
        insert_batch_fast(&conn, &tbl, batch, is_embedded).await?;
        rows_imported += blen;
    }
    let _ = reader_task.await;
    Ok((tbl.name, rows_imported, pk_pos.map(|_| table_max)))
}

async fn prepare_bulk_connection(conn: &RdbConnection) -> Result<(), String> {
    conn.execute("PRAGMA foreign_keys = OFF", ())
        .await
        .map_err(|e| format!("PRAGMA foreign_keys = OFF: {e}"))?;
    let _ = conn.execute("PRAGMA synchronous = NORMAL", ()).await;
    Ok(())
}

async fn create_tables(
    conn: &RdbConnection,
    plan: &ExportPlan,
    stats: &mut ImportStats,
) -> Result<(), String> {
    for tbl in &plan.tables {
        conn.execute(&tbl.create_sql, ())
            .await
            .map_err(|e| format!("CREATE TABLE {}: {e} (sql={})", tbl.name, tbl.create_sql))?;
        stats.tables_created += 1;
    }
    Ok(())
}

async fn finalize_import(
    conn: &RdbConnection,
    plan: &ExportPlan,
    max_pk_seen: &BTreeMap<String, i64>,
    stats: &mut ImportStats,
) -> Result<(), String> {
    for idx in &plan.indexes {
        conn.execute(&idx.create_sql, ())
            .await
            .map_err(|e| format!("CREATE INDEX {}: {e}", idx.name))?;
        stats.indexes_created += 1;
    }
    for tbl in &plan.tables {
        if let (Some(auto_col), Some(&seq_val)) = (&tbl.autoinc_col, plan.sequences.get(&tbl.name))
        {
            let max_seen = max_pk_seen.get(&tbl.name).copied().unwrap_or(0);
            if seq_val > max_seen {
                bump_sequence_via_rollback(conn, tbl, auto_col, seq_val).await?;
            }
        }
    }
    for trg in &plan.triggers {
        conn.execute(&trg.create_sql, ())
            .await
            .map_err(|e| format!("CREATE TRIGGER {}: {e}", trg.name))?;
        stats.triggers_created += 1;
    }
    conn.execute("PRAGMA foreign_keys = ON", ())
        .await
        .map_err(|e| format!("PRAGMA foreign_keys = ON: {e}"))?;
    stats.fk_violations = check_foreign_keys(conn, plan).await?;
    if stats.fk_violations > 0 {
        return Err(format!(
            "post-import FK check failed with {} violations",
            stats.fk_violations
        ));
    }
    Ok(())
}

fn autoinc_pos(tbl: &TableSchemaPlan) -> Option<usize> {
    tbl.autoinc_col
        .as_ref()
        .and_then(|ac| tbl.columns.iter().position(|c| c.name == *ac))
}

fn update_max_pk(batch: &[Vec<RdbValue>], pk_pos: Option<usize>, max_seen: &mut i64) {
    if let Some(pos) = pk_pos {
        for row in batch {
            if let Some(RdbValue::Integer(id)) = row.get(pos) {
                if *id > *max_seen {
                    *max_seen = *id;
                }
            }
        }
    }
}

fn est_row_bytes(row: &[RdbValue]) -> usize {
    row.iter()
        .map(|v| match v {
            RdbValue::Null | RdbValue::Integer(_) | RdbValue::Real(_) => 24,
            RdbValue::Text(s) => s.len() + 16,
            RdbValue::Blob(b) => (b.len() * 4) / 3 + 24,
        })
        .sum::<usize>()
        .max(24)
}

async fn insert_batch_fast(
    conn: &RdbConnection,
    tbl: &TableSchemaPlan,
    batch: Vec<Vec<RdbValue>>,
    is_embedded: bool,
) -> Result<(), String> {
    if is_embedded {
        let cols: Vec<String> = tbl.columns.iter().map(|c| c.name.clone()).collect();
        conn.bulk_insert_rows(&tbl.name, &cols, batch)
            .await
            .map_err(|e| format!("bulk insert into {}: {e}", tbl.name))?;
        return Ok(());
    }
    insert_batch_tx(conn, tbl, &batch, false).await
}

async fn insert_batch_tx(
    conn: &RdbConnection,
    tbl: &TableSchemaPlan,
    batch: &[Vec<RdbValue>],
    is_embedded: bool,
) -> Result<(), String> {
    let cols_sql = tbl
        .columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let ncols = tbl.columns.len();
    let row_ph = format!("({})", vec!["?"; ncols].join(", "));
    let max_rows = if is_embedded {
        MULTI_ROW_CHUNK_EMBEDDED
    } else {
        MULTI_ROW_CHUNK_REMOTE
    };
    let tx = conn
        .transaction()
        .await
        .map_err(|e| format!("begin import tx for {}: {e}", tbl.name))?;

    let mut pos = 0usize;
    while pos < batch.len() {
        let mut end = pos;
        let mut est_bytes = 0usize;
        while end < batch.len() && (end - pos) < max_rows {
            let rbytes = est_row_bytes(&batch[end]);
            if end > pos && est_bytes + rbytes > MAX_CHUNK_EST_BYTES {
                break;
            }
            est_bytes += rbytes;
            end += 1;
        }
        let chunk = &batch[pos..end];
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
        pos = end;
    }
    tx.commit()
        .await
        .map_err(|e| format!("commit import tx for {}: {e}", tbl.name))
}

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
