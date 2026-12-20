//! Pure-Rust Hrana HTTP v2/v3 pipeline coordinator supporting TCP Cluster URLs
//! (primary redirect, replica read routing, retryable conflict backoff) and
//! Unix Domain Socket local daemon connections.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{json, Value as Json};

use crate::endpoint::ReadPreference;
use crate::hrana_wire::{
    hrana_error_to_rdb, hrana_json_to_rdb_val, post_over_tcp, post_over_unix, rdb_val_to_hrana_json,
};
use crate::types::{RdbError, RdbRows, RdbValue};

const MAX_RETRIES: usize = 3;

/// Shared remote transport backing `UnixSocket` and `Cluster` connections.
pub struct HranaTransport {
    pub kind: TransportKind,
    pub token: String,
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

/// Execute one statement via Hrana HTTP v2/v3 over TCP or UnixSocket.
pub async fn hrana_execute(
    transport: &HranaTransport,
    baton: Option<&str>,
    keep_open: bool,
    sql: &str,
    params: &[RdbValue],
) -> Result<HranaExecOut, RdbError> {
    let args: Vec<Json> = params.iter().map(rdb_val_to_hrana_json).collect();
    let mut requests = vec![json!({
        "type": "execute",
        "stmt": { "sql": sql, "args": args }
    })];
    if !keep_open {
        requests.push(json!({ "type": "close" }));
    }
    let body = json!({ "baton": baton, "requests": requests });
    let prefer_read = baton.is_none() && !keep_open && is_read_only_sql(sql);
    let can_retry = baton.is_none() && !keep_open;
    let resp = send_pipeline_with_retry(transport, &body, prefer_read, can_retry).await?;
    let next_baton = resp["baton"].as_str().map(str::to_string);
    let first = &resp["results"][0];
    if first["type"] == "error" {
        return Err(hrana_error_to_rdb(&first["error"]));
    }
    let result = &first["response"]["result"];
    let cols: Vec<String> = result["cols"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| c["name"].as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut rows = Vec::new();
    if let Some(arr) = result["rows"].as_array() {
        for r in arr {
            let mut row = Vec::new();
            if let Some(cells) = r.as_array() {
                for cell in cells {
                    row.push(hrana_json_to_rdb_val(cell)?);
                }
            }
            rows.push(row);
        }
    }
    Ok(HranaExecOut {
        rows: RdbRows {
            columns: cols,
            rows,
            cursor: 0,
        },
        affected: result["affected_row_count"].as_u64().unwrap_or(0),
        last_insert_rowid: result["last_insert_rowid"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok()),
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
    let mut requests = vec![json!({ "type": "sequence", "sql": sql })];
    if !keep_open {
        requests.push(json!({ "type": "close" }));
    }
    let body = json!({ "baton": baton, "requests": requests });
    let resp =
        send_pipeline_with_retry(transport, &body, false, baton.is_none() && !keep_open).await?;
    if resp["results"][0]["type"] == "error" {
        return Err(hrana_error_to_rdb(&resp["results"][0]["error"]));
    }
    Ok(resp["baton"].as_str().map(str::to_string))
}

/// Best-effort close of an abandoned remote baton (rolls back server txn).
pub async fn hrana_close_baton(transport: &HranaTransport, baton: &str) {
    let body = json!({ "baton": baton, "requests": [{ "type": "close" }] });
    let _ = send_pipeline_with_retry(transport, &body, false, false).await;
}

async fn send_pipeline_with_retry(
    transport: &HranaTransport,
    body: &Json,
    prefer_read: bool,
    can_retry: bool,
) -> Result<Json, RdbError> {
    let bytes = serde_json::to_vec(body).map_err(|e| RdbError::Protocol(e.to_string()))?;
    let attempts = if can_retry { MAX_RETRIES } else { 1 };
    let mut last_err = RdbError::Io("no endpoint configured".into());

    for attempt in 0..attempts {
        match &transport.kind {
            TransportKind::Unix { path } => {
                match post_over_unix(path, &transport.token, &bytes).await {
                    Ok(v) if should_retry_resp(&v) && attempt + 1 < attempts => {
                        last_err = hrana_error_to_rdb(&v["results"][0]["error"]);
                    }
                    Ok(v) => return Ok(v),
                    Err(e) if is_retryable_err(&e) && attempt + 1 < attempts => last_err = e,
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
                if candidates.is_empty() {
                    return Err(RdbError::InvalidArgument(
                        "cluster endpoint has no matching URLs".into(),
                    ));
                }
                for (idx, url) in candidates {
                    match post_over_tcp(&url, &transport.token, &bytes).await {
                        Ok(v) => {
                            if is_not_leader_resp(&v) {
                                rotate_primary(primary_idx, idx, urls.len());
                                last_err = hrana_error_to_rdb(&v["results"][0]["error"]);
                                continue;
                            }
                            if should_retry_resp(&v) && attempt + 1 < attempts {
                                last_err = hrana_error_to_rdb(&v["results"][0]["error"]);
                                break;
                            }
                            return Ok(v);
                        }
                        Err(e) => {
                            if !prefer_read {
                                rotate_primary(primary_idx, idx, urls.len());
                            }
                            last_err = e;
                        }
                    }
                }
            }
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(25 << attempt)).await;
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

fn is_not_leader_resp(v: &Json) -> bool {
    v["results"][0]["type"] == "error"
        && v["results"][0]["error"]["message"]
            .as_str()
            .is_some_and(|m| m.to_ascii_lowercase().contains("leader"))
}

fn should_retry_resp(v: &Json) -> bool {
    v["results"][0]["type"] == "error"
        && v["results"][0]["error"]["code"]
            .as_str()
            .is_some_and(|c| c == "SQLITE_BUSY")
}

fn is_retryable_err(e: &RdbError) -> bool {
    matches!(
        e,
        RdbError::Io(_) | RdbError::Busy(_) | RdbError::BusySnapshot(_)
    )
}
