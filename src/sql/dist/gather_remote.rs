//! Remote RPC band/columnar/region scans split from `sql::dist::gather` (`26-4`).

use super::*;

/// One remote owner's band scan: resolve its sql_rpc port through the
/// raft-replicated `sql_nodes` registry, exchange one request. The
/// Err side carries the REASON; the caller renders the node error.
pub(super) async fn scan_remote(
    shared: &Shared,
    schema: &TableSchema,
    band: &Band,
    read_ts: u64,
    projected_cols: Option<Vec<usize>>,
    push_filter: Option<PushFilter>,
) -> (String, Result<Vec<(Vec<u8>, Vec<u8>)>, String>) {
    let owner = band.owner.clone();
    let req = Req::ScanBand {
        table_id: schema.id,
        slot_lo: band.lo,
        slot_hi: band.hi,
        read_ts,
        projected_cols,
        push_filter,
    };
    let res = match sql_rpc_of(shared, &owner) {
        None => Err("no sql_rpc registration".to_string()),
        Some(addr) => request_band(&addr, &shared.conf.raft_token, &req).await,
    };
    (owner, res)
}

/// One ScanBand exchange with a single immediate retry on transport
/// errors (connection blips); participant-side scan failures are
/// deterministic and never retried.
async fn request_band(
    sql_rpc: &str,
    token: &str,
    req: &Req,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
    match client::request_authed(sql_rpc, token, req).await {
        Ok(Resp::BandRows { rows, error }) if error.is_empty() => Ok(rows),
        Ok(Resp::BandRows { error, .. }) => Err(format!("scan failed: {error}")),
        Ok(other) => Err(format!("unexpected reply {other:?}")),
        Err(e) => match client::request_authed(sql_rpc, token, req).await {
            Ok(Resp::BandRows { rows, error }) if error.is_empty() => Ok(rows),
            Ok(Resp::BandRows { error, .. }) => Err(format!("{e}; retry scan failed: {error}")),
            second => Err(format!("{e}; retry {second:?}")),
        },
    }
}

/// One remote member's columnar scan: resolve its sql_rpc port through
/// the raft-replicated `sql_nodes` registry, exchange one
/// `ScanColumnar`. The Err side carries the REASON; the caller renders
/// the node error.
pub(super) async fn scan_columnar_remote(
    shared: &Shared,
    schema: &TableSchema,
    owner: String,
    read_ts: u64,
) -> (String, Result<Vec<Vec<Value>>, String>) {
    let req = Req::ScanColumnar {
        table_id: schema.id,
        read_ts,
    };
    let res = match sql_rpc_of(shared, &owner) {
        None => Err("no sql_rpc registration".to_string()),
        Some(addr) => request_columnar(&addr, &shared.conf.raft_token, &req).await,
    };
    (owner, res)
}

/// One ScanColumnar exchange with a single immediate retry on transport
/// errors (connection blips); participant-side scan failures are
/// deterministic and never retried.
async fn request_columnar(
    sql_rpc: &str,
    token: &str,
    req: &Req,
) -> Result<Vec<Vec<Value>>, String> {
    match client::request_authed(sql_rpc, token, req).await {
        Ok(Resp::ColumnarRows { rows, error }) if error.is_empty() => Ok(rows),
        Ok(Resp::ColumnarRows { error, .. }) => Err(format!("scan failed: {error}")),
        Ok(other) => Err(format!("unexpected reply {other:?}")),
        Err(e) => match client::request_authed(sql_rpc, token, req).await {
            Ok(Resp::ColumnarRows { rows, error }) if error.is_empty() => Ok(rows),
            Ok(Resp::ColumnarRows { error, .. }) => Err(format!("{e}; retry scan failed: {error}")),
            second => Err(format!("{e}; retry {second:?}")),
        },
    }
}

/// Participant-side ORkv Region scan: returns visible `(pk, raw)` pairs owned
/// by `region_ids` (matching `plan.rs`'s deterministic `!ts`-stripped routing key).
#[cfg(test)]
pub(crate) fn scan_local_regions(
    shared: &Shared,
    table_id: u32,
    read_ts: u64,
    region_ids: &[u64],
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    scan_local_regions_pushed(shared, table_id, read_ts, region_ids, None, None)
}

