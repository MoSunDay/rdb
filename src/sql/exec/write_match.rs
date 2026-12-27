//! Row matching for UPDATE and DELETE (extracted from `write.rs` to keep file
//! sizes in budget and add planner PK/index lookup pushdown instead of O(N)
//! full-table scans on single-node `WHERE pk = ?` statements).

use crate::sql::dist;
use crate::sql::exec::scan::{self, FromScope};
use crate::sql::exec::select::{filter_rows, order_rows};
use crate::sql::parse::ast::{Expr, LimitValue, OrderKey};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::plan;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::state::Shared;

/// WHERE + ORDER BY + LIMIT shared by UPDATE and DELETE.
pub(crate) async fn matched_rows(
    shared: &Shared,
    schema: &TableSchema,
    scope: &FromScope,
    filter: Option<&Expr>,
    order_by: &[OrderKey],
    limit: Option<&LimitValue>,
    sess: &mut crate::sql::exec::SqlSession,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut rows = candidate_rows(shared, schema, filter, sess).await?;
    let bound_filter = match filter {
        Some(f) if crate::sql::exec::correlated::expr_has_subquery(f) => {
            if sess.pending_elr.is_some() {
                crate::sql::tx::pipeline_elr::flush_deferred_elr(shared, sess).await?;
            }
            let read_ts = read_ts_for(shared, sess);
            let ctes = crate::sql::exec::relation::CteScope::default();
            let subq = crate::sql::exec::subquery::SubqCtx {
                shared,
                read_ts,
                txn: sess.txn.as_ref(),
                ctes: &ctes,
                outer: Some(crate::sql::exec::subquery::OuterRows { scope, rows: &rows }),
            };
            Some(crate::sql::exec::subquery::rewrite_expr(f, &subq).await?)
        }
        _ => None,
    };
    let eff_filter = bound_filter.as_ref().or(filter);
    rows = filter_rows(&rows, scope, eff_filter)?;
    if !order_by.is_empty() {
        order_rows(&mut rows, order_by, scope)?;
    }
    if let Some(l) = limit {
        rows.truncate(limit_u64(l)? as usize);
    }
    Ok(rows)
}

async fn candidate_rows(
    shared: &Shared,
    schema: &TableSchema,
    filter: Option<&Expr>,
    sess: &mut crate::sql::exec::SqlSession,
) -> SqlResult<Vec<Vec<Value>>> {
    if let Some(bs) = dist::gather::gatherable_by_name(shared) {
        if sess.pending_elr.is_some() {
            crate::sql::tx::pipeline_elr::flush_deferred_elr(shared, sess).await?;
        }
        let read_ts = read_ts_for(shared, sess);
        let mut rows = dist::gather::gather_rows(shared, &bs, schema, read_ts).await?;
        if let Some(t) = sess.txn.as_ref() {
            rows = crate::sql::tx::merge_rows(schema, rows, t)?;
        }
        return Ok(rows);
    }
    let dummy_q = crate::sql::parse::ast::Query {
        from: crate::sql::parse::ast::TableRef::Table {
            name: schema.name.clone(),
            alias: None,
            index_hint: crate::sql::parse::ast::IndexHint::Auto,
        },
        items: vec![crate::sql::parse::ast::SelectItem::Wildcard],
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: crate::sql::parse::ast::LimitValue::zero(),
        distinct: false,
        lock: None,
    };
    let path = plan::plan_query(
        &shared.store,
        schema,
        None,
        &dummy_q,
        &crate::sql::parse::ast::IndexHint::Auto,
        false,
    )
    .unwrap_or(plan::Path::SeqScan);
    match path {
        plan::Path::PkLookup { pks } => {
            let read_ts = read_ts_for(shared, sess);
            crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "pk_lookup");
            let mut rows = Vec::with_capacity(pks.len());
            for pk in &pks {
                if let Some(t) = sess.txn.as_ref() {
                    if let Some(staged) = t.writes.get(&(schema.id, pk.clone())) {
                        if let crate::sql::tx::TxnWrite::Row(vals) = staged {
                            rows.push(vals.clone());
                        }
                        continue;
                    }
                }
                if let Some(vals) =
                    crate::sql::index::visible_row_at_pk(&shared.store, schema, pk, read_ts)
                        .map_err(SqlError::from)?
                {
                    rows.push(vals);
                }
            }
            Ok(rows)
        }
        plan::Path::IndexLookup { pks, .. } => {
            if sess.pending_elr.is_some() {
                crate::sql::tx::pipeline_elr::flush_deferred_elr(shared, sess).await?;
            }
            let read_ts = read_ts_for(shared, sess);
            crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "index_lookup");
            let rows = scan::rows_by_pks(&shared.store, schema, &pks, read_ts)?;
            match sess.txn.as_ref() {
                Some(t) => crate::sql::tx::merge_rows(schema, rows, t),
                None => Ok(rows),
            }
        }
        plan::Path::SeqScan | plan::Path::PkRange { .. } | plan::Path::CoveringIndexScan { .. } => {
            if sess.pending_elr.is_some() {
                crate::sql::tx::pipeline_elr::flush_deferred_elr(shared, sess).await?;
            }
            let read_ts = read_ts_for(shared, sess);
            crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "seq_scan");
            let rows = scan::visible_rows(&shared.store, schema, read_ts)?;
            match sess.txn.as_ref() {
                Some(t) => crate::sql::tx::merge_rows(schema, rows, t),
                None => Ok(rows),
            }
        }
    }
}

/// Unfiltered live row set (used only when UPDATE rewrites a PK column).
pub(crate) async fn visible_live_rows(
    shared: &Shared,
    schema: &TableSchema,
    sess: &mut crate::sql::exec::SqlSession,
) -> SqlResult<Vec<Vec<Value>>> {
    if sess.pending_elr.is_some() {
        crate::sql::tx::pipeline_elr::flush_deferred_elr(shared, sess).await?;
    }
    let read_ts = read_ts_for(shared, sess);
    let mut rows = match dist::gather::gatherable_by_name(shared) {
        Some(bs) => dist::gather::gather_rows(shared, &bs, schema, read_ts).await?,
        None => scan::visible_rows(&shared.store, schema, read_ts)?,
    };
    if let Some(t) = sess.txn.as_ref() {
        rows = crate::sql::tx::merge_rows(schema, rows, t)?;
    }
    Ok(rows)
}

fn read_ts_for(shared: &Shared, sess: &crate::sql::exec::SqlSession) -> u64 {
    sess.txn.as_ref().map(|t| t.read_ts).unwrap_or_else(|| {
        shared.sql_ts.sync_cursor_frontier();
        crate::sql::tx::pipeline_elr::session_read_ts(shared, sess)
    })
}
