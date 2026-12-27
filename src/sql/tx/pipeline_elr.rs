//! Scoped Aether ELR single-`fdatasync` barrier for multi-statement SQL write pipelines (`33-3`).
//!
//! When a Hrana `/v2`/`/v3/pipeline`, UDS `RDBB` stream pipeline, or PGWire Extended
//! `N×(Bind+Execute)+Sync` pipeline executes autocommit DML statements:
//! - Each statement performs full MVCC/UNIQUE/CHECK/FK/Trigger validation, writes its WAL
//!   frame + MemTable via `stage_batch_elr` (Stage A, ~4µs), releases row/commit latches,
//!   and records `(staged, start_ts, end_ts)` into `SqlSession::pending_elr`.
//! - Subsequent statements inside the SAME session observe `session_read_ts = now().max(max_end_ts)`,
//!   giving immediate read-your-own-writes visibility while external readers stay pinned below
//!   the unreleased `horizons` until Stage B `fdatasync` completes.
//! - Before returning HTTP 200 / UDS reply / PG `ReadyForQuery` (or before any `SELECT`/DDL/`BEGIN`),
//!   `flush_deferred_elr` awaits ONE `wait_elr_durable(max_staged)` (`wal_durable_lsn >= max_wal_lsn`,
//!   `SyncMode::Full`, `RPO=0`) and batch-releases all pinned horizons on `Oracle`.

use std::sync::Arc;

#[cfg(feature = "backend-orkv")]
use orkv_lsm::write::StagedWrite;

use crate::sql::exec::SqlSession;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::tx::ts::CommitHorizonGuard;
use crate::sql::tx::Oracle;
use crate::state::Shared;
use crate::store::{ops, WriteBatch};

/// Per-pipeline deferred Aether ELR state held on [`SqlSession`] only while executing a pipeline.
#[derive(Debug, Clone, Default)]
pub struct DeferredElrBatch {
    #[cfg(feature = "backend-orkv")]
    pub max_staged: Option<StagedWrite>,
    pub horizons: Vec<u64>,
    pub max_end_ts: u64,
    pub total_bytes: usize,
    pub staged_ops: usize,
}

