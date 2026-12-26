//! M3 scatter-gather reads: distributed single-table table scans.
//!
//! ## Why
//! A node's store holds only its slot band, so a local scan sees a
//! slice of the table. Reads fan out instead: the coordinator cuts
//! 0..=16383 into per-owner bands ([`super::bands`]), scans ITS band
//! locally through the very same `visible_versions_between` core the
//! single-node path uses, and asks every other owner concurrently for
//! its band via one `ScanBand` RPC. Bands are disjoint and a pk's slot
//! is a pure function of the pk, so each pk arrives from exactly one
//! owner: merging into a pk-keyed map is duplicate-free by
//! construction (aggregates over gathered rows never double-count).
//!
//! ## Semantics
//! - `read_ts` is pinned by the CALLER: the txn's `read_ts` inside an
//!   explicit BEGIN (repeatable read holds through the gather -- the
//!   participants filter `ts <= read_ts` remotely), the oracle's
//!   `now()` otherwise. The row bytes a participant returns are the
//!   raw version payloads its local scan would decode, so gathered
//!   rows are indistinguishable from locally scanned ones.
//! - The txn overlay (`tx::merge_rows`) and the whole downstream
//!   pipeline (filter, aggregates/GROUP BY, order, limit) run on the
//!   coordinator over the MERGED rows -- single code path, single
//!   node behavior when the cluster is not ready.
//! - JOINs materialize each side with this same gather logic (row
//!   tables per band, columnar tables to every member) and then run
//!   the shared nested loop (`scan::join_sources`) on the coordinator
//!   -- a join reading only the local node's slice of a side would be
//!   silent partial data, so joins NEVER fall back to local scans in
//!   a ready cluster. No index usage in cluster mode remains (a
//!   node's secondary indexes only cover its band, so an IndexLookup
//!   could silently miss remote rows -- the planner is bypassed
//!   entirely on the gather path).
//! - Columnar tables fan out to EVERY member instead of slot bands:
//!   segments commit where the txn closed, so any node may hold some
//!   of the table's segments. Each node answers one `ScanColumnar`
//!   with its locally visible rows and the coordinator concatenates
//!   (no dedup: a segment lives on exactly one node).
//!
//! ## Failures
//! A node that cannot be reached (or errors mid-scan) fails the WHOLE
//! query with SQL error 1027 ("cluster node ... unreachable"):
//! partial results would be silently wrong, so none are served. One
//! immediate retry per node covers transient transport blips; HA
//! failover of SQL reads (backup bands, retries against re-formed
//! topologies) is future work. Stale rows a node still holds outside
//! its current band (pre-cluster writes) are NOT gathered -- the
//! bands describe ownership, not physical layout.

use std::collections::BTreeMap;

use super::pushdown::{self, PushFilter, DIST_FANOUT_MAX_CONCURRENCY};

use super::client;
use super::proto::{Req, Resp};
use super::server::sql_rpc_of;
use super::{bands, native_owner_regions, routing, Band, Routing};
use crate::sql::exec::scan::{self, table_side, FromScope, Source};
use crate::sql::parse::ast::{Expr, TableRef};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::row::{self, HEADER_LIVE};
use crate::sql::storage::schema::{TableSchema, Value};
use crate::sql::tx::Txn;
use crate::state::Shared;

/// Scatter-gather applies to this FROM when the cluster is ready with
/// more than one node and the FROM is one plain table; the answer is
/// the per-owner band list (this node's band included). JOIN trees
/// are answered per-side by `materialize` (see `join_gathers` for the
/// EXPLAIN verdict), not by this function.
/// Whether UPDATE/DELETE row matching must fan out: in a ready
/// multi-node cluster the answer is the per-owner band list, because
/// a local scan would see only this node's slice and silently match 0
/// (or a fraction of the) rows living on other slot owners. The table
/// name only documents intent: routing is table-agnostic (every slot
/// maps to exactly one owner). JOIN trees are answered per-side by
/// `materialize`; columnar tables never reach here (they are
/// append-only for writes and reject UPDATE/DELETE).
pub fn gatherable_by_name(shared: &Shared) -> Option<Vec<Band>> {
    let r = routing(shared)?;
    if r.addrs.len() <= 1 {
        return None;
    }
    if r.is_native() {
        return Some(
            r.addrs
                .iter()
                .map(|owner| Band {
                    lo: 0,
                    hi: 0,
                    owner: owner.clone(),
                })
                .collect(),
        );
    }
    Some(bands(&r))
}

