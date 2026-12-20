//! Offline-snapshot safety guards and fixed-batch (5,000 rows/batch) streaming
//! SQLite source exporter.

use std::path::Path;

use crate::schema::{build_export_plan, ExportPlan, TableSchemaPlan};
use crate::sqlite_ro::{open_cursor, open_readonly, SqliteCursor, SqliteRoDb};

/// Default streaming batch size (keeps migration RAM constant for 244MB+ DBs).
pub const DEFAULT_BATCH_SIZE: usize = 5_000;

/// Live production database path prefixes that `rdb-migrate` MUST refuse.
const FORBIDDEN_LIVE_PREFIXES: &[&str] = &[
    "/data2/cg-data/",
    "/root/opencoder/",
    "/root/xianmeng/data/",
];

/// Validate that `src` is a clean offline snapshot copy rather than a live
/// production database file.
pub fn check_offline_snapshot(src: &Path) -> Result<(), String> {
    let raw = src.to_string_lossy();
    for forbidden in FORBIDDEN_LIVE_PREFIXES {
        if raw.starts_with(forbidden) {
            return Err(format!(
                "refusing to open live production database path '{}'; copy an offline snapshot first",
                src.display()
            ));
        }
    }
    let meta = std::fs::symlink_metadata(src)
        .map_err(|e| format!("source snapshot {} unavailable: {e}", src.display()))?;
    if meta.file_type().is_symlink() {
        let canon = std::fs::canonicalize(src)
            .map_err(|e| format!("resolve symlink {}: {e}", src.display()))?;
        let canon_s = canon.to_string_lossy();
        for forbidden in FORBIDDEN_LIVE_PREFIXES {
            if canon_s.starts_with(forbidden) {
                return Err(format!(
                    "refusing symlink {} pointing into live production path {}",
                    src.display(),
                    canon.display()
                ));
            }
        }
    } else if !meta.is_file() {
        return Err(format!(
            "source snapshot {} is not a regular SQLite file",
            src.display()
        ));
    }
    // Reject active live WAL+SHM pairs (uncheckpointed live writer signature).
    let wal_path = format!("{}-wal", src.display());
    let shm_path = format!("{}-shm", src.display());
    if let (Ok(wal_meta), Ok(_)) = (std::fs::metadata(&wal_path), std::fs::metadata(&shm_path)) {
        if wal_meta.len() > 0 {
            return Err(format!(
                "refusing live SQLite database {} with active WAL ({} bytes) and SHM; run offline backup/checkpoint first",
                src.display(),
                wal_meta.len()
            ));
        }
    }
    Ok(())
}

/// Open an offline SQLite snapshot strictly read-only and build its
/// FK-topologically-sorted [`ExportPlan`].
pub fn inspect_source(src: &Path) -> Result<(SqliteRoDb, ExportPlan), String> {
    check_offline_snapshot(src)?;
    let db = open_readonly(src)?;
    let plan = build_export_plan(&db)?;
    Ok((db, plan))
}

/// Open a deterministic PK-ordered streaming cursor over `table`.
pub fn open_table_cursor<'a>(
    db: &'a SqliteRoDb,
    table: &TableSchemaPlan,
) -> Result<SqliteCursor<'a>, String> {
    let sql = table_select_sql(table);
    open_cursor(db, &sql)
}

/// Build deterministic `SELECT ... FROM "table" ORDER BY pk... ASC` query.
pub fn table_select_sql(table: &TableSchemaPlan) -> String {
    let cols = table
        .columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let order = if table.pk_cols.is_empty() {
        "rowid ASC".to_string()
    } else {
        table
            .pk_cols
            .iter()
            .map(|k| format!("{} ASC", quote_ident(k)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "SELECT {cols} FROM {} ORDER BY {order}",
        quote_ident(&table.name)
    )
}

/// Quote a SQL identifier safely with backticks (valid in both SQLite and `rdb`).
pub fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}
