//! Low-memory streaming per-table verification: compares row counts, PK min/max
//! bounds, and canonical ordered SHA-256 digests across source SQLite and target
//! `rdb`, rendering both JSON and Markdown reconciliation reports.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rdb_sql_client::{RdbConnection, RdbDatabase, RdbValue};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::export::{open_table_cursor, quote_ident};
use crate::schema::{ExportPlan, TableSchemaPlan};
use crate::sqlite_ro::{next_batch, SqliteRoDb};

/// Verification result for one migrated table.
#[derive(Debug, Clone, Serialize)]
pub struct TableVerifyReport {
    pub table: String,
    pub source_rows: u64,
    pub target_rows: u64,
    pub pk_min: Option<String>,
    pub pk_max: Option<String>,
    pub source_sha256: String,
    pub target_sha256: String,
    pub matched: bool,
}

/// Top-level migration verification report (JSON + Markdown).
#[derive(Debug, Clone, Serialize)]
pub struct MigrateReport {
    pub source: String,
    pub target: String,
    pub tables: Vec<TableVerifyReport>,
    pub total_source_rows: u64,
    pub total_target_rows: u64,
    pub mismatched_tables: usize,
    pub fk_violations: u64,
    pub passed: bool,
}

/// Stream every table in `plan` from both `src_db` and `target`, computing
/// row counts, PK intervals, and canonical ordered SHA-256 hashes in O(batch_size) RAM.
pub async fn verify_streaming(
    src_db: &SqliteRoDb,
    plan: &ExportPlan,
    target: &RdbDatabase,
    source_label: &str,
    target_label: &str,
    batch_size: usize,
    fk_violations: u64,
) -> Result<MigrateReport, String> {
    let conn = target
        .connect()
        .map_err(|e| format!("verify connect: {e}"))?;
    let mut reports = Vec::with_capacity(plan.tables.len());
    let mut total_src = 0u64;
    let mut total_dst = 0u64;
    let mut mismatched = 0usize;

    for tbl in &plan.tables {
        let rep = verify_one_table(src_db, &conn, tbl, batch_size).await?;
        total_src += rep.source_rows;
        total_dst += rep.target_rows;
        if !rep.matched {
            mismatched += 1;
        }
        reports.push(rep);
    }
    let passed = mismatched == 0 && fk_violations == 0;
    Ok(MigrateReport {
        source: source_label.to_string(),
        target: target_label.to_string(),
        tables: reports,
        total_source_rows: total_src,
        total_target_rows: total_dst,
        mismatched_tables: mismatched,
        fk_violations,
        passed,
    })
}

/// Parallel multi-table SHA-256 verification (`10-5` T17): verifies up to 4 tables
/// concurrently and hashes each table's SQLite source (blocking thread) in
/// parallel with its `rdb` target scan.
pub async fn verify_streaming_parallel(
    source_path: &Path,
    plan: &ExportPlan,
    target: &RdbDatabase,
    source_label: &str,
    target_label: &str,
    batch_size: usize,
    fk_violations: u64,
) -> Result<MigrateReport, String> {
    let sem = Arc::new(Semaphore::new(4));
    let mut handles = Vec::with_capacity(plan.tables.len());
    for (idx, tbl) in plan.tables.iter().cloned().enumerate() {
        let sem_c = Arc::clone(&sem);
        let src_p = PathBuf::from(source_path);
        let db_c = target.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem_c
                .acquire_owned()
                .await
                .map_err(|e| format!("verify semaphore closed: {e}"))?;
            let rep = verify_one_table_parallel(src_p, &db_c, tbl, batch_size).await?;
            Ok::<(usize, TableVerifyReport), String>((idx, rep))
        }));
    }
    let mut indexed = Vec::with_capacity(plan.tables.len());
    for h in handles {
        indexed.push(
            h.await
                .map_err(|e| format!("verify worker panicked: {e}"))??,
        );
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let mut reports = Vec::with_capacity(indexed.len());
    let mut total_src = 0u64;
    let mut total_dst = 0u64;
    let mut mismatched = 0usize;
    for (_, rep) in indexed {
        total_src += rep.source_rows;
        total_dst += rep.target_rows;
        if !rep.matched {
            mismatched += 1;
        }
        reports.push(rep);
    }
    let passed = mismatched == 0 && fk_violations == 0;
    Ok(MigrateReport {
        source: source_label.to_string(),
        target: target_label.to_string(),
        tables: reports,
        total_source_rows: total_src,
        total_target_rows: total_dst,
        mismatched_tables: mismatched,
        fk_violations,
        passed,
    })
}

