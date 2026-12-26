//! Pure-Rust Hrana HTTP v2/v3 pipeline coordinator (`10-4` T13/T14/T16):
//! strongly-typed zero-`Value` codec over pooled HTTP/1.1 Keep-Alive sockets,
//! single-RTT multi-statement `hrana_execute_pipeline`, primary redirect,
//! replica read routing, and retryable conflict backoff.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rdb::sql::hrana::proto::{
    PipelineReq, PipelineResp, StmtReq, StmtResult, StreamReq, StreamResp, StreamResult,
};

use crate::endpoint::ReadPreference;
use crate::hrana_wire::{
    hrana_val_to_rdb, hrana_wire_error_to_rdb, post_drop_db_over_tcp, post_drop_db_over_unix,
    post_pipeline_bin_over_unix_db, post_pipeline_over_tcp_db, rdb_val_to_hrana,
};
use crate::types::{RdbError, RdbRows, RdbValue};

const MAX_RETRIES: usize = 5;

/// Shared remote transport backing `UnixSocket` and `Cluster` connections.
pub struct HranaTransport {
    pub kind: TransportKind,
    pub token: String,
    pub database: Option<String>,
}

pub enum TransportKind {
    Unix {
        path: PathBuf,
    },
    Cluster {
        urls: Vec<String>,
        primary_idx: AtomicUsize,
        replica_rr: AtomicUsize,
        read_preference: ReadPreference,
    },
}

/// Decoded single-statement outcome from Hrana `/v2/pipeline`.
pub struct HranaExecOut {
    pub rows: RdbRows,
    pub affected: u64,
    pub last_insert_rowid: Option<i64>,
    pub baton: Option<String>,
}

/// Per-statement outcome returned by [`crate::RdbConnection::execute_pipeline`].
pub struct PipelineStmtResult {
    pub rows: RdbRows,
    pub affected: u64,
    pub last_insert_rowid: Option<i64>,
}

/// Decoded multi-statement pipeline outcome from a single Hrana `/v2/pipeline` RTT.
pub struct HranaPipelineOut {
    pub results: Vec<PipelineStmtResult>,
    pub baton: Option<String>,
}

fn stmt_result_into_pipeline(res: StmtResult) -> PipelineStmtResult {
    let cols: Vec<String> = res
        .cols
        .into_iter()
        .map(|c| c.name.unwrap_or_default())
        .collect();
    let rows: Vec<Vec<RdbValue>> = res
        .rows
        .into_iter()
        .map(|r| r.into_iter().map(hrana_val_to_rdb).collect())
        .collect();
    PipelineStmtResult {
        rows: RdbRows {
            columns: cols,
            rows,
            cursor: 0,
        },
        affected: res.affected_row_count,
        last_insert_rowid: res
            .last_insert_rowid
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok()),
    }
}

/// Execute one statement via Hrana HTTP v2/v3 over pooled TCP/TLS or UnixSocket.
pub async fn hrana_execute(
    transport: &HranaTransport,
    baton: Option<&str>,
    keep_open: bool,
    sql: &str,
    params: &[RdbValue],
) -> Result<HranaExecOut, RdbError> {
    let mut requests = Vec::with_capacity(if keep_open { 1 } else { 2 });
    requests.push(StreamReq::Execute {
        stmt: StmtReq {
            sql: Some(sql.to_string()),
            args: params.iter().map(rdb_val_to_hrana).collect(),
            ..Default::default()
        },
    });
    if !keep_open {
        requests.push(StreamReq::Close);
    }
    let req = PipelineReq {
        baton: baton.map(str::to_string),
        requests,
    };
    let prefer_read = baton.is_none() && !keep_open && is_read_only_sql(sql);
    let can_retry = baton.is_none();
    let resp = send_pipeline_with_retry(transport, &req, prefer_read, can_retry).await?;
    let next_baton = resp.baton;
    let first = resp
        .results
        .into_iter()
        .next()
        .ok_or_else(|| RdbError::Protocol("empty Hrana pipeline response".into()))?;
    match first {
        StreamResult::Error { error } => Err(hrana_wire_error_to_rdb(&error)),
        StreamResult::Ok {
            response: StreamResp::Execute { result },
        } => {
            let item = stmt_result_into_pipeline(result);
            Ok(HranaExecOut {
                rows: item.rows,
                affected: item.affected,
                last_insert_rowid: item.last_insert_rowid,
                baton: next_baton,
            })
        }
        StreamResult::Ok { .. } => Err(RdbError::Protocol(
            "unexpected Hrana response variant for execute".into(),
        )),
    }
}

