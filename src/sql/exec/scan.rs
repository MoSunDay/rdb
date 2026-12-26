//! FROM-clause materialization: table scans and nested-loop joins.
//!
//! A [`Source`] is a query's fully materialized input: the joined rows
//! (left side's columns first) plus the [`FromScope`] that resolves
//! column references into offsets of those rows. Scans are snapshot
//! reads: per primary key only the newest version with `ts <= read_ts`
//! is decoded, and tombstoned keys are invisible. Columnar tables
//! bypass the row store: their rows come from the table's immutable
//! segment files (`columnar::reader::scan_local`) plus the txn's
//! staged appends.

#[path = "scan_pk.rs"]
mod scan_pk;
pub(crate) use scan_pk::pushdown_for_side;

use std::collections::BTreeMap;

use crate::sql::exec::expr::{cmp_values, eval, truthy, ColumnScope};
use crate::sql::parse::ast::{Expr, JoinKind, TableRef};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::plan;
use crate::sql::storage::catalog;
use crate::sql::storage::row::{self, HEADER_LIVE};
use crate::sql::storage::schema::{KeyModel, SqlType, TableSchema, Value};
use crate::state::Shared;
use crate::store::ops;
use crate::store::Store;

/// One relation of a FROM scope: qualifier, column names/types, and the
/// side's offset inside the joined row slice.
#[derive(Debug, Clone)]
pub struct ScopeSide {
    /// Output qualifier: the alias when given, else the table name.
    pub qualifier: String,
    /// Underlying table name (catalog key; differs when aliased).
    pub table: String,
    pub columns: Vec<String>,
    pub types: Vec<SqlType>,
    /// Per-column nullability, parallel to `columns` (from the schema).
    pub nullable: Vec<bool>,
    /// Positions of the pk columns when this side is a real table
    /// whose key is a real row-store key (composite pks list every
    /// column); empty for derived relations and the DUPLICATE model
    /// (its "pk" is recorded metadata, not a key).
    pub key_pos: Vec<usize>,
    /// Offset of this side's first column in the joined row.
    pub offset: usize,
}

/// Column-resolution scope over one or more joined tables.
#[derive(Debug, Clone, Default)]
pub struct FromScope {
    pub sides: Vec<ScopeSide>,
}

/// A materialized FROM clause: rows plus their resolution scope.
#[derive(Debug, Clone, Default)]
pub struct Source {
    pub scope: FromScope,
    pub rows: Vec<Vec<Value>>,
}

impl FromScope {
    /// Total number of columns in one joined row.
    pub fn row_width(&self) -> usize {
        self.sides
            .last()
            .map(|s| s.offset + s.columns.len())
            .unwrap_or(0)
    }

    /// SQL type of the column at `idx` (a resolved row offset).
    pub fn type_at(&self, idx: usize) -> Option<SqlType> {
        self.sides
            .iter()
            .find(|s| idx >= s.offset && idx < s.offset + s.columns.len())
            .map(|s| s.types[idx - s.offset])
    }

    /// Resolve with precise errors: ambiguous when 2+ sides match,
    /// unknown when 0 do. `resolve` (the eval fast path) collapses both
    /// to None -- callers that matter run [`check_expr`] first.
    pub fn resolve_checked(&self, table: Option<&str>, name: &str) -> SqlResult<usize> {
        let candidates: Vec<(&ScopeSide, usize)> = self
            .sides
            .iter()
            .filter_map(|s| {
                let matches_t = |t: &str| {
                    s.qualifier.eq_ignore_ascii_case(t) || s.table.eq_ignore_ascii_case(t)
                };
                if !table.is_none_or(matches_t) {
                    return None;
                }
                resolve_side_col(s, name).map(|pos| (s, pos))
            })
            .collect();
        match candidates.as_slice() {
            [] => Err(SqlError::new(
                ErrorCode::BadField,
                match table {
                    Some(t) => format!("unknown column '{t}.{name}'"),
                    None => format!("unknown column '{name}'"),
                },
            )),
            [(side, pos)] => Ok(side.offset + *pos),
            _ => Err(SqlError::new(
                ErrorCode::BadField,
                format!("ambiguous column '{name}'"),
            )),
        }
    }
}

impl ColumnScope for FromScope {
    fn resolve(&self, table: Option<&str>, name: &str) -> Option<usize> {
        self.resolve_checked(table, name).ok()
    }
}

fn resolve_side_col(side: &ScopeSide, name: &str) -> Option<usize> {
    if let Some(pos) = side
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(name))
    {
        return Some(pos);
    }
    if name.eq_ignore_ascii_case("rowid")
        || name.eq_ignore_ascii_case("_rowid_")
        || name.eq_ignore_ascii_case("oid")
    {
        if let Some(pos) = side.columns.iter().position(|c| c == "_rdb_rowid") {
            return Some(pos);
        }
        if side.key_pos.len() == 1 && side.types.get(side.key_pos[0]) == Some(&SqlType::Int) {
            return Some(side.key_pos[0]);
        }
    }
    None
}