async fn verify_one_table_parallel(
    source_path: PathBuf,
    target: &RdbDatabase,
    tbl: TableSchemaPlan,
    batch_size: usize,
) -> Result<TableVerifyReport, String> {
    let real_flags: Vec<bool> = tbl
        .columns
        .iter()
        .map(|c| {
            let up = c.decl_type.to_ascii_uppercase();
            up.contains("REAL") || up.contains("DOUBLE") || up.contains("FLOAT")
        })
        .collect();
    let pk_idx = tbl
        .pk_cols
        .first()
        .and_then(|pk| tbl.columns.iter().position(|c| c.name == *pk));

    let tbl_src = tbl.clone();
    let flags_src = real_flags.clone();
    let src_task = tokio::task::spawn_blocking(move || {
        let src_db = crate::sqlite_ro::open_readonly(&source_path)?;
        let mut src_hasher = Sha256::new();
        let mut src_rows = 0u64;
        let mut pk_min: Option<String> = None;
        let mut pk_max: Option<String> = None;
        let mut cur = open_table_cursor(&src_db, &tbl_src)?;
        loop {
            let batch = next_batch(&mut cur, batch_size)?;
            if batch.is_empty() {
                break;
            }
            for row in &batch {
                hash_canonical_row(&mut src_hasher, row, &flags_src);
                if let Some(i) = pk_idx {
                    let s = format_pk_bound(&row[i]);
                    if pk_min.is_none() {
                        pk_min = Some(s.clone());
                    }
                    pk_max = Some(s);
                }
                src_rows += 1;
            }
        }
        let src_sha = hex::encode(src_hasher.finalize());
        Ok::<(u64, Option<String>, Option<String>, String), String>((
            src_rows, pk_min, pk_max, src_sha,
        ))
    });

    let conn = target
        .connect()
        .map_err(|e| format!("verify {} connect: {e}", tbl.name))?;
    let dst_fut = hash_target_table(&conn, &tbl, &real_flags, batch_size.max(25_000));
    let (src_joined, dst_res) = tokio::join!(src_task, dst_fut);
    let (src_rows, pk_min, pk_max, src_sha) =
        src_joined.map_err(|e| format!("source verify thread panicked: {e}"))??;
    let (dst_rows, dst_sha) = dst_res?;
    let matched = src_rows == dst_rows && src_sha == dst_sha;
    Ok(TableVerifyReport {
        table: tbl.name,
        source_rows: src_rows,
        target_rows: dst_rows,
        pk_min,
        pk_max,
        source_sha256: src_sha,
        target_sha256: dst_sha,
        matched,
    })
}

async fn verify_one_table(
    src_db: &SqliteRoDb,
    conn: &RdbConnection,
    tbl: &TableSchemaPlan,
    batch_size: usize,
) -> Result<TableVerifyReport, String> {
    let real_flags: Vec<bool> = tbl
        .columns
        .iter()
        .map(|c| {
            let up = c.decl_type.to_ascii_uppercase();
            up.contains("REAL") || up.contains("DOUBLE") || up.contains("FLOAT")
        })
        .collect();
    let pk_idx = tbl
        .pk_cols
        .first()
        .and_then(|pk| tbl.columns.iter().position(|c| c.name == *pk));

    // 1. Stream source SQLite table into SHA-256 hasher.
    let mut src_hasher = Sha256::new();
    let mut src_rows = 0u64;
    let mut pk_min: Option<String> = None;
    let mut pk_max: Option<String> = None;
    let mut cur = open_table_cursor(src_db, tbl)?;
    loop {
        let batch = next_batch(&mut cur, batch_size)?;
        if batch.is_empty() {
            break;
        }
        for row in &batch {
            hash_canonical_row(&mut src_hasher, row, &real_flags);
            if let Some(i) = pk_idx {
                let s = format_pk_bound(&row[i]);
                if pk_min.is_none() {
                    pk_min = Some(s.clone());
                }
                pk_max = Some(s);
            }
            src_rows += 1;
        }
    }
    let source_sha256 = hex::encode(src_hasher.finalize());

    // 2. Stream target `rdb` table using keyset pagination (single PK) or paged ORDER BY.
    let (target_rows, target_sha256) =
        hash_target_table(conn, tbl, &real_flags, batch_size).await?;

    let matched = src_rows == target_rows && source_sha256 == target_sha256;
    Ok(TableVerifyReport {
        table: tbl.name.clone(),
        source_rows: src_rows,
        target_rows,
        pk_min,
        pk_max,
        source_sha256,
        target_sha256,
        matched,
    })
}