/// Execute multiple parameterized statements in ONE Hrana `/v2/pipeline` RTT (`10-4` T14).
pub async fn hrana_execute_pipeline(
    transport: &HranaTransport,
    baton: Option<&str>,
    keep_open: bool,
    stmts: &[(&str, Vec<RdbValue>)],
) -> Result<HranaPipelineOut, RdbError> {
    if stmts.is_empty() {
        return Ok(HranaPipelineOut {
            results: Vec::new(),
            baton: baton.map(str::to_string),
        });
    }
    let mut requests = Vec::with_capacity(stmts.len() + usize::from(!keep_open));
    let mut all_readonly = true;
    for (sql, params) in stmts {
        if !is_read_only_sql(sql) {
            all_readonly = false;
        }
        requests.push(StreamReq::Execute {
            stmt: StmtReq {
                sql: Some((*sql).to_string()),
                args: params.iter().map(rdb_val_to_hrana).collect(),
                ..Default::default()
            },
        });
    }
    if !keep_open {
        requests.push(StreamReq::Close);
    }
    let req = PipelineReq {
        baton: baton.map(str::to_string),
        requests,
    };
    let prefer_read = baton.is_none() && !keep_open && all_readonly;
    let can_retry = baton.is_none();
    let resp = send_pipeline_with_retry(transport, &req, prefer_read, can_retry).await?;
    let next_baton = resp.baton;
    let mut out = Vec::with_capacity(stmts.len());
    for item in resp.results.into_iter().take(stmts.len()) {
        match item {
            StreamResult::Error { error } => return Err(hrana_wire_error_to_rdb(&error)),
            StreamResult::Ok {
                response: StreamResp::Execute { result },
            } => out.push(stmt_result_into_pipeline(result)),
            StreamResult::Ok { .. } => {
                return Err(RdbError::Protocol(
                    "unexpected Hrana response variant in pipeline".into(),
                ));
            }
        }
    }
    if out.len() != stmts.len() {
        return Err(RdbError::Protocol(format!(
            "Hrana pipeline returned {} results for {} statements",
            out.len(),
            stmts.len()
        )));
    }
    Ok(HranaPipelineOut {
        results: out,
        baton: next_baton,
    })
}

/// Execute a semicolon-separated SQL script via Hrana `sequence`.
pub async fn hrana_sequence(
    transport: &HranaTransport,
    baton: Option<&str>,
    keep_open: bool,
    sql: &str,
) -> Result<Option<String>, RdbError> {
    let mut requests = Vec::with_capacity(if keep_open { 1 } else { 2 });
    requests.push(StreamReq::Sequence {
        sql: Some(sql.to_string()),
        sql_id: None,
    });
    if !keep_open {
        requests.push(StreamReq::Close);
    }
    let req = PipelineReq {
        baton: baton.map(str::to_string),
        requests,
    };
    let resp =
        send_pipeline_with_retry(transport, &req, false, baton.is_none() && !keep_open).await?;
    if let Some(StreamResult::Error { error }) = resp.results.first() {
        return Err(hrana_wire_error_to_rdb(error));
    }
    Ok(resp.baton)
}

/// Best-effort close of an abandoned remote baton (rolls back server txn).
pub async fn hrana_close_baton(transport: &HranaTransport, baton: &str) {
    let req = PipelineReq {
        baton: Some(baton.to_string()),
        requests: vec![StreamReq::Close],
    };
    let _ = send_pipeline_with_retry(transport, &req, false, false).await;
}