pub(crate) fn scan_local_regions_pushed(
    shared: &Shared,
    table_id: u32,
    read_ts: u64,
    region_ids: &[u64],
    projected_cols: Option<&[usize]>,
    push_filter: Option<&PushFilter>,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let schema = catalog::lookup_by_id_arc(shared, table_id)
        .ok_or_else(|| SqlError::new(ErrorCode::Unknown, format!("table id {table_id} unknown")))?;
    let all = scan::visible_versions_between(&shared.store, &schema, read_ts, 0, 16383)?;
    #[cfg(feature = "backend-orkv")]
    let scoped = if let Some(cluster) = crate::state::lookup_orkv_cluster(&shared.store) {
        let mut out = Vec::with_capacity(all.len());
        for (pk, raw) in all {
            let full = row::version_key(&schema, row::row_slot(&schema, &pk), &pk, 0);
            let route_key = &full[..full.len().saturating_sub(8)];
            if let Some(meta) = orkv_cluster::router_route_key(&cluster.router, route_key) {
                if region_ids.contains(&meta.region_id) {
                    out.push((pk, raw));
                }
            }
        }
        out
    } else {
        let _ = region_ids;
        all
    };
    #[cfg(not(feature = "backend-orkv"))]
    let scoped = {
        let _ = region_ids;
        all
    };
    pushdown::apply_pushdown(&schema, scoped, projected_cols, push_filter)
}

pub(super) async fn gather_native_regions(
    shared: &Shared,
    r: &Routing,
    schema: &TableSchema,
    read_ts: u64,
    projected_cols: Option<&[usize]>,
    push_filter: Option<&PushFilter>,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut merged: BTreeMap<Vec<u8>, Vec<Value>> = BTreeMap::new();
    let mut remote = Vec::new();
    for (owner, region_ids) in native_owner_regions(r) {
        if owner == shared.conf.bind {
            for (pk, raw) in scan_local_regions_pushed(
                shared,
                schema.id,
                read_ts,
                &region_ids,
                projected_cols,
                push_filter,
            )? {
                merged.insert(pk, decode_band_row(schema, &raw)?);
            }
        } else {
            remote.push(scan_region_remote(
                shared,
                schema.id,
                owner,
                region_ids,
                read_ts,
                projected_cols.map(|c| c.to_vec()),
                push_filter.cloned(),
            ));
        }
    }
    for (owner, res) in pushdown::run_bounded_fanout(remote, DIST_FANOUT_MAX_CONCURRENCY).await {
        match res {
            Ok(rows) => {
                for (pk, raw) in rows {
                    merged.insert(pk, decode_band_row(schema, &raw)?);
                }
            }
            Err(why) => {
                return Err(SqlError::new(
                    ErrorCode::NodeUnreachable,
                    format!("cluster node {owner} unreachable: {why}"),
                ));
            }
        }
    }
    Ok(merged.into_values().collect())
}

async fn scan_region_remote(
    shared: &Shared,
    table_id: u32,
    owner: String,
    region_ids: Vec<u64>,
    read_ts: u64,
    projected_cols: Option<Vec<usize>>,
    push_filter: Option<PushFilter>,
) -> (String, Result<Vec<(Vec<u8>, Vec<u8>)>, String>) {
    let req = Req::ScanRegion {
        table_id,
        region_ids,
        read_ts,
        projected_cols,
        push_filter,
    };
    let res = match sql_rpc_of(shared, &owner) {
        None => Err("no sql_rpc registration".to_string()),
        Some(addr) => request_band(&addr, &shared.conf.raft_token, &req).await,
    };
    (owner, res)
}

/// Decode one gathered version payload. Participants only send live
/// versions; a foreign header means a protocol bug, fail loudly
/// rather than resurrect or drop rows silently.
pub(super) fn decode_band_row(schema: &TableSchema, raw: &[u8]) -> SqlResult<Vec<Value>> {
    let (header, values) = row::decode_version(schema, raw).map_err(SqlError::from)?;
    if header != HEADER_LIVE {
        return Err(SqlError::new(
            ErrorCode::Unknown,
            format!("gather received a non-live version (header {header:#x})"),
        ));
    }
    Ok(values)
}