async fn hash_target_table(
    conn: &RdbConnection,
    tbl: &TableSchemaPlan,
    real_flags: &[bool],
    batch_size: usize,
) -> Result<(u64, String), String> {
    let cols_sql = tbl
        .columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let mut hasher = Sha256::new();
    let mut count = 0u64;

    if tbl.pk_cols.len() == 1 {
        let pk_col = &tbl.pk_cols[0];
        let pk_idx = tbl
            .columns
            .iter()
            .position(|c| c.name == *pk_col)
            .unwrap_or(0);
        let mut last_pk: Option<RdbValue> = None;
        loop {
            let mut rows = if let Some(prev) = &last_pk {
                let sql = format!(
                    "SELECT {cols_sql} FROM {} WHERE {} > ? ORDER BY {} ASC LIMIT {batch_size}",
                    quote_ident(&tbl.name),
                    quote_ident(pk_col),
                    quote_ident(pk_col)
                );
                conn.query(&sql, vec![prev.clone()])
                    .await
                    .map_err(|e| format!("verify target {}: {e}", tbl.name))?
            } else {
                let sql = format!(
                    "SELECT {cols_sql} FROM {} ORDER BY {} ASC LIMIT {batch_size}",
                    quote_ident(&tbl.name),
                    quote_ident(pk_col)
                );
                conn.query(&sql, ())
                    .await
                    .map_err(|e| format!("verify target {}: {e}", tbl.name))?
            };
            let mut page_len = 0usize;
            while let Some(r) = rows.next_row() {
                hash_canonical_row(&mut hasher, &r.values, real_flags);
                last_pk = r.values.get(pk_idx).cloned();
                count += 1;
                page_len += 1;
            }
            if page_len < batch_size {
                break;
            }
        }
    } else {
        let order = tbl
            .pk_cols
            .iter()
            .map(|k| format!("{} ASC", quote_ident(k)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut offset = 0usize;
        loop {
            let sql = if order.is_empty() {
                format!(
                    "SELECT {cols_sql} FROM {} LIMIT {batch_size} OFFSET {offset}",
                    quote_ident(&tbl.name)
                )
            } else {
                format!(
                    "SELECT {cols_sql} FROM {} ORDER BY {order} LIMIT {batch_size} OFFSET {offset}",
                    quote_ident(&tbl.name)
                )
            };
            let mut rows = conn
                .query(&sql, ())
                .await
                .map_err(|e| format!("verify target {}: {e}", tbl.name))?;
            let mut page_len = 0usize;
            while let Some(r) = rows.next_row() {
                hash_canonical_row(&mut hasher, &r.values, real_flags);
                count += 1;
                page_len += 1;
            }
            offset += page_len;
            if page_len < batch_size {
                break;
            }
        }
    }
    Ok((count, hex::encode(hasher.finalize())))
}

fn hash_canonical_row(h: &mut Sha256, row: &[RdbValue], real_flags: &[bool]) {
    h.update((row.len() as u32).to_be_bytes());
    for (idx, val) in row.iter().enumerate() {
        let is_real = real_flags.get(idx).copied().unwrap_or(false);
        match val {
            RdbValue::Null => h.update([0u8]),
            RdbValue::Integer(i) if is_real => {
                h.update([2u8]);
                let f = *i as f64;
                h.update((if f == 0.0 { 0.0f64 } else { f }).to_be_bytes());
            }
            RdbValue::Integer(i) => {
                h.update([1u8]);
                h.update(i.to_be_bytes());
            }
            RdbValue::Real(f) => {
                h.update([2u8]);
                h.update((if *f == 0.0 { 0.0f64 } else { *f }).to_be_bytes());
            }
            RdbValue::Text(s) => {
                h.update([3u8]);
                h.update((s.len() as u64).to_be_bytes());
                h.update(s.as_bytes());
            }
            RdbValue::Blob(b) => {
                h.update([4u8]);
                h.update((b.len() as u64).to_be_bytes());
                h.update(b);
            }
        }
    }
}

fn format_pk_bound(v: &RdbValue) -> String {
    match v {
        RdbValue::Null => "NULL".to_string(),
        RdbValue::Integer(i) => i.to_string(),
        RdbValue::Real(f) => f.to_string(),
        RdbValue::Text(s) => s.clone(),
        RdbValue::Blob(b) => hex::encode(b),
    }
}

/// Render a human-readable Markdown reconciliation report.
pub fn render_markdown(rep: &MigrateReport) -> String {
    let mut md = String::new();
    md.push_str("# `rdb-migrate-sqlite` Migration Verification Report\n\n");
    md.push_str(&format!("- **Source**: `{}`\n", rep.source));
    md.push_str(&format!("- **Target**: `{}`\n", rep.target));
    md.push_str(&format!(
        "- **Result**: `{}` (total_source_rows={}, total_target_rows={}, mismatched_tables={}, fk_violations={})\n\n",
        if rep.passed { "PASS" } else { "FAIL" },
        rep.total_source_rows,
        rep.total_target_rows,
        rep.mismatched_tables,
        rep.fk_violations
    ));
    md.push_str("| Table | Source Rows | Target Rows | PK Range | Source SHA-256 (16) | Target SHA-256 (16) | Status |\n");
    md.push_str("|---|---:|---:|---|---|---|---|\n");
    for t in &rep.tables {
        let range = match (&t.pk_min, &t.pk_max) {
            (Some(a), Some(b)) => format!("{a}..{b}"),
            _ => "-".to_string(),
        };
        md.push_str(&format!(
            "| `{}` | {} | {} | `{}` | `{}` | `{}` | {} |\n",
            t.table,
            t.source_rows,
            t.target_rows,
            range,
            &t.source_sha256[..16.min(t.source_sha256.len())],
            &t.target_sha256[..16.min(t.target_sha256.len())],
            if t.matched { "MATCH" } else { "MISMATCH" }
        ));
    }
    md
}
