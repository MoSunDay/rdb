//! Offline streaming SQLite/Turso -> `rdb` migration and SHA-256 verification
//! library backing the `rdb-migrate-sqlite` CLI tool.
//!
//! Safety guarantees:
//! - Source SQLite files are opened strictly read-only (`SQLITE_OPEN_READONLY`)
//!   after refusing known live production paths and active live WAL/SHM pairs.
//! - Data moves in bounded streaming batches (default 5,000 rows/batch) with
//!   constant memory, supporting 244MB+ / 1M+ row databases cleanly.

pub mod export;
pub mod import;
pub mod schema;
pub mod sqlite_ro;
pub mod verify;

use std::path::PathBuf;

use rdb_sql_client::RdbDatabase;

pub use export::{check_offline_snapshot, inspect_source, DEFAULT_BATCH_SIZE};
pub use import::{import_streaming, import_streaming_parallel, ImportStats};
pub use schema::{ExportPlan, ForeignKeySpec, IndexPlan, TableSchemaPlan, TriggerPlan};
pub use verify::{
    render_markdown, verify_streaming, verify_streaming_parallel, MigrateReport, TableVerifyReport,
};

/// Configuration for one end-to-end migration + verification run.
#[derive(Debug, Clone)]
pub struct MigrateOpts {
    pub source: PathBuf,
    pub target_label: String,
    pub batch_size: usize,
    pub verify_only: bool,
}

/// Run offline-safety check, streaming import (unless `verify_only`), and full
/// per-table row-count + PK-range + ordered SHA-256 verification.
pub async fn run_migration(
    opts: &MigrateOpts,
    target: &RdbDatabase,
) -> Result<MigrateReport, String> {
    check_offline_snapshot(&opts.source)?;
    let (src_db, plan) = inspect_source(&opts.source)?;
    drop(src_db);
    let batch_size = opts.batch_size.max(1);
    let fk_violations = if opts.verify_only {
        0
    } else {
        import_streaming_parallel(&opts.source, &plan, target, batch_size)
            .await?
            .fk_violations
    };
    verify_streaming_parallel(
        &opts.source,
        &plan,
        target,
        &opts.source.display().to_string(),
        &opts.target_label,
        batch_size,
        fk_violations,
    )
    .await
}
