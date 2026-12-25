//! Zero-materialization streaming `SELECT COUNT(*)` fast path (`T02`):
//! - Index-covered `WHERE` (autocommit): counts matching index keys directly
//!   without decoding rows or fetching PKs (`count_index_scan`).
//! - Unfiltered `ordered_native` table: counts MVCC-visible live row headers
//!   without decoding any columns (`0` row allocations).
//! - Filtered `ordered_native` table: streams over bounded PK range or table
//!   prefix using `T03` projected decode on `WHERE` columns only (`0` row
//!   materialization).

use crate::sql::dist::gather;
use crate::sql::exec::expr::{eval, truthy};
use crate::sql::exec::scan::{self, FromScope};
use crate::sql::exec::scan_stream::expr_column_mask;
use crate::sql::exec::ColMeta;
use crate::sql::parse::ast::{AggFunc, Expr, Query, SelectItem, TableRef};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::plan;
use crate::sql::storage::catalog;
use crate::sql::storage::row;
use crate::sql::storage::row_proj::decode_version_projected;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::state::Shared;
use crate::store::{ops, Store};

/// Attempt the streaming `COUNT(*)` fast path on a clean single-table read.
/// Returns `None` whenever the query falls outside the fast-path guardrails.
pub(crate) type FastCountOut = SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)>;

pub(crate) fn try_fast_count(
    shared: &Shared,
    read_ts: u64,
    is_autocommit: bool,
    q: &Query,
) -> Option<FastCountOut> {
    if !q.group_by.is_empty() {
        return crate::sql::exec::select_group_fast::try_fast_group_count(
            shared,
            read_ts,
            is_autocommit,
            q,
        );
    }
    if let Some(proj_out) =
        crate::sql::exec::select_agg_fast::try_fast_filtered_project(shared, read_ts, q)
    {
        return Some(proj_out);
    }
    if q.having.is_some() || q.lock.is_some() || q.items.len() != 1 {
        return None;
    }
    if let Some(agg_out) =
        crate::sql::exec::select_agg_fast::try_fast_scalar_agg(shared, read_ts, q)
    {
        return Some(agg_out);
    }
    let col_name = match &q.items[0] {
        SelectItem::Expr {
            expr:
                Expr::Agg {
                    func: AggFunc::Count,
                    arg,
                    distinct: false,
                    ..
                },
            alias,
        } => {
            let counts_all = match arg.as_deref() {
                None => true,
                Some(Expr::Lit(v)) => !matches!(v, Value::Null),
                _ => false,
            };
            if !counts_all {
                return None;
            }
            alias.clone().unwrap_or_else(|| {
                if arg.is_none() {
                    "COUNT(*)".to_string()
                } else {
                    crate::sql::exec::render::expr_display(&match &q.items[0] {
                        SelectItem::Expr { expr, .. } => expr.clone(),
                        SelectItem::Wildcard => unreachable!(),
                    })
                }
            })
        }
        _ => return None,
    };

    let TableRef::Table {
        name,
        alias,
        index_hint,
    } = &q.from
    else {
        return None;
    };
    if gather::headline(shared, &q.from).is_some() {
        return None;
    }
    if crate::sql::exec::sqlite_meta::is_meta_table(name) {
        return None;
    }
    if q.filter
        .as_ref()
        .is_some_and(crate::sql::exec::correlated::expr_has_subquery)
    {
        return None;
    }

    let schema = match catalog::lookup(shared, name) {
        Ok(Some(s)) => s,
        _ => return None,
    };
    if schema.engine.is_columnar() || !schema.ordered_native {
        return None;
    }

    let mut scope = FromScope::default();
    scope.sides.push(scan::table_side(&schema, alias));
    if let Some(f) = &q.filter {
        if scan::check_expr(f, &scope).is_err() {
            return None;
        }
    }

    let take = match &q.limit {
        Some(l) => match limit_u64(l) {
            Ok(v) => v as usize,
            Err(e) => return Some(Err(e)),
        },
        None => usize::MAX,
    };
    let offset = match limit_u64(&q.offset) {
        Ok(v) => v as usize,
        Err(e) => return Some(Err(e)),
    };

    let meta = vec![ColMeta {
        table: String::new(),
        name: col_name,
        sql_type: SqlType::Int,
        nullable: false,
        primary: false,
    }];
    if take == 0 || offset >= 1 {
        return Some(Ok((meta, Vec::new())));
    }

    // Path A: Index-only zero-decode key count (autocommit reads).
    if is_autocommit && q.filter.is_some() {
        match plan::range::try_count_via_index(
            &shared.store,
            &schema,
            alias.as_deref(),
            q,
            index_hint,
        ) {
            Ok(Some(cnt)) => {
                crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "index_lookup");
                return Some(Ok((meta, vec![vec![Value::Int(cnt as i64)]])));
            }
            Ok(None) => {}
            Err(e) => return Some(Err(e)),
        }
    }

    // Path B: Unfiltered zero-decode MVCC live-header count.
    let count_res = if let Some(filter) = &q.filter {
        // Check for bounded PK range so `WHERE id >= X AND ...` skips prefix.
        let (lo_key, hi_key) =
            plan::range::pk_range_bounds_for_filter(&schema, alias.as_deref(), filter)
                .unwrap_or_else(|| {
                    let lo = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
                    let hi = crate::store::key_upper_bound(&lo).unwrap_or_default();
                    (lo, hi)
                });
        if !hi_key.is_empty() && lo_key >= hi_key {
            Ok(0u64)
        } else {
            let fmask = expr_column_mask(&schema, alias.as_deref(), filter);
            count_filtered_ordered_native(
                &shared.store,
                &schema,
                &lo_key,
                &hi_key,
                read_ts,
                filter,
                &scope,
                fmask.as_deref(),
            )
        }
    } else {
        count_unfiltered_ordered_native(&shared.store, &schema, read_ts)
    };

    crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "seq_scan");
    Some(count_res.map(|cnt| (meta, vec![vec![Value::Int(cnt as i64)]])))
}