/// [`gatherable_by_name`] keyed by a FROM reference (SELECT path).
pub fn gatherable(shared: &Shared, tref: &TableRef) -> Option<Vec<Band>> {
    if !matches!(tref, TableRef::Table { .. }) {
        return None; // join trees gather per-side in `materialize`
    }
    gatherable_by_name(shared)
}

/// EXPLAIN headline of the distributed plan ("Gather(bands=N)", or
/// "Gather(columnar, nodes=N)" when the FROM is a plain columnar
/// table, which fans out to every member instead of slot bands; a
/// JOIN tree whose sides fan out reads "Gather(join)").
pub fn headline(shared: &Shared, tref: &TableRef) -> Option<String> {
    if let TableRef::Table { name, .. } = tref {
        if let Ok(Some(schema)) = catalog::lookup_arc(shared, name) {
            if schema.engine.is_columnar() {
                let r = routing(shared)?;
                return (r.addrs.len() > 1)
                    .then(|| format!("Gather(columnar, nodes={})", r.addrs.len()));
            }
        }
    }
    if matches!(tref, TableRef::Join { .. }) && join_gathers(shared, tref) {
        return Some("Gather(join)".to_string());
    }
    if let Some(r) = routing(shared) {
        if r.is_native() && matches!(tref, TableRef::Table { .. }) && r.addrs.len() > 1 {
            return Some(format!("Gather(regions={})", r.native_regions.len()));
        }
    }
    gatherable(shared, tref).map(|bs| format!("Gather(bands={})", bs.len()))
}

/// Whether any leaf table of a JOIN tree fans out in the current
/// topology (row tables per band, columnar tables to every member) --
/// the EXPLAIN verdict mirroring what `materialize` will do per-side.
fn join_gathers(shared: &Shared, tref: &TableRef) -> bool {
    match tref {
        TableRef::Table { name, .. } => match catalog::lookup(shared, name) {
            Ok(Some(s)) if s.engine.is_columnar() => {
                routing(shared).is_some_and(|r| r.addrs.len() > 1)
            }
            _ => gatherable(shared, tref).is_some(),
        },
        TableRef::Join { left, right, .. } => {
            join_gathers(shared, left) || join_gathers(shared, right)
        }
        // Derived tables materialize on this node (their own FROM
        // gathers if clustered); they are never gather targets.
        TableRef::Derived { .. } => false,
        TableRef::NoTable | TableRef::TableFunction { .. } => false,
    }
}

/// Gather-aware FROM materialization for SELECTs. Single plain table
/// in a ready multi-node cluster -> band scatter-gather (columnar ->
/// every-member fan-out); JOIN trees -> each side through this same
/// logic, then the shared nested loop on the coordinator; everything
/// else -> the exact single-node `scan::materialize` path (no cluster
/// at all). The residual filter stays downstream in all paths; it is
/// only forwarded to the local planner in the fallback.
/// Query-aware local or scatter-gather materialization (03-1).
pub async fn materialize_query(
    shared: &Shared,
    q: &crate::sql::parse::ast::Query,
    read_ts: u64,
    txn: Option<&Txn>,
    ctes: &crate::sql::exec::relation::CteScope,
) -> SqlResult<Source> {
    if let TableRef::Table { name, alias, .. } = &q.from {
        if ctes.lookup(name).is_none() {
            if let Some(r) = routing(shared).filter(|r| r.addrs.len() > 1) {
                let schema = crate::sql::exec::txn_ddl::lookup_effective(shared, txn, name)?
                    .ok_or_else(|| SqlError::no_such_table(name))?;
                if !schema.engine.is_columnar() {
                    let mut mask = crate::sql::exec::scan_stream::query_column_mask(
                        &schema,
                        alias.as_deref(),
                        q,
                    );
                    if txn.is_some() {
                        if let Some(ref mut m) = mask {
                            for pk in &schema.pk {
                                if let Some(idx) = schema.column_index(pk) {
                                    m[idx] = true;
                                }
                            }
                            if m.iter().all(|&b| b) {
                                mask = None;
                            }
                        }
                    }
                    let proj = mask.as_deref().map(pushdown::projected_cols_from_mask);
                    let pfilter = if txn.is_none() {
                        q.filter
                            .as_ref()
                            .and_then(|f| pushdown::extract_push_filter(&schema, alias.as_deref(), f))
                    } else {
                        None
                    };
                    let rows = if r.is_native() {
                        gather_native_regions(
                            shared,
                            &r,
                            &schema,
                            read_ts,
                            proj.as_deref(),
                            pfilter.as_ref(),
                        )
                        .await?
                    } else {
                        let bs = bands(&r);
                        gather_rows_bands(
                            shared,
                            &bs,
                            &schema,
                            read_ts,
                            proj.as_deref(),
                            pfilter.as_ref(),
                        )
                        .await?
                    };
                    let rows = match txn {
                        Some(t) => crate::sql::tx::merge_rows(&schema, rows, t)?,
                        None => rows,
                    };
                    let mut scope = FromScope::default();
                    scope.sides.push(table_side(&schema, alias));
                    return Ok(Source { scope, rows });
                }
            } else {
                return crate::sql::exec::topn::materialize_query(shared, q, read_ts, txn, ctes)
                    .await;
            }
        }
    } else if headline(shared, &q.from).is_none() {
        return crate::sql::exec::topn::materialize_query(shared, q, read_ts, txn, ctes).await;
    }
    materialize(shared, &q.from, read_ts, txn, q.filter.as_ref(), ctes).await
}