impl DeferredElrBatch {
    /// Merge one Stage-A `StagedWrite` and its pinned `Oracle` horizon into the deferred batch.
    #[cfg(feature = "backend-orkv")]
    pub fn record_staged(
        &mut self,
        staged: StagedWrite,
        horizon_start_ts: Option<u64>,
        end_ts: u64,
        bytes: usize,
    ) {
        match &mut self.max_staged {
            None => self.max_staged = Some(staged),
            Some(prev) => {
                *prev = StagedWrite {
                    base_seq: prev.base_seq.min(staged.base_seq),
                    commit_seq: prev.commit_seq.max(staged.commit_seq),
                    wal_lsn: prev.wal_lsn.max(staged.wal_lsn),
                    need_flush: prev.need_flush | staged.need_flush,
                };
            }
        }
        if let Some(st) = horizon_start_ts {
            self.horizons.push(st);
        }
        if end_ts > self.max_end_ts {
            self.max_end_ts = end_ts;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.staged_ops = self.staged_ops.saturating_add(1);
    }
}

/// Effective MVCC read timestamp for autocommit operations on `sess`: sees all writes already
/// staged earlier in the SAME pipeline while external readers remain pinned before `fdatasync`.
#[inline]
pub fn session_read_ts(shared: &Shared, sess: &SqlSession) -> u64 {
    shared.sql_ts.now().max(sess.staged_visible_ts())
}

/// Record one Stage-A ELR write into `sess.pending_elr` without awaiting `fdatasync` yet.
#[cfg(feature = "backend-orkv")]
pub fn defer_staged_write(
    sess: &mut SqlSession,
    staged: StagedWrite,
    horizon_start_ts: Option<u64>,
    end_ts: u64,
    bytes: usize,
) {
    sess.pending_elr
        .get_or_insert_with(DeferredElrBatch::default)
        .record_staged(staged, horizon_start_ts, end_ts, bytes);
}

/// Commit a fast-path SQL [`WriteBatch`] via Stage-A deferred ELR when `sess.defer_elr_sync` is
/// active on an ORkv ordered-native table (`SyncMode::Full`), or fall back to standard durable write.
#[allow(clippy::too_many_arguments)]
pub async fn commit_or_defer_sql_batch<G>(
    shared: &Shared,
    sess: &mut SqlSession,
    schema_ordered: bool,
    batch: WriteBatch,
    write_guard: G,
    horizon_guard: CommitHorizonGuard<'_>,
    start_ts: u64,
    end_ts: u64,
) -> SqlResult<usize> {
    #[cfg(feature = "backend-orkv")]
    let can_defer = sess.defer_elr_sync
        && schema_ordered
        && sess.pragmas.synchronous >= 2
        && match &*shared.store {
            #[allow(irrefutable_let_patterns)]
            crate::store::Store::Orkv(orkv) => crate::store::orkv_store::supports_elr(orkv),
            #[allow(unreachable_patterns)]
            _ => false,
        };
    #[cfg(not(feature = "backend-orkv"))]
    let can_defer = {
        let _ = (schema_ordered, start_ts, end_ts);
        false
    };

    if can_defer {
        #[cfg(feature = "backend-orkv")]
        {
            let batch_bytes = batch.size_in_bytes();
            let _ac = crate::sql::tx::group_commit_elr::enter_autocommit_elr(&shared.store);
            #[allow(irrefutable_let_patterns)]
            let staged = if let crate::store::Store::Orkv(orkv) = &*shared.store {
                crate::store::orkv_store::stage_batch_elr(orkv, batch).map_err(SqlError::from)?
            } else {
                None
            };
            drop(write_guard);
            if let Some(sw) = staged {
                std::mem::forget(horizon_guard);
                defer_staged_write(sess, sw, Some(start_ts), end_ts, batch_bytes);
                return Ok(1);
            }
            horizon_guard.finish_and_await_visible().await;
            return Ok(1);
        }
    }
    let ws = ops::batch_write_sql_async(Arc::clone(&shared.store), batch, sess.pragmas.synchronous)
        .await
        .map_err(SqlError::from)?;
    drop(write_guard);
    horizon_guard.finish_and_await_visible().await;
    Ok(ws)
}

/// Flush all deferred Stage-A ELR writes on `sess` with ONE strict `fdatasync` barrier (`RPO=0`),
/// then batch-release all pinned `Oracle` horizons so external readers observe the committed writes.
pub async fn flush_deferred_elr(shared: &Shared, sess: &mut SqlSession) -> SqlResult<()> {
    let Some(batch) = sess.pending_elr.take() else {
        return Ok(());
    };
    #[cfg(feature = "backend-orkv")]
    let wait_res: Result<(), String> = if let Some(sw) = batch.max_staged {
        crate::sql::tx::group_commit_elr::wait_elr_durable(Arc::clone(&shared.store), sw)
            .await
            .map(|_| ())
    } else {
        Ok(())
    };
    #[cfg(not(feature = "backend-orkv"))]
    let wait_res: Result<(), String> = Ok(());

    if !batch.horizons.is_empty() {
        shared.sql_ts.finish_commit_batch_raw(&batch.horizons);
    }
    wait_res.map_err(SqlError::from)?;
    if batch.max_end_ts > 0 {
        shared.sql_ts.await_visible(batch.max_end_ts).await;
    }
    Ok(())
}

/// Synchronous cleanup for RAII guards (`Drop` / session rollback): releases any pinned `Oracle`
/// horizons so a cancelled or disconnected pipeline can never stall `Oracle::now()`.
pub fn abort_deferred_horizons(oracle: &Oracle, sess: &mut SqlSession) {
    sess.defer_elr_sync = false;
    if let Some(batch) = sess.pending_elr.take() {
        if !batch.horizons.is_empty() {
            oracle.finish_commit_batch_raw(&batch.horizons);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::conf::Config;
    use crate::sql::exec::{self, ExecOutcome, SqlSession};
    use crate::sql::hrana::baton::create_runtime;
    use crate::sql::hrana::exec::{run_pipeline_in_db, PipelineOutcome};
    use crate::sql::hrana::proto::{PipelineReq, StmtReq, StreamReq, StreamResult};
    use crate::sql::parse::parse_statement;
    use crate::sql::pg::exec::{dispatch_msg_slice, new_conn_state};
    use crate::state::Shared;
    use crate::storage_port::keyspace::KeyspaceLayout;

    fn open_shared_at(path: &Path) -> Arc<Shared> {
        let conf = Config {
            bind: "127.0.0.1:0".into(),
            store_path: path.to_string_lossy().into_owned(),
            keyspace_layout: KeyspaceLayout::OrderedNative,
            ..Default::default()
        };
        let st = Arc::new(crate::store::open(&path.join("store").to_string_lossy()).unwrap());
        let mut raft = crate::state::stub_raft(&conf);
        raft.local_sink = Some(Arc::clone(&st));
        let sh = Arc::new(Shared {
            mode: crate::state::Mode::Normal,
            store: st,
            topology: Arc::new(std::sync::RwLock::new(crate::topology::empty())),
            raft: Arc::new(std::sync::RwLock::new(raft)),
            monitor: Arc::new(crate::monitor::new_collector()),
            latch: crate::ds::latch::Latch::new(),
            wait_hub: crate::ds::wait::WaitHub::new(),
            lite: Arc::new(crate::lite::new_runtime()),
            sql_ts: Arc::new(crate::sql::tx::Oracle::new()),
            migrating: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            importing: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            conf,
        });
        crate::state::hydrate_local_catalog(&sh);
        sh
    }

    #[tokio::test]
    async fn hrana_100_dml_pipeline_isolation_chain_and_cold_rpo0() {
        let dir = tempfile::tempdir().unwrap();
        let sh = open_shared_at(dir.path());
        let mut sess = SqlSession::default();
        let ddl = parse_statement("CREATE TABLE pelr_h (id INT PRIMARY KEY, v INT NOT NULL)").unwrap();
        exec::execute(&sh, &mut sess, ddl).await.unwrap();

        let rt = create_runtime(16, Duration::from_secs(30));
        let mut reqs = Vec::with_capacity(104);
        for i in 1..=50i64 {
            reqs.push(StreamReq::Execute {
                stmt: StmtReq { sql: Some(format!("INSERT INTO pelr_h VALUES ({i}, {i})")), ..Default::default() },
            });
        }
        reqs.push(StreamReq::Execute {
            stmt: StmtReq { sql: Some("INSERT INTO pelr_h VALUES (1, 999)".into()), ..Default::default() },
        });
        reqs.push(StreamReq::Execute {
            stmt: StmtReq { sql: Some("UPDATE pelr_h SET v = v + 1000 WHERE id = 10".into()), ..Default::default() },
        });
        reqs.push(StreamReq::Execute {
            stmt: StmtReq { sql: Some("DELETE FROM pelr_h WHERE id = 50".into()), ..Default::default() },
        });
        for i in 51..=100i64 {
            reqs.push(StreamReq::Execute {
                stmt: StmtReq { sql: Some(format!("INSERT INTO pelr_h VALUES ({i}, {i})")), ..Default::default() },
            });
        }
        reqs.push(StreamReq::Close);

        let PipelineOutcome::Ok(resp) =
            run_pipeline_in_db(&sh, &rt, PipelineReq { baton: None, requests: reqs }, "127.0.0.1", None).await
        else {
            panic!("expected Ok pipeline outcome");
        };
        assert_eq!(resp.results.len(), 104);
        assert!(matches!(resp.results[50], StreamResult::Error { .. }));
        assert!(matches!(resp.results[51], StreamResult::Ok { .. }));
        assert!(matches!(resp.results[52], StreamResult::Ok { .. }));
        assert!(matches!(resp.results[103], StreamResult::Ok { .. }));

        drop(sh);
        let sh2 = open_shared_at(dir.path());
        let mut s2 = SqlSession::default();
        let q1 = parse_statement("SELECT COUNT(*), SUM(v) FROM pelr_h").unwrap();
        let ExecOutcome::Rows { rows, .. } = exec::execute(&sh2, &mut s2, q1).await.unwrap() else {
            panic!("expected rows");
        };
        assert_eq!(format!("{:?}", rows[0]), "[Int(99), Int(6000)]");
    }

    #[tokio::test]
    async fn pgwire_extended_100_dml_pipeline_flushes_before_ready_for_query() {
        let dir = tempfile::tempdir().unwrap();
        let sh = open_shared_at(dir.path());
        let mut sess = SqlSession::default();
        let ddl = parse_statement("CREATE TABLE pelr_pg (id INT PRIMARY KEY, v INT NOT NULL)").unwrap();
        exec::execute(&sh, &mut sess, ddl).await.unwrap();

        let mut st = new_conn_state("postgres", "127.0.0.1", 1);
        let mut sink = Vec::new();
        let mut parse = b"p1\0INSERT INTO pelr_pg VALUES ($1, $2)\0".to_vec();
        parse.extend_from_slice(&0i16.to_be_bytes());
        assert!(dispatch_msg_slice(&sh, &mut st, b'P', &parse, &mut sink).await.unwrap());
        for i in 1..=100i64 {
            let (is, vs) = (i.to_string(), (i * 10).to_string());
            let mut b = vec![0u8];
            b.extend_from_slice(b"p1\0");
            b.extend_from_slice(&0i16.to_be_bytes());
            b.extend_from_slice(&2i16.to_be_bytes());
            b.extend_from_slice(&(is.len() as i32).to_be_bytes());
            b.extend_from_slice(is.as_bytes());
            b.extend_from_slice(&(vs.len() as i32).to_be_bytes());
            b.extend_from_slice(vs.as_bytes());
            b.extend_from_slice(&0i16.to_be_bytes());
            assert!(dispatch_msg_slice(&sh, &mut st, b'B', &b, &mut sink).await.unwrap());
            assert!(dispatch_msg_slice(&sh, &mut st, b'E', &[0, 0, 0, 0, 0], &mut sink).await.unwrap());
        }
        assert!(st.sql_sess.pending_elr.is_some());
        assert!(dispatch_msg_slice(&sh, &mut st, b'S', &[], &mut sink).await.unwrap());
        assert!(st.sql_sess.pending_elr.is_none());
        assert!(sink.contains(&b'Z'));

        drop(sh);
        let sh2 = open_shared_at(dir.path());
        let mut s2 = SqlSession::default();
        let q = parse_statement("SELECT COUNT(*), SUM(v) FROM pelr_pg").unwrap();
        let ExecOutcome::Rows { rows, .. } = exec::execute(&sh2, &mut s2, q).await.unwrap() else {
            panic!("expected rows");
        };
        assert_eq!(format!("{:?}", rows[0]), "[Int(100), Int(50500)]");
    }
}