fn count_unfiltered_ordered_native(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
) -> SqlResult<u64> {
    let prefix = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut count = 0u64;
    ops::for_each_prefix(store, &[prefix], &mut |key, val| {
        let Some((tid, pk, ts)) = crate::storage_port::keyspace::parse_ordered_row_key_ref(key)
        else {
            return true;
        };
        if tid != schema.id || ts > read_ts || row::is_prepared(val) {
            return true;
        }
        if have_pk && pk == last_pk.as_slice() {
            return true;
        }
        last_pk.clear();
        last_pk.extend_from_slice(pk);
        have_pk = true;
        if val.first().copied().is_some_and(row::is_live_header) {
            count += 1;
        }
        true
    })
    .map_err(SqlError::from)?;
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn count_filtered_ordered_native(
    store: &Store,
    schema: &TableSchema,
    lo_key: &[u8],
    hi_key: &[u8],
    read_ts: u64,
    filter: &Expr,
    scope: &FromScope,
    filter_mask: Option<&[bool]>,
) -> SqlResult<u64> {
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut count = 0u64;
    let mut scan_err: Option<SqlError> = None;

    ops::for_each_range(store, lo_key, hi_key, &mut |key, val| {
        let Some((tid, pk, ts)) = crate::storage_port::keyspace::parse_ordered_row_key_ref(key)
        else {
            return true;
        };
        if tid != schema.id || ts > read_ts || row::is_prepared(val) {
            return true;
        }
        if have_pk && pk == last_pk.as_slice() {
            return true;
        }
        last_pk.clear();
        last_pk.extend_from_slice(pk);
        have_pk = true;
        if !val.first().copied().is_some_and(row::is_live_header) {
            return true;
        }
        let decoded = match filter_mask {
            Some(m) => decode_version_projected(schema, val, m),
            None => row::decode_version(schema, val),
        };
        match decoded {
            Ok((_, values)) => match eval(filter, scope, &values).and_then(|v| truthy(&v)) {
                Ok(true) => count += 1,
                Ok(false) => {}
                Err(e) => {
                    scan_err = Some(e);
                    return false;
                }
            },
            Err(e) => {
                scan_err = Some(SqlError::from(e));
                return false;
            }
        }
        true
    })
    .map_err(SqlError::from)?;

    if let Some(e) = scan_err {
        return Err(e);
    }
    Ok(count)
}

#[cfg(test)]
#[path = "select_count_tests.rs"]
mod tests;