pub async fn materialize(
    shared: &Shared,
    tref: &TableRef,
    read_ts: u64,
    txn: Option<&Txn>,
    filter: Option<&Expr>,
    ctes: &crate::sql::exec::relation::CteScope,
) -> SqlResult<Source> {
    // JOIN trees: every side materializes gather-aware (row tables per
    // band, columnar to every member) and the shared nested loop runs
    // on the coordinator. A local-only side would silently drop other
    // nodes' rows, so joins never take the single-node fallback while
    // the cluster is ready.
    if let TableRef::Join {
        left,
        right,
        kind,
        on,
        using,
    } = tref
    {
        let l = Box::pin(materialize(shared, left, read_ts, txn, None, ctes)).await?;
        let r = Box::pin(materialize(shared, right, read_ts, txn, None, ctes)).await?;
        return scan::join_sources(l, r, *kind, on.as_ref(), using);
    }
    // Columnar tables: segments commit where the txn closed, so a
    // ready multi-node cluster fans out to EVERY member (no slot
    // bands); single-node reads stay on the local segment scan. The
    // residual filter applies downstream, exactly like band gathers.
    if let TableRef::Table { name, alias, .. } = tref {
        if ctes.lookup(name).is_some() {
            // CTEs are in-memory relations on this node: never gather.
            return scan::materialize(shared, tref, read_ts, txn, filter, ctes).await;
        }
        let schema = crate::sql::exec::txn_ddl::lookup_effective(shared, txn, name)?
            .ok_or_else(|| SqlError::no_such_table(name))?;
        if schema.engine.is_columnar() {
            let mut rows = match routing(shared) {
                Some(r) if r.addrs.len() > 1 => {
                    gather_columnar(shared, &r, &schema, read_ts).await?
                }
                _ => {
                    crate::sql::columnar::reader::scan_local_async(shared, &schema, read_ts, None)
                        .await?
                }
            };
            if let Some(t) = txn {
                if let Some(ov) = t.appends.get(&schema.name) {
                    rows.extend(ov.iter().cloned());
                }
            }
            let mut scope = FromScope::default();
            scope.sides.push(scan::table_side(&schema, alias));
            return Ok(Source { scope, rows });
        }
    }
    let TableRef::Table { name, alias, .. } = tref else {
        return scan::materialize(shared, tref, read_ts, txn, filter, ctes).await;
    };
    let Some(bs) = gatherable(shared, tref) else {
        return scan::materialize(shared, tref, read_ts, txn, filter, ctes).await;
    };
    let schema = crate::sql::exec::txn_ddl::lookup_effective(shared, txn, name)?
        .ok_or_else(|| SqlError::no_such_table(name))?;
    let rows = gather_rows(shared, &bs, &schema, read_ts).await?;
    let rows = match txn {
        Some(t) => crate::sql::tx::merge_rows(&schema, rows, t)?,
        None => rows,
    };
    let mut scope = FromScope::default();
    scope.sides.push(table_side(&schema, alias));
    Ok(Source { scope, rows })
}

/// Union of every band's rows visible at `read_ts`, ordered by pk_key
/// bytes (the same deterministic order a local scan produces). The
/// self band scans this store; every remote owner answers one
/// concurrent `ScanBand`. First failure aborts the whole read. Also
/// the row source for distributed UPDATE/DELETE matching
/// (`exec::write::matched_rows`), so write matching never sees a
/// silent slice of the table.
pub(crate) async fn gather_rows(
    shared: &Shared,
    bs: &[Band],
    schema: &TableSchema,
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    gather_rows_pushed(shared, bs, schema, read_ts, None, None).await
}

