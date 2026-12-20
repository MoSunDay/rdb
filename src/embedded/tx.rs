//! Explicit MVCC transaction handle (`EmbeddedTx`) with RAII auto-rollback on
//! drop so uncommitted snapshots and row latches never leak.

use crate::sql::tx;

use super::conn::{conn_execute, conn_query, EmbeddedConn};
use super::value::{next_row, EmbeddedError, EmbeddedRow, EmbeddedRows, EmbeddedValue, TxBehavior};

/// Active explicit MVCC transaction scoped to one [`EmbeddedConn`].
/// Dropping without calling [`commit`] automatically rolls back the snapshot
/// and releases every row latch.
pub struct EmbeddedTx<'a> {
    conn: &'a EmbeddedConn,
    finished: bool,
}

impl Drop for EmbeddedTx<'_> {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(mut guard) = self.conn.sess.try_lock() {
                if let Some(txn) = guard.txn.take() {
                    tx::rollback(&self.conn.db.shared.sql_ts, txn);
                }
            }
        }
    }
}

/// Begin an explicit transaction on `conn` using `behavior`.
pub async fn begin_tx(
    conn: &EmbeddedConn,
    behavior: TxBehavior,
) -> Result<EmbeddedTx<'_>, EmbeddedError> {
    let begin_sql = match behavior {
        TxBehavior::Deferred => "BEGIN",
        TxBehavior::Immediate => "BEGIN IMMEDIATE",
        TxBehavior::Exclusive => "BEGIN EXCLUSIVE",
        TxBehavior::Concurrent => "BEGIN CONCURRENT",
    };
    conn_execute(conn, begin_sql, &[]).await?;
    Ok(EmbeddedTx {
        conn,
        finished: false,
    })
}

impl EmbeddedTx<'_> {
    /// Execute one parameterized DML statement inside this transaction.
    pub async fn execute(&self, sql: &str, params: &[EmbeddedValue]) -> Result<u64, EmbeddedError> {
        conn_execute(self.conn, sql, params).await
    }

    /// Execute one parameterized query inside this transaction's MVCC snapshot.
    pub async fn query(
        &self,
        sql: &str,
        params: &[EmbeddedValue],
    ) -> Result<EmbeddedRows, EmbeddedError> {
        conn_query(self.conn, sql, params).await
    }

    /// Execute one query and return its first row or [`EmbeddedError::QueryReturnedNoRows`].
    pub async fn query_row(
        &self,
        sql: &str,
        params: &[EmbeddedValue],
    ) -> Result<EmbeddedRow, EmbeddedError> {
        let mut rows = conn_query(self.conn, sql, params).await?;
        next_row(&mut rows).ok_or(EmbeddedError::QueryReturnedNoRows)
    }

    /// Atomically commit all staged writes and release the MVCC snapshot.
    pub async fn commit(mut self) -> Result<(), EmbeddedError> {
        self.finished = true;
        conn_execute(self.conn, "COMMIT", &[]).await?;
        Ok(())
    }

    /// Explicitly roll back all staged writes and release the MVCC snapshot.
    pub async fn rollback(mut self) -> Result<(), EmbeddedError> {
        self.finished = true;
        conn_execute(self.conn, "ROLLBACK", &[]).await?;
        Ok(())
    }
}
