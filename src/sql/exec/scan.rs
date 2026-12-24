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
pub(crate) use scan_pk::{pushdown_for_side, rows_by_pk_range_filtered};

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

/// All live rows of `schema` visible at `read_ts`, ordered by primary
/// key (pk_key byte order -- deterministic scan output).
pub fn visible_rows(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    visible_rows_between(store, schema, read_ts, 0, u16::MAX)
}

/// Live rows whose slot lies in `[lo, hi]` (inclusive), visible at
/// `read_ts` and ordered by pk -- `visible_rows` restricted to one
/// slot band (the M3 scatter-gather unit: a node owns exactly its
/// band, so band scans are disjoint by construction).
pub fn visible_rows_between(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (_pk, raw) in visible_versions_between(store, schema, read_ts, lo, hi)? {
        let (header, values) = row::decode_version(schema, &raw).map_err(SqlError::from)?;
        // Only live versions are collected below; re-checking keeps a
        // corrupt entry from resurrecting as a row.
        if header == HEADER_LIVE {
            rows.push(values);
        }
    }
    Ok(rows)
}

/// `(pk_key, raw LIVE version bytes)` of every row of `schema` in slot
/// band `[lo, hi]` visible at `read_ts`, ordered by pk bytes. This is
/// the shared core of the local scan and the dist `ScanBand` reply:
/// the raw bytes are exactly what `decode_version` consumes locally,
/// so a gathered row decodes identically to a locally scanned one.
pub fn visible_versions_between(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    if schema.ordered_native {
        return visible_versions_ordered_native(store, schema, read_ts);
    }
    // Adaptive walk shape (03-perf-study gap #1): a big shared keyspace
    // pays one seek per slot interval and never touches other tables'
    // keys; a small one is cheaper to filter on a single ordered pass
    // (16k seeks would dwarf its key count). The estimate is a
    // heuristic only -- both paths return the same rows.
    if keyspace_estimate(store) >= INTERVAL_WALK_MIN_KEYS {
        visible_versions_intervals(store, schema, read_ts, lo, hi)
    } else {
        visible_versions_walk(store, schema, read_ts, lo, hi)
    }
}