async fn send_pipeline_with_retry(
    transport: &HranaTransport,
    req: &PipelineReq,
    prefer_read: bool,
    can_retry: bool,
) -> Result<PipelineResp, RdbError> {
    let is_unix = matches!(&transport.kind, TransportKind::Unix { .. });
    let bytes = if is_unix {
        crate::hrana_bin_codec::encode_uds_pipeline_req(req)
    } else {
        serde_json::to_vec(req).map_err(|e| RdbError::Protocol(e.to_string()))?
    };
    let attempts = if can_retry { MAX_RETRIES } else { 1 };
    let mut last_err = RdbError::Io("no endpoint configured".into());

    for attempt in 0..attempts {
        match &transport.kind {
            TransportKind::Unix { path } => {
                match post_pipeline_bin_over_unix_db(
                    path,
                    &transport.token,
                    transport.database.as_deref(),
                    &bytes,
                )
                .await
                {
                    Ok(v) if can_retry && should_retry_resp(&v) => {
                        last_err = RdbError::Busy("SQLITE_BUSY".into());
                    }
                    Ok(v) => return Ok(v),
                    Err(e) if can_retry && is_retryable_err(&e) => last_err = e,
                    Err(e) => return Err(e),
                }
            }
            TransportKind::Cluster {
                urls,
                primary_idx,
                replica_rr,
                read_preference,
            } => {
                let candidates =
                    pick_cluster_urls(urls, primary_idx, replica_rr, *read_preference, prefer_read);
                for (idx, url) in candidates {
                    match post_pipeline_over_tcp_db(
                        &url,
                        &transport.token,
                        transport.database.as_deref(),
                        &bytes,
                    )
                    .await
                    {
                        Ok(v) if is_not_leader_resp(&v) => {
                            rotate_primary(primary_idx, idx, urls.len());
                            last_err = RdbError::Io("not leader; rotating primary".into());
                            continue;
                        }
                        Ok(v) if can_retry && should_retry_resp(&v) => {
                            last_err = RdbError::Busy("SQLITE_BUSY".into());
                            break;
                        }
                        Ok(v) => {
                            if !prefer_read {
                                primary_idx.store(idx, Ordering::Relaxed);
                            }
                            return Ok(v);
                        }
                        Err(e) if is_retryable_err(&e) => {
                            if !prefer_read {
                                rotate_primary(primary_idx, idx, urls.len());
                            }
                            last_err = e;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(25 * (attempt as u64 + 1))).await;
        }
    }
    Err(last_err)
}

/// Ordered candidate `(index, url)` list respecting [`ReadPreference`].
pub fn pick_cluster_urls(
    urls: &[String],
    primary_idx: &AtomicUsize,
    replica_rr: &AtomicUsize,
    pref: ReadPreference,
    prefer_read: bool,
) -> Vec<(usize, String)> {
    if urls.is_empty() {
        return Vec::new();
    }
    let p = primary_idx.load(Ordering::Relaxed) % urls.len();
    if prefer_read && urls.len() > 1 {
        let mut replicas: Vec<(usize, String)> = (0..urls.len())
            .filter(|&i| i != p)
            .map(|i| (i, urls[i].clone()))
            .collect();
        let shift = replica_rr.fetch_add(1, Ordering::Relaxed) % replicas.len();
        replicas.rotate_left(shift);
        match pref {
            ReadPreference::ReplicaOnly => return replicas,
            ReadPreference::PreferReplica => {
                replicas.push((p, urls[p].clone()));
                return replicas;
            }
            ReadPreference::Primary => {}
        }
    }
    (0..urls.len())
        .map(|off| {
            let idx = (p + off) % urls.len();
            (idx, urls[idx].clone())
        })
        .collect()
}

fn rotate_primary(primary_idx: &AtomicUsize, failed_idx: usize, len: usize) {
    if len > 1 {
        let _ = primary_idx.compare_exchange(
            failed_idx,
            (failed_idx + 1) % len,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
}

fn is_read_only_sql(sql: &str) -> bool {
    let first = sql.split_whitespace().next().unwrap_or("");
    first.eq_ignore_ascii_case("SELECT")
        || first.eq_ignore_ascii_case("EXPLAIN")
        || first.eq_ignore_ascii_case("SHOW")
        || first.eq_ignore_ascii_case("WITH")
}

fn is_not_leader_resp(resp: &PipelineResp) -> bool {
    resp.results.iter().any(|r| {
        matches!(
            r,
            StreamResult::Error { error } if error.message.to_ascii_lowercase().contains("leader")
        )
    })
}

fn should_retry_resp(resp: &PipelineResp) -> bool {
    resp.results
        .iter()
        .any(|r| matches!(r, StreamResult::Error { error } if error.code == "SQLITE_BUSY"))
}

fn is_retryable_err(e: &RdbError) -> bool {
    matches!(
        e,
        RdbError::Io(_) | RdbError::Busy(_) | RdbError::BusySnapshot(_)
    )
}

/// Drop the isolated logical database namespace bound to `transport` (`11-4`).
pub async fn hrana_drop_database(transport: &HranaTransport) -> Result<(), RdbError> {
    let Some(db) = transport.database.as_deref().filter(|d| !d.is_empty()) else {
        return Err(RdbError::InvalidArgument(
            "transport has no non-default database namespace".into(),
        ));
    };
    match &transport.kind {
        TransportKind::Unix { path } => {
            let _ = post_drop_db_over_unix(path, &transport.token, db).await?;
            Ok(())
        }
        TransportKind::Cluster { urls, .. } => {
            let url = urls
                .first()
                .ok_or_else(|| RdbError::Io("no cluster URL configured".into()))?;
            let _ = post_drop_db_over_tcp(url, &transport.token, db).await?;
            Ok(())
        }
    }
}

/// Execute one statement directly on a synchronous `RDBP` UDS connection (zero Tokio, `17-5`).
#[cfg(unix)]
pub fn hrana_execute_sync_uds(
    conn: &mut crate::hrana_bin_codec::SyncUdsRdbpConn,
    baton: Option<&str>,
    keep_open: bool,
    sql: &str,
    params: &[RdbValue],
) -> Result<HranaExecOut, RdbError> {
    let mut requests = Vec::with_capacity(if keep_open { 1 } else { 2 });
    requests.push(StreamReq::Execute {
        stmt: StmtReq {
            sql: Some(sql.to_string()),
            args: params.iter().map(rdb_val_to_hrana).collect(),
            ..Default::default()
        },
    });
    if !keep_open {
        requests.push(StreamReq::Close);
    }
    let req = PipelineReq {
        baton: baton.map(str::to_string),
        requests,
    };
    let resp = conn.send_pipeline(&req)?;
    let next_baton = resp.baton;
    let first = resp
        .results
        .into_iter()
        .next()
        .ok_or_else(|| RdbError::Protocol("empty Hrana pipeline response".into()))?;
    match first {
        StreamResult::Ok {
            response: StreamResp::Execute { result },
        } => {
            let parsed = stmt_result_into_pipeline(result);
            Ok(HranaExecOut {
                rows: parsed.rows,
                affected: parsed.affected,
                last_insert_rowid: parsed.last_insert_rowid,
                baton: next_baton,
            })
        }
        StreamResult::Error { error } => Err(hrana_wire_error_to_rdb(&error)),
        other => Err(RdbError::Protocol(format!(
            "unexpected Hrana stream response: {other:?}"
        ))),
    }
}

/// Execute a multi-statement pipeline directly on a synchronous `RDBP` UDS connection (`17-5`).
#[cfg(unix)]
pub fn hrana_execute_pipeline_sync_uds(
    conn: &mut crate::hrana_bin_codec::SyncUdsRdbpConn,
    baton: Option<&str>,
    keep_open: bool,
    stmts: &[(&str, Vec<RdbValue>)],
) -> Result<HranaPipelineOut, RdbError> {
    if stmts.is_empty() {
        return Ok(HranaPipelineOut {
            results: Vec::new(),
            baton: baton.map(str::to_string),
        });
    }
    let mut requests = Vec::with_capacity(stmts.len() + usize::from(!keep_open));
    for (sql, params) in stmts {
        requests.push(StreamReq::Execute {
            stmt: StmtReq {
                sql: Some((*sql).to_string()),
                args: params.iter().map(rdb_val_to_hrana).collect(),
                ..Default::default()
            },
        });
    }
    if !keep_open {
        requests.push(StreamReq::Close);
    }
    let req = PipelineReq {
        baton: baton.map(str::to_string),
        requests,
    };
    let resp = conn.send_pipeline(&req)?;
    let next_baton = resp.baton;
    let mut out = Vec::with_capacity(stmts.len());
    for item in resp.results.into_iter().take(stmts.len()) {
        match item {
            StreamResult::Ok {
                response: StreamResp::Execute { result },
            } => out.push(stmt_result_into_pipeline(result)),
            StreamResult::Error { error } => return Err(hrana_wire_error_to_rdb(&error)),
            other => {
                return Err(RdbError::Protocol(format!(
                    "unexpected Hrana pipeline response: {other:?}"
                )));
            }
        }
    }
    if out.len() != stmts.len() {
        return Err(RdbError::Protocol(format!(
            "Hrana pipeline returned {} results for {} statements",
            out.len(),
            stmts.len()
        )));
    }
    Ok(HranaPipelineOut {
        results: out,
        baton: next_baton,
    })
}