/// Validate every column reference in `e` against `scope` so ambiguity
/// and unknown-column errors surface before evaluation starts.
pub fn check_expr(e: &Expr, scope: &FromScope) -> SqlResult<()> {
    match e {
        Expr::Col { table, name } => {
            scope.resolve_checked(table.as_deref(), name)?;
            Ok(())
        }
        Expr::Lit(_) | Expr::Placeholder | Expr::IndexedPlaceholder(_) => Ok(()),
        Expr::InHashSet { expr, .. } => check_expr(expr, scope),
        // Subqueries hoist out before any scope validation; their own
        // bodies validate against their own FROM scopes. The ODKU
        // VALUES(col) marker references the incoming row, not a FROM
        // column; the upsert path validates it against the schema.
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::InsertValues(_) => Ok(()),
        // EXISTS carries only the subquery; a bound correlated node's
        // outer key expressions (and an IN's left side) resolve
        // against THIS scope.
        Expr::Exists { .. } => Ok(()),
        Expr::Correlated { kind, keys, .. } => {
            for k in keys {
                check_expr(k, scope)?;
            }
            if let crate::sql::parse::ast::CorrelatedKind::In { lhs, .. } = kind {
                check_expr(lhs, scope)?;
            }
            Ok(())
        }
        Expr::BinaryOp { left, right, .. } => {
            check_expr(left, scope)?;
            check_expr(right, scope)
        }
        Expr::Not(x) | Expr::Neg(x) => check_expr(x, scope),
        Expr::IsNull { expr, .. } => check_expr(expr, scope),
        Expr::InList { expr, list, .. } => {
            check_expr(expr, scope)?;
            for item in list {
                check_expr(item, scope)?;
            }
            Ok(())
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            check_expr(expr, scope)?;
            check_expr(low, scope)?;
            check_expr(high, scope)
        }
        Expr::Like { expr, pattern, .. } => {
            check_expr(expr, scope)?;
            check_expr(pattern, scope)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                check_expr(o, scope)?;
            }
            for (c, t) in branches {
                check_expr(c, scope)?;
                check_expr(t, scope)?;
            }
            match else_expr {
                Some(e) => check_expr(e, scope),
                None => Ok(()),
            }
        }
        Expr::Cast { expr, .. } => check_expr(expr, scope),
        Expr::Regexp { expr, pattern, .. } => {
            check_expr(expr, scope)?;
            check_expr(pattern, scope)
        }
        Expr::Agg { arg, .. } => match arg {
            Some(a) => check_expr(a, scope),
            None => Ok(()),
        },
        Expr::Func { args, .. } => {
            for a in args {
                check_expr(a, scope)?;
            }
            Ok(())
        }
    }
}

#[path = "scan_vis.rs"]
mod vis;
pub use self::vis::{band_rows_pushed, visible_versions_between_pushed};
pub use self::vis::{band_rows, visible_rows, visible_rows_between, visible_versions_between};
pub(super) use self::vis::{keyspace_estimate, INTERVAL_WALK_MIN_KEYS};
#[cfg(test)]
use self::vis::{visible_versions_intervals, visible_versions_walk};
pub(crate) use scan_pk::{rows_by_pk_range, rows_by_pks};

