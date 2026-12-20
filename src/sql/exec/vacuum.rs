//! `VACUUM` and `VACUUM INTO <target>` online hot-backup executor (`03-3`).
//!
//! Routes directly through [`crate::storage_port::tx_backup::create_checkpoint`]
//! on a blocking worker thread so online concurrent reads & writes are never
//! blocked, and Stage 2 (`06-1`) automatically switches to ORkv's O(1) hardlink
//! hot-backup checkpoint with zero SQL-layer changes.

use std::path::{Component, Path, PathBuf};

use crate::sql::exec::expr::eval;
use crate::sql::exec::scan::FromScope;
use crate::sql::exec::ExecOutcome;
use crate::sql::parse::ast::Expr;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::Value;
use crate::state::Shared;
use crate::storage_port::{from_legacy_store, tx_backup};

/// Execute `VACUUM` or `VACUUM INTO <expr>`.
pub(crate) async fn execute(shared: &Shared, target: Option<&Expr>) -> SqlResult<ExecOutcome> {
    let Some(target_expr) = target else {
        // Plain `VACUUM`: MVCC/RocksDB compaction is background-managed; succeed as online no-op.
        return Ok(ExecOutcome::Ok);
    };
    let val = eval(target_expr, &FromScope::default(), &[])?;
    let raw_path = match val {
        Value::Str(s) => s,
        other => {
            return Err(SqlError::new(
                ErrorCode::WrongValue,
                format!("VACUUM INTO target must be a path string, got {other:?}"),
            ));
        }
    };
    let dest = validate_target_path(shared, &raw_path)?;
    let store = shared.store.clone();
    tokio::task::spawn_blocking(move || {
        let port = from_legacy_store(store);
        tx_backup::create_checkpoint(&port, &dest)
            .map_err(|e| SqlError::new(ErrorCode::Unknown, format!("VACUUM INTO failed: {e}")))
    })
    .await
    .map_err(|e| {
        SqlError::new(
            ErrorCode::Unknown,
            format!("VACUUM INTO worker failed: {e}"),
        )
    })??;
    Ok(ExecOutcome::Ok)
}

/// Security & safety redlines:
/// 1. Reject empty paths, NUL bytes, and `..` path-traversal components.
/// 2. Reject overwriting or writing inside the active store directory.
/// 3. Reject an already-existing destination path.
fn validate_target_path(shared: &Shared, raw: &str) -> SqlResult<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            "VACUUM INTO target path must be non-empty and contain no NUL bytes",
        ));
    }
    let path = PathBuf::from(raw);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("VACUUM INTO forbids path traversal ('..'): '{raw}'"),
        ));
    }
    if path.exists() {
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            format!("VACUUM INTO destination already exists: '{raw}'"),
        ));
    }
    let resolved = resolve_with_canonical_parent(&path)?;
    let active_data = crate::store::data_path(&shared.conf.store_path, &shared.conf.bind);
    for forbidden in [active_data.as_path(), Path::new(&shared.conf.store_path)] {
        if let Ok(canon_forbidden) = std::fs::canonicalize(forbidden) {
            if resolved == canon_forbidden
                || resolved.starts_with(&canon_forbidden)
                || canon_forbidden.starts_with(&resolved)
            {
                return Err(SqlError::new(
                    ErrorCode::WrongValue,
                    format!("VACUUM INTO cannot target or overlap active store directory: '{raw}'"),
                ));
            }
        }
    }
    Ok(path)
}

fn resolve_with_canonical_parent(path: &Path) -> SqlResult<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| SqlError::new(ErrorCode::Unknown, format!("cwd error: {e}")))?
            .join(path)
    };
    let Some(parent) = abs.parent() else {
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            "VACUUM INTO target must have a parent directory",
        ));
    };
    let Some(file_name) = abs.file_name() else {
        return Err(SqlError::new(
            ErrorCode::WrongValue,
            "VACUUM INTO target must name a destination path",
        ));
    };
    if let Ok(canon_parent) = std::fs::canonicalize(parent) {
        Ok(canon_parent.join(file_name))
    } else {
        Ok(abs)
    }
}