pub(crate) async fn gather_rows_pushed(
    shared: &Shared,
    bs: &[Band],
    schema: &TableSchema,
    read_ts: u64,
    projected_cols: Option<&[usize]>,
    push_filter: Option<&PushFilter>,
) -> SqlResult<Vec<Vec<Value>>> {
    if let Some(r) = routing(shared) {
        if r.is_native() {
            return gather_native_regions(shared, &r, schema, read_ts, projected_cols, push_filter)
                .await;
        }
    }
    gather_rows_bands(shared, bs, schema, read_ts, projected_cols, push_filter).await
}

async fn gather_rows_bands(
    shared: &Shared,
    bs: &[Band],
    schema: &TableSchema,
    read_ts: u64,
    projected_cols: Option<&[usize]>,
    push_filter: Option<&PushFilter>,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut merged: BTreeMap<Vec<u8>, Vec<Value>> = BTreeMap::new();
    let mut local_bands: Vec<&Band> = Vec::new();
    let mut remote = Vec::new();
    for b in bs {
        if b.owner == shared.conf.bind {
            local_bands.push(b);
        } else {
            remote.push(scan_remote(
                shared,
                schema,
                b,
                read_ts,
                projected_cols.map(|c| c.to_vec()),
                push_filter.cloned(),
            ));
        }
    }
    let remote_fut = pushdown::run_bounded_fanout(remote, DIST_FANOUT_MAX_CONCURRENCY);
    let local_fut = async {
        let mut local_out: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
        for b in local_bands {
            let rows = scan::visible_versions_between_pushed(
                &shared.store,
                schema,
                read_ts,
                b.lo,
                b.hi,
                projected_cols,
                push_filter,
            )?;
            for (pk, raw) in rows {
                local_out.push((pk, decode_band_row(schema, &raw)?));
            }
        }
        Ok::<_, SqlError>(local_out)
    };
    let (remote_res, local_res) = tokio::join!(remote_fut, local_fut);
    for (pk, row) in local_res? {
        merged.insert(pk, row);
    }
    for (owner, band) in remote_res {
        match band {
            Ok(rows) => {
                for (pk, raw) in rows {
                    merged.insert(pk, decode_band_row(schema, &raw)?);
                }
            }
            Err(why) => {
                return Err(SqlError::new(
                    ErrorCode::NodeUnreachable,
                    format!("cluster node {owner} unreachable: {why}"),
                ))
            }
        }
    }
    Ok(merged.into_values().collect())
}

/// Union of every node's locally visible columnar rows at `read_ts`.
/// Self scans its store; every other member answers one `ScanColumnar`.
/// Concatenation (no dedup: segments live on exactly one node). First
/// failure aborts the whole read, same contract as `gather_rows`.
async fn gather_columnar(
    shared: &Shared,
    r: &Routing,
    schema: &TableSchema,
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    let mut remote = Vec::new();
    for addr in &r.addrs {
        if *addr == shared.conf.bind {
            rows.extend(
                crate::sql::columnar::reader::scan_local_async(shared, schema, read_ts, None)
                    .await?,
            );
        } else {
            remote.push(scan_columnar_remote(shared, schema, addr.clone(), read_ts));
        }
    }
    for (owner, part) in pushdown::run_bounded_fanout(remote, DIST_FANOUT_MAX_CONCURRENCY).await {
        match part {
            Ok(part_rows) => rows.extend(part_rows),
            Err(why) => {
                return Err(SqlError::new(
                    ErrorCode::NodeUnreachable,
                    format!("cluster node {owner} unreachable: {why}"),
                ))
            }
        }
    }
    Ok(rows)
}

/// One remote owner's band scan: resolve its sql_rpc port through the
/// raft-replicated `sql_nodes` registry, exchange one request. The
/// Err side carries the REASON; the caller renders the node error.
async fn scan_remote(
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
async fn scan_columnar_remote(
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

async fn gather_native_regions(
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
fn decode_band_row(schema: &TableSchema, raw: &[u8]) -> SqlResult<Vec<Value>> {
    let (header, values) = row::decode_version(schema, raw).map_err(SqlError::from)?;
    if header != HEADER_LIVE {
        return Err(SqlError::new(
            ErrorCode::Unknown,
            format!("gather received a non-live version (header {header:#x})"),
        ));
    }
    Ok(values)
}

#[cfg(test)]
#[path = "gather_tests.rs"]
mod tests;