/// Materialize a whole FROM clause at `read_ts`: single-table scan or
/// nested-loop join (cross join when ON is absent). An open txn's
/// staged writes are merged into every table side (own-write visibility).
///
/// A single-table FROM with a sargable WHERE conjunct on an indexed
/// column is read through the index instead (pks from the planner, one
/// seek per pk); the residual WHERE still applies afterwards, and the
/// txn overlay unions in staged rows the index cannot see.
pub async fn materialize(
    shared: &Shared,
    tref: &TableRef,
    read_ts: u64,
    txn: Option<&crate::sql::tx::Txn>,
    filter: Option<&Expr>,
    ctes: &crate::sql::exec::relation::CteScope,
) -> SqlResult<Source> {
    match tref {
        TableRef::NoTable => Ok(Source {
            scope: FromScope::default(),
            rows: vec![Vec::new()],
        }),
        TableRef::TableFunction { name, args, alias } => {
            crate::sql::exec::tvf_json::materialize_tvf(shared, txn, name, args, alias.as_deref())
        }
        TableRef::Table { name, alias, .. } => {
            // CTE names shadow catalog tables (checked first, like
            // MySQL's name resolution order).
            if let Some(rel) = ctes.lookup(name) {
                let alias = alias.as_deref().unwrap_or(name);
                return Ok(rel.clone().into_source(alias));
            }
            if let Some(src) = crate::sql::exec::sqlite_meta::maybe_materialize(
                shared,
                txn,
                name,
                alias.as_deref(),
            ) {
                return Ok(src);
            }
            let schema = crate::sql::exec::txn_ddl::lookup_effective(shared, txn, name)?
                .ok_or_else(|| SqlError::no_such_table(name))?;
            let rows = if schema.engine.is_columnar() {
                let overlay = txn
                    .and_then(|t| t.appends.get(&schema.name))
                    .map(|v| v.as_slice());
                crate::sql::columnar::reader::scan_local_async(shared, &schema, read_ts, overlay)
                    .await?
            } else {
                let synth_q = crate::sql::parse::ast::Query {
                    distinct: false,
                    items: vec![crate::sql::parse::ast::SelectItem::Wildcard],
                    from: TableRef::NoTable,
                    filter: filter.cloned(),
                    group_by: Vec::new(),
                    having: None,
                    order_by: Vec::new(),
                    limit: None,
                    offset: crate::sql::parse::ast::LimitValue::zero(),
                    lock: None,
                };
                let has_staged_ddl = txn.is_some_and(|t| {
                    t.staged_schemas
                        .contains_key(&schema.name.to_ascii_lowercase())
                });
                let path = if has_staged_ddl {
                    plan::Path::SeqScan
                } else {
                    plan::plan_query(
                        &shared.store,
                        &schema,
                        alias.as_deref(),
                        &synth_q,
                        &crate::sql::parse::ast::IndexHint::Auto,
                        false,
                    )?
                };
                let rows = match path {
                    plan::Path::CoveringIndexScan { rows, .. } => {
                        crate::monitor_sql::inc_scan_path(
                            &shared.monitor.sql_storage,
                            "index_lookup",
                        );
                        rows
                    }
                    plan::Path::IndexLookup { pks, .. } => {
                        crate::monitor_sql::inc_scan_path(
                            &shared.monitor.sql_storage,
                            "index_lookup",
                        );
                        rows_by_pks(&shared.store, &schema, &pks, read_ts)?
                    }
                    plan::Path::PkLookup { pks } => {
                        crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "pk_lookup");
                        rows_by_pks(&shared.store, &schema, &pks, read_ts)?
                    }
                    plan::Path::PkRange {
                        lo_key,
                        hi_key,
                        limit,
                    } => {
                        crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "pk_range");
                        rows_by_pk_range(&shared.store, &schema, &lo_key, &hi_key, limit, read_ts)?
                    }
                    plan::Path::SeqScan => {
                        crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "seq_scan");
                        crate::sql::exec::scan_stream::seq_scan_for_materialize(
                            &shared.store,
                            &schema,
                            alias,
                            read_ts,
                            txn,
                            filter,
                        )?
                    }
                };
                // The pk-keyed merge would reorder/collapse append-only
                // rows, so it stays on the row-engine side; a columnar
                // txn's overlay already rode in via `scan_local` (its
                // staged row writes are rejected up front anyway).
                match txn {
                    Some(t) => crate::sql::tx::merge_rows(&schema, rows, t)?,
                    None => rows,
                }
            };
            let mut scope = FromScope::default();
            scope.sides.push(table_side(&schema, alias));
            Ok(Source { scope, rows })
        }
        TableRef::Join {
            left,
            right,
            kind,
            on,
            using,
        } => {
            let (lf, rf) = if *kind == JoinKind::Inner {
                (
                    filter.and_then(|f| pushdown_for_side(f, left)),
                    filter.and_then(|f| pushdown_for_side(f, right)),
                )
            } else {
                (None, None)
            };
            let l = scan_pk::filter_source(
                Box::pin(materialize(shared, left, read_ts, txn, lf.as_ref(), ctes)).await?,
                lf.as_ref(),
            )?;
            let r = scan_pk::filter_source(
                Box::pin(materialize(shared, right, read_ts, txn, rf.as_ref(), ctes)).await?,
                rf.as_ref(),
            )?;
            join_sources(l, r, *kind, on.as_ref(), using)
        }
        // Derived table: materialized here, on the executing node;
        // its own FROM may still scatter-gather if it is clustered.
        TableRef::Derived { query, alias } => {
            let rel = Box::pin(crate::sql::exec::set_ops::run_compound(
                shared, read_ts, txn, query, ctes,
            ))
            .await?;
            Ok(rel.into_source(alias))
        }
    }
}

#[path = "scan_join.rs"]
mod join;
pub use self::join::{join_sources, table_side};

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