/// Past this many live keys, seeking each of the 16384 slot intervals
/// beats one ordered pass over the whole keyspace (the walk visits
/// other tables' and RESP keys too); below it the pass is cheaper.
/// Single-seek slot-free table scan for `ordered_native` tables: every row
/// lives contiguously under `0x1F || table_id` already sorted by PK then
/// newest-first ts — zero 16,384-slot scatter and zero merge sort needed.
fn visible_versions_ordered_native(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let prefix = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let mut runs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut cur_pk: Vec<u8> = Vec::new();
    let mut cur_raw: Vec<u8> = Vec::new();
    let mut locked = false;
    ops::for_each_prefix(store, &[prefix], &mut |key, val| {
        if let Some((_slot, table_id, pk, ts)) = row::parse_version_key(key) {
            if table_id == schema.id && ts <= read_ts && !row::is_prepared(val) {
                if locked && pk != cur_pk {
                    runs.push((std::mem::take(&mut cur_pk), std::mem::take(&mut cur_raw)));
                    locked = false;
                }
                if !locked {
                    cur_pk = pk;
                    cur_raw = val.to_vec();
                    locked = true;
                }
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    if locked {
        runs.push((cur_pk, cur_raw));
    }
    runs.retain(|(_, raw)| raw.first().copied().is_some_and(row::is_live_header));
    Ok(runs)
}

pub(super) const INTERVAL_WALK_MIN_KEYS: u64 = 65_536;

/// RocksDB's approximate live-key count (default MAX: an unavailable
/// property must not silently pick the isolation-losing path).
pub(super) fn keyspace_estimate(store: &Store) -> u64 {
    crate::store::size(store)
}

/// Interval variant: one table's versions live in at most 16384
/// disjoint key intervals (`slot_table_prefix`), each seeked in turn --
/// other tables' keys are never touched. Inside an interval, versions
/// of one pk are adjacent, newest first, so the FIRST entry with
/// ts <= read_ts that is NOT a prepared (0x02) version is the visible
/// one (`locked` keeps it, older siblings are skipped); prepared
/// versions are skipped so an in-flight 2PC write cannot shadow older
/// commits. A pk never spans slots (crc16 partition), so flushing on
/// pk change is interval-safe. The per-interval runs are already
/// pk-sorted; one stable sort merges them into the promised global pk
/// order at k-way-merge cost.
fn visible_versions_intervals(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let prefixes: Vec<Vec<u8>> = (lo..=hi)
        .map(|slot| row::slot_table_prefix(slot, schema.id))
        .collect();
    let mut runs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut cur_pk: Vec<u8> = Vec::new();
    let mut cur_raw: Vec<u8> = Vec::new();
    let mut locked = false;
    ops::for_each_prefix(store, &prefixes, &mut |key, val| {
        if let Some((_slot, table_id, pk, ts)) = row::parse_version_key(key) {
            if table_id == schema.id && ts <= read_ts && !row::is_prepared(val) {
                if locked && pk != cur_pk {
                    runs.push((std::mem::take(&mut cur_pk), std::mem::take(&mut cur_raw)));
                    locked = false;
                }
                if !locked {
                    cur_pk = pk.to_vec();
                    cur_raw = val.to_vec();
                    locked = true;
                }
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    if locked {
        runs.push((cur_pk, cur_raw));
    }
    runs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(runs
        .into_iter()
        // Tombstones stay invisible: the pk exists but has no live row.
        .filter(|(_, raw)| raw.first().copied().is_some_and(row::is_live_header))
        .collect())
}

/// Ordered-pass variant (the classic shape): one walk from the bottom
/// of the keyspace, keeping the newest visible version per pk. Cheaper
/// than 16k seeks whenever the store is small.
fn visible_versions_walk(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut newest: BTreeMap<Vec<u8>, (u64, Vec<u8>)> = BTreeMap::new();
    ops::for_each_from(store, b"0/", false, &mut |key, val| {
        if let Some((slot, table_id, pk, ts)) = row::parse_version_key(key) {
            // Slot keys are decimal strings, so byte order is NOT slot
            // order ("1000/" < "999/"): the band stays a numeric filter
            // over the ordered walk.
            if lo <= slot
                && slot <= hi
                && table_id == schema.id
                && ts <= read_ts
                && !row::is_prepared(val)
            {
                newest.entry(pk).or_insert_with(|| (ts, val.to_vec()));
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    let mut out = Vec::with_capacity(newest.len());
    for (pk, (_ts, raw)) in newest {
        if raw.first().copied().is_some_and(row::is_live_header) {
            out.push((pk, raw));
        }
    }
    Ok(out)
}

/// Participant side of a remote `ScanBand`: resolve `table_id` in the
/// local (raft-replicated) catalog and hand back the raw visible
/// versions of that table's band. The catalog converges with the log,
/// so a table the coordinator can name is nameable here; an unknown id
/// (or any scan error) is deterministic and fails the caller's query.
pub fn band_rows(
    shared: &Shared,
    table_id: u32,
    read_ts: u64,
    lo: u16,
    hi: u16,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let schema = catalog::list_tables(shared)
        .into_iter()
        .find(|s| s.id == table_id)
        .ok_or_else(|| SqlError::new(ErrorCode::Unknown, format!("table id {table_id} unknown")))?;
    visible_versions_between(&shared.store, &schema, read_ts, lo, hi)
}

/// Live rows of exactly these pks (sorted, deduped) visible at
/// `read_ts` -- the IndexLookup row fetch. Stale index entries and
/// tombstoned/absent pks simply yield no row.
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
                        visible_rows(&shared.store, &schema, read_ts)?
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

/// Combine two materialized sides (left columns first) via hash/nested-loop join.
pub fn join_sources(
    l: Source,
    r: Source,
    kind: JoinKind,
    on: Option<&Expr>,
    using: &[String],
) -> SqlResult<Source> {
    let left_width = l.scope.row_width();
    let right_width = r.scope.row_width();
    if on.is_some() && !using.is_empty() {
        return Err(SqlError::unsupported("JOIN ... ON together with USING"));
    }
    // INNER equi-joins take the hash path (build right, probe left,
    // emission order identical to the nested loop); anything not
    // plannable -- no equi pair, Decimal keys, mixed types -- falls
    // through to the loop below unchanged.
    if matches!(kind, JoinKind::Inner | JoinKind::Left) {
        if let Some(joined) = crate::sql::exec::join_hash::try_join(&l, &r, kind, on, using)? {
            return Ok(joined);
        }
    }
    // Offsets address the COMBINED row (left cells, then right cells).
    let using_pairs = resolve_using(using, &l.scope, &r.scope, left_width)?;
    let mut scope = l.scope;
    // An OUTER join null-extends the unmatched side, so that side's
    // declared nullability no longer holds for the result set -- and the
    // wire encoder rejects a NULL cell for a NOT NULL column. A
    // null-extended "pk" is likewise no key.
    let left_outer = matches!(kind, JoinKind::Right | JoinKind::Full);
    let right_outer = matches!(kind, JoinKind::Left | JoinKind::Full);
    if left_outer {
        for side in &mut scope.sides {
            side.nullable = vec![true; side.columns.len()];
            side.key_pos = Vec::new();
        }
    }
    for mut side in r.scope.sides {
        side.offset += left_width;
        if right_outer {
            side.nullable = vec![true; side.columns.len()];
            side.key_pos = Vec::new();
        }
        scope.sides.push(side);
    }
    if let Some(cond) = on {
        check_expr(cond, &scope)?;
    }
    let using_hit = |combined: &[Value]| -> bool {
        using_pairs.iter().all(|(li, ri)| {
            matches!(
                (combined.get(*li), combined.get(*ri)),
                (Some(a), Some(b)) if matches!(cmp_values(a, b), Ok(std::cmp::Ordering::Equal))
            )
        })
    };
    let mut rows = Vec::with_capacity(l.rows.len().saturating_mul(r.rows.len()));
    for lr in &l.rows {
        let mut matched = false;
        for rr in &r.rows {
            let mut combined = lr.clone();
            combined.extend_from_slice(rr);
            if let Some(cond) = on {
                // NULL/Unknown ON conditions drop the pair.
                if !truthy(&eval(cond, &scope, &combined)?)? {
                    continue;
                }
            }
            if !using_pairs.is_empty() && !using_hit(&combined) {
                continue;
            }
            matched = true;
            rows.push(combined);
        }
        if !matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
            rows.push(null_extended(lr, right_width));
        }
    }
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        // Second pass over the right side: rows that matched no left
        // row null-extend LEFTWARDS (prefix columns NULL, right row
        // verbatim). Match flags are recomputed -- nested loops make
        // OUTER joins quadratic, the accepted v1 join cost.
        let mut seen = vec![false; r.rows.len()];
        for lr in &l.rows {
            for (ri, rr) in r.rows.iter().enumerate() {
                if seen[ri] {
                    continue;
                }
                let mut combined = lr.clone();
                combined.extend_from_slice(rr);
                let mut hit = match on {
                    Some(c) => truthy(&eval(c, &scope, &combined)?)?,
                    None => true,
                };
                if hit && !using_pairs.is_empty() {
                    hit = using_hit(&combined);
                }
                if hit {
                    seen[ri] = true;
                }
            }
        }
        for (ri, rr) in r.rows.iter().enumerate() {
            if !seen[ri] {
                let mut row = vec![Value::Null; left_width];
                row.extend_from_slice(rr);
                rows.push(row);
            }
        }
    }
    Ok(Source { scope, rows })
}

/// One NULL-padded copy of `row` for an unmatched OUTER side.
fn null_extended(row: &[Value], width: usize) -> Vec<Value> {
    let mut out = row.to_vec();
    out.extend(std::iter::repeat_n(Value::Null, width));
    out
}

/// `(left_cell, right_cell)` offsets of each USING column inside the
/// COMBINED row: every named column must resolve exactly once on each
/// side (ambiguity and unknown columns surface before any row work).
fn resolve_using(
    using: &[String],
    l: &FromScope,
    r: &FromScope,
    right_offset: usize,
) -> SqlResult<Vec<(usize, usize)>> {
    let mut pairs = Vec::with_capacity(using.len());
    for name in using {
        let lh: Vec<usize> = l
            .sides
            .iter()
            .filter_map(|s| {
                s.columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(name))
                    .map(|p| s.offset + p)
            })
            .collect();
        let rh: Vec<usize> = r
            .sides
            .iter()
            .filter_map(|s| {
                s.columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(name))
                    .map(|p| s.offset + p)
            })
            .collect();
        match (lh.as_slice(), rh.as_slice()) {
            ([li], [ri]) => pairs.push((*li, *ri + right_offset)),
            _ => {
                return Err(SqlError::new(
                    ErrorCode::BadField,
                    format!(
                        "USING column '{name}' must resolve exactly once on each side of the join"
                    ),
                ))
            }
        }
    }
    Ok(pairs)
}

/// The FROM-scope side of one plain table reference.
pub fn table_side(schema: &TableSchema, alias: &Option<String>) -> ScopeSide {
    // The DUP model's "pk" is recorded metadata, not a dedup key (see
    // the build_schema comment in ddl.rs), so it is no wire PRI_KEY.
    let key_pos = if schema.key_model == KeyModel::Duplicate {
        Vec::new()
    } else {
        schema.pk_indices()
    };
    ScopeSide {
        qualifier: alias.clone().unwrap_or_else(|| schema.name.clone()),
        table: schema.name.clone(),
        columns: schema.columns.iter().map(|c| c.name.clone()).collect(),
        types: schema.columns.iter().map(|c| c.sql_type).collect(),
        nullable: schema.columns.iter().map(|c| c.nullable).collect(),
        key_pos,
        offset: 0,
    }
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
