//! Hrana transport builder, runtime/SQL helpers & batch/vacuum/close methods split from `session` (`29-3`).

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use rdb_sql_client::hrana_client::{
    hrana_close_baton, hrana_drop_database, HranaTransport, TransportKind,
};
use rdb_sql_client::{RdbEndpoint, RdbError, RdbValue};
use tokio::runtime::Runtime;

use crate::descriptor::remove_proxy_file;
use crate::sql_lex::{is_mutating_sql, split_sql_statements};

use super::{ProxyQueryResult, SqliteFileProxy};

pub(super) fn is_dml_sql(sql: &str) -> bool {
    let mut s = sql.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map_or("", |(_, r)| r).trim_start();
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map_or("", |(_, r)| r).trim_start();
        } else {
            break;
        }
    }
    let kw: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    matches!(kw.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE")
}

pub(super) fn sql_leading_keyword(sql: &str) -> String {
    let mut s = sql.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map_or("", |(_, r)| r).trim_start();
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map_or("", |(_, r)| r).trim_start();
        } else {
            break;
        }
    }
    s.chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

pub(super) fn is_stale_baton_err(err: &RdbError) -> bool {
    match err {
        RdbError::Protocol(s) => {
            s.contains("STREAM_EXPIRED")
                || s.contains("BATON_INVALID")
                || s.contains("baton stream")
                || s.contains("invalid baton")
        }
        _ => false,
    }
}

static SHARED_RT: OnceLock<Result<Runtime, String>> = OnceLock::new();

pub(super) fn proxy_runtime() -> Result<&'static Runtime, RdbError> {
    let res = SHARED_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("rdb-sqlite-proxy")
            .build()
            .or_else(|_| tokio::runtime::Builder::new_current_thread().enable_all().build())
            .map_err(|e| format!("build rdb-sqlite-proxy tokio runtime failed: {e}"))
    });
    res.as_ref().map_err(|e| RdbError::Io(e.clone()))
}

impl SqliteFileProxy {
    pub async fn execute_batch_async(
        &self,
        script: &str,
    ) -> Result<Vec<ProxyQueryResult>, RdbError> {
        let stmts = split_sql_statements(script);
        if stmts.is_empty() {
            return Ok(Vec::new());
        }
        if stmts.len() == 1 {
            return Ok(vec![self.execute_async(&stmts[0], &[]).await?]);
        }
        if self.read_only && stmts.iter().any(|s| is_mutating_sql(s)) {
            return Err(RdbError::Sql(
                "SQLITE_READONLY: attempt to write a readonly database".into(),
            ));
        }
        const CHUNK: usize = 128;
        let mut out = Vec::with_capacity(stmts.len());
        for chunk in stmts.chunks(CHUNK) {
            let batch: Vec<(&str, Vec<RdbValue>)> =
                chunk.iter().map(|s| (s.as_str(), Vec::new())).collect();
            let results = self.execute_pipeline_async(&batch).await?;
            for r in results {
                out.push(ProxyQueryResult {
                    columns: r.rows.columns,
                    rows: r.rows.rows,
                    affected: r.affected,
                    last_insert_rowid: r.last_insert_rowid,
                });
            }
        }
        Ok(out)
    }

    /// Logical `VACUUM INTO` snapshot into another proxy `.db` file on the same server.
    pub async fn vacuum_into_proxy_async(&self, dest_path: &Path) -> Result<usize, RdbError> {
        let dest = Self::open_with_server(
            &dest_path.to_string_lossy(),
            Some(&self.descriptor.endpoint),
            false,
            true,
        )?;
        let tables = self
            .execute_async(
                "SELECT name, sql FROM sqlite_master WHERE type = 'table'",
                &[],
            )
            .await?;
        let mut copied_rows = 0usize;
        for row in &tables.rows {
            let Some(RdbValue::Text(name)) = row.first() else {
                continue;
            };
            let Some(RdbValue::Text(ddl)) = row.get(1) else {
                continue;
            };
            if name.starts_with("sqlite_") {
                continue;
            }
            dest.execute_async(ddl, &[]).await?;
            let data = self
                .execute_async(&format!("SELECT * FROM \"{name}\""), &[])
                .await?;
            if data.rows.is_empty() {
                continue;
            }
            let placeholders = vec!["?"; data.columns.len()].join(", ");
            let ins = format!("INSERT INTO \"{name}\" VALUES ({placeholders})");
            let mut batch: Vec<(&str, Vec<RdbValue>)> = Vec::with_capacity(data.rows.len());
            for r in &data.rows {
                batch.push((ins.as_str(), r.clone()));
            }
            copied_rows += batch.len();
            dest.execute_pipeline_async(&batch).await?;
        }
        dest.close_async().await;
        Ok(copied_rows)
    }

    /// Explicitly close the remote Hrana baton (rolling back any uncommitted txn).
    pub async fn close_async(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let tok = self.baton.lock().unwrap_or_else(|e| e.into_inner()).take();
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            let uds = Arc::clone(uds_mu);
            let _ = tokio::task::spawn_blocking(move || {
                uds.lock().unwrap_or_else(|e| e.into_inner()).close_stream();
            })
            .await;
            if self.descriptor.ephemeral_memory {
                let _ = hrana_drop_database(&self.transport).await;
            }
            return;
        }
        if let Some(b) = tok {
            hrana_close_baton(&self.transport, &b).await;
        }
        if self.descriptor.ephemeral_memory {
            let _ = hrana_drop_database(&self.transport).await;
        }
    }

    pub fn close_sync(&self) {
        #[cfg(unix)]
        if let Some(uds_mu) = &self.sync_uds {
            if !self.descriptor.ephemeral_memory {
                if !self.closed.swap(true, Ordering::AcqRel) {
                    let _ = self.baton.lock().unwrap_or_else(|e| e.into_inner()).take();
                    uds_mu.lock().unwrap_or_else(|e| e.into_inner()).close_stream();
                }
                return;
            }
        }
        if let Ok(rt) = proxy_runtime() {
            rt.block_on(self.close_async());
        }
    }

    /// Drop remote namespace tables on `rdb` Server and remove local proxy file.
    pub async fn drop_database_async(&self) -> Result<(), RdbError> {
        self.close_async().await;
        hrana_drop_database(&self.transport).await?;
        if let Some(ref p) = self.file_path {
            remove_proxy_file(p)?;
        }
        Ok(())
    }
}

pub(super) fn build_transport(ep: RdbEndpoint, database: Option<String>) -> Result<HranaTransport, RdbError> {
    match ep {
        RdbEndpoint::UnixSocket { path, token } => Ok(HranaTransport {
            kind: TransportKind::Unix { path },
            token,
            database,
        }),
        RdbEndpoint::Cluster {
            urls,
            token,
            read_preference,
        } => Ok(HranaTransport {
            kind: TransportKind::Cluster {
                urls,
                primary_idx: std::sync::atomic::AtomicUsize::new(0),
                replica_rr: std::sync::atomic::AtomicUsize::new(0),
                read_preference,
            },
            token,
            database,
        }),
        _ => Err(RdbError::InvalidArgument(
            "sqlite proxy endpoint must be http://, https://, rdb://, libsql://, or unix://".into(),
        )),
    }
}

// Lexical SQL splitting & read-only guard live in `crate::sql_lex`.
