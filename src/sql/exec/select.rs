//! SELECT pipeline: scan -> join -> filter -> group/aggregate -> having
//! -> project -> distinct -> order -> limit/offset.
//!
//! The algebra lives in pure functions over a [`scan::Source`]; `run`
//! only supplies the snapshot timestamp and the catalog-backed source,
//! so everything below `execute_query` is unit-testable without any
//! storage. Aggregate evaluation lives in `agg.rs`, EXPLAIN rendering
//! in `render.rs`.

use crate::sql::dist::gather;
use crate::sql::exec::agg::{eval_in_group, has_agg, Unit};
use crate::sql::exec::expr::{cmp_values, eval, truthy, ColumnScope};
use crate::sql::exec::relation::CteScope;
use crate::sql::exec::render;
use crate::sql::exec::scan::{self, FromScope, Source};
use crate::sql::exec::subquery::SubqCtx;
use crate::sql::exec::vector_ann;
use crate::sql::exec::vector_knn;
use crate::sql::exec::{ColMeta, ExecOutcome, SqlSession};
use crate::sql::parse::ast::{
    AggFunc, BinOp, CorrelatedKind, CorrelatedOut, Expr, OrderKey, Query, SelectItem, Statement,
    TableRef,
};
use crate::sql::parse::error::SqlResult;
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::plan;
use crate::sql::storage::schema::{SqlType, Value};
use crate::sql::tx::latch;
use crate::sql::tx::Txn;
use crate::state::Shared;

/// Execute a SELECT as a snapshot read. Autocommit reads run at the
/// oracle's `now()`; inside a transaction the read is pinned to the
/// txn's `read_ts` and merged with its staged writes.
pub async fn run(
    shared: &Shared,
    sess: &SqlSession,
    q: Query,
) -> SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)> {
    let (read_ts, txn) = match sess.txn.as_ref() {
        Some(t) => (t.read_ts, Some(t)),
        None => {
            // Autocommit read point: fold the raft cursor frontier
            // before sampling `now()`, same as BEGIN / the write path
            // -- otherwise a just-committed write stays invisible to a
            // cross-connection read for up to one refill tick + FSM
            // lag. In-txn reads keep the ts pinned at BEGIN.
            shared.sql_ts.sync_cursor_frontier();
            (shared.sql_ts.now(), None)
        }
    };
    let ctes = CteScope::default();
    run_at(shared, read_ts, txn, &q, &ctes).await
}

/// Scope-aware select core shared with the compound path: CTE names
/// resolve before the catalog, and the snapshot is the caller's (a
/// compound's operands all read at the same timestamp).
pub async fn run_at(
    shared: &Shared,
    read_ts: u64,
    txn: Option<&Txn>,
    q: &Query,
    ctes: &CteScope,
) -> SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)> {
    // Locking reads (FOR UPDATE / FOR SHARE) latch matched rows in
    // this process only -- a cluster gather cannot hold latches on
    // remote bands, so those topologies veto the statement loudly.
    // CTE / derived sides are local relations, never gatherable.
    if q.lock.is_some() && gather::headline(shared, &q.from).is_some() {
        return Err(latch::cluster_veto());
    }
    let from_shadowed = matches!(&q.from, TableRef::Table { name, .. } if ctes.lookup(name).is_some());
    let clean_read = !from_shadowed
        && txn.is_none_or(|t| t.writes.is_empty() && t.staged_ddl.is_empty() && t.staged_schemas.is_empty());
    if clean_read {
        if let Some(res) = crate::sql::exec::select_fast::try_fast_select(shared, read_ts, txn.is_none(), q) {
            return res;
        }
        if let Some(res) = crate::sql::exec::select_count::try_fast_count(shared, read_ts, txn.is_none(), q) {
            return res;
        }
    }
    // Hoist subqueries (scalar -> literal, IN (SELECT ...) -> IN list)
    // before anything downstream sees the tree: the filter feeds the
    // planner pushdown, projection/order eval, and the latch matcher.
    let subq = SubqCtx {
        shared,
        read_ts,
        txn,
        ctes,
        outer: None,
    };
    let rewritten: std::borrow::Cow<'_, Query> =
        if crate::sql::exec::correlated::has_subquery_node(q) || from_has_subquery(&q.from) {
            std::borrow::Cow::Owned(crate::sql::exec::subquery::rewrite_query(q, &subq).await?)
        } else {
            std::borrow::Cow::Borrowed(q)
        };
    // ANN hook: a vector-index-backed KNN shape builds its source
    // from index candidates instead of scanning the table (approximate
    // recall, 02 doc §4.3); everything the probe declines falls
    // through to the exact paths below unchanged.
    let src = match vector_ann::ann_source(shared, &rewritten, read_ts, txn.is_some()) {
        Some(src) => src,
        None => gather::materialize_query(shared, &rewritten, read_ts, txn, ctes).await?,
    };
    // Correlated subqueries deferred by the rewrite above bind here,
    // per distinct outer-row binding (no cost when none deferred).
    let bound = crate::sql::exec::correlated::bind_query(&rewritten, &src, &subq).await?;
    let q: &Query = &bound;
    // ---- locking-read hook (isolated block; nothing below changes) ----
    // Explicit txn: latches carry the txn's id and release at COMMIT /
    // ROLLBACK (or ROLLBACK TO, keeping pre-savepoint ones). Autocommit:
    // an ephemeral owner releases at statement end, so the statement is
    // a plain read that only fails fast on live conflicts.
    let stmt_scope: Option<u64> = match (q.lock, txn) {
        (Some(lock), Some(t)) => {
            latch::lock_matched(shared, &src, q.filter.as_ref(), lock, t.id)?;
            None
        }
        (Some(lock), None) => {
            let id = latch::next_owner_id();
            latch::lock_matched(shared, &src, q.filter.as_ref(), lock, id)?;
            Some(id)
        }
        (None, _) => None,
    };
    let out = execute_query(q, &src);
    if let Some(id) = stmt_scope {
        latch::release_owner(id);
    }
    out
}

/// EXPLAIN: render a plan rowset (see `render.rs`). The headline
/// carries the scatter-gather banner plus a SeqScan line in cluster
/// mode (indexes only cover the owning band, so the planner is not
/// consulted), else the planner's IndexScan verdict; everything below
/// the headline is pure IR.
pub fn explain(shared: &Shared, stmt: &Statement) -> SqlResult<ExecOutcome> {
    let headline = match stmt {
        Statement::Select(q) => headline_lines(shared, q),
        _ => Vec::new(),
    };
    render::explain(stmt, headline)
}

/// EXPLAIN headline lines for a SELECT. Gatherable FROMs read
/// scatter-gather: the banner rides ABOVE the plain SeqScan line
/// (bands are scanned, per node, exactly as a local SeqScan would).
fn headline_lines(shared: &Shared, q: &Query) -> Vec<String> {
    // The exact-KNN collector replaces the scan verdict line: same
    // rows read, but the sort is a bounded top-k heap. The
    // scatter-gather banner (if any) still rides on top.
    if let Some(line) = vector_knn::explain_line(q) {
        let mut out = gather::headline(shared, &q.from)
            .into_iter()
            .collect::<Vec<_>>();
        out.push(line);
        return out;
    }
    if let Some(banner) = gather::headline(shared, &q.from) {
        return vec![banner, format!("SeqScan {}", render::from_display(&q.from))];
    }
    access_line(shared, q).into_iter().collect()
}

/// Planner verdict for the EXPLAIN headline: `IndexScan <idx> -> N pks`
/// when the query would read through an index, else the plain SeqScan
/// line. Planning here is exactly what `scan::materialize` will do, so
/// the explained plan and the executed plan cannot drift.
fn access_line(shared: &Shared, q: &Query) -> Option<String> {
    let TableRef::Table {
        name,
        alias,
        index_hint,
    } = &q.from
    else {
        return None; // joins always plan as SeqScan
    };
    let schema = crate::sql::storage::catalog::lookup(shared, name)
        .ok()
        .flatten()?;
    match plan::plan_query(
        &shared.store,
        &schema,
        alias.as_deref(),
        q,
        index_hint,
        true,
    )
    .ok()?
    {
        plan::Path::CoveringIndexScan { index, rows } => Some(format!(
            "CoveringIndexScan {} -> {} rows",
            index.name,
            rows.len()
        )),
        plan::Path::IndexLookup { index, pks, .. } => {
            Some(format!("IndexScan {} -> {} pks", index.name, pks.len()))
        }
        plan::Path::PkLookup { pks } => Some(format!("PkLookup {name} -> {} pks", pks.len())),
        plan::Path::PkRange { limit, .. } => Some(format!("PkRange {name} (limit={limit:?})")),
        plan::Path::SeqScan => None,
    }
}

/// The whole query over a materialized source. Pure.
pub fn execute_query(q: &Query, src: &Source) -> SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)> {
    let scope = &src.scope;
    // GROUP BY may reference select aliases; resolve them against the
    // FROM scope BEFORE validation (the raw key holds a name check_expr
    // would reject as an unknown column).
    let group_keys = group_keys_resolving_aliases(q, scope);
    validate_refs(q, scope, &group_keys)?;

    let items = expand_items(&q.items, scope)?;

    // Exact-KNN fast path (D11): a recognized ORDER BY
    // DISTANCE(col, const, metric) LIMIT k runs one bounded top-k
    // pass over the rows instead of the full project+sort pipeline;
    // every other shape falls through to the generic path below.
    if let Some(out) = vector_knn::try_execute(q, src, &items)? {
        return Ok(out);
    }

    let rows = filter_rows(&src.rows, scope, q.filter.as_ref())?;

    let grouped = !group_keys.is_empty()
        || items.iter().any(|(e, _)| has_agg(e))
        || q.having.as_ref().is_some_and(has_agg)
        || q.order_by.iter().any(|k| has_agg(&k.expr));

    let take = match &q.limit {
        Some(l) => limit_u64(l)? as usize,
        None => usize::MAX,
    };
    let offset = limit_u64(&q.offset)? as usize;

    let mut pairs: Vec<(Vec<Value>, Vec<Value>)> = if grouped {
        let mut groups = group_by_keys(rows, scope, &group_keys)?;
        if group_keys.is_empty() && groups.is_empty() {
            // Aggregates without GROUP BY run as ONE global group, even
            // over zero rows: COUNT(*) = 0, SUM/MIN/... = NULL.
            groups.push(Vec::new());
        }
        let null_row = vec![Value::Null; scope.row_width()];
        let mut units: Vec<Unit> = groups
            .into_iter()
            .map(|g| Unit {
                rep: g.first().cloned().unwrap_or_else(|| null_row.clone()),
                rows: g,
            })
            .collect();
        if let Some(h) = &q.having {
            let mut kept = Vec::with_capacity(units.len());
            for u in units {
                if truthy(&eval_in_group(h, scope, &u)?)? {
                    kept.push(u);
                }
            }
            units = kept;
        }
        let mut out = Vec::with_capacity(units.len());
        for u in &units {
            let mut projected = Vec::with_capacity(items.len());
            for (e, _) in &items {
                projected.push(eval_in_group(e, scope, u)?);
            }
            let mut order_vals = Vec::with_capacity(q.order_by.len());
            for k in &q.order_by {
                let v = if let Some(idx) = match_select_alias(&k.expr, &items, scope) {
                    projected[idx].clone()
                } else {
                    eval_in_group(&k.expr, scope, u)?
                };
                order_vals.push(v);
            }
            out.push((order_vals, projected));
        }
        out
    } else {
        // T01 zero-clone fast path: evaluate directly over `&[Value]` with no `Unit` wrapper.
        if q.having.is_none() && q.order_by.is_empty() && !q.distinct {
            let mut out = Vec::with_capacity(rows.len().saturating_sub(offset).min(take));
            for r in rows.iter().skip(offset).take(take) {
                let mut projected = Vec::with_capacity(items.len());
                for (e, _) in &items {
                    projected.push(eval(e, scope, r)?);
                }
                out.push(projected);
            }
            let columns = items.into_iter().map(|(_, m)| m).collect();
            return Ok((columns, out));
        }
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            if let Some(h) = &q.having {
                if !truthy(&eval(h, scope, r)?)? {
                    continue;
                }
            }
            let mut projected = Vec::with_capacity(items.len());
            for (e, _) in &items {
                projected.push(eval(e, scope, r)?);
            }
            let mut order_vals = Vec::with_capacity(q.order_by.len());
            for k in &q.order_by {
                let v = if let Some(idx) = match_select_alias(&k.expr, &items, scope) {
                    projected[idx].clone()
                } else {
                    eval(&k.expr, scope, r)?
                };
                order_vals.push(v);
            }
            out.push((order_vals, projected));
        }
        out
    };

    if q.distinct {
        crate::sql::exec::topn::dedupe_pairs_hash(&mut pairs);
    }

    let bound = offset.saturating_add(take).min(pairs.len());
    let ordered = if q.limit.is_some() && !q.order_by.is_empty() {
        crate::sql::exec::topn::top_n_pairs(pairs, &q.order_by, bound)
    } else {
        sort_pairs(&mut pairs, &q.order_by);
        pairs
    };
    let rows = ordered
        .into_iter()
        .skip(offset)
        .take(take)
        .map(|(_, r)| r)
        .collect();
    let columns = items.into_iter().map(|(_, m)| m).collect();
    Ok((columns, rows))
}

/// GROUP BY keys with select-list aliases resolved: MySQL lets GROUP
/// BY reference an output alias, but only when the bare name is NOT a
/// FROM column -- the column wins on a collision (the reverse of ORDER
/// BY's alias-first rule, which parse-time substitution bakes in).
/// Resolving here is what makes that precedence possible: the FROM
/// scope only exists at execution. A name that is neither column nor
/// alias stays untouched so check_expr reports it precisely.
fn group_keys_resolving_aliases(q: &Query, scope: &FromScope) -> Vec<Expr> {
    q.group_by
        .iter()
        .map(|k| match k {
            Expr::Col { table: None, name } if !is_scope_column(scope, name) => {
                alias_projection(&q.items, name).map_or_else(|| k.clone(), |e| e.clone())
            }
            _ => k.clone(),
        })
        .collect()
}

/// Whether any FROM side holds `name` (bare, case-insensitive). An
/// ambiguous name counts too: it stays a column reference for
/// check_expr to report instead of silently falling back to an alias.
fn is_scope_column(scope: &FromScope, name: &str) -> bool {
    scope
        .sides
        .iter()
        .any(|s| s.columns.iter().any(|c| c.eq_ignore_ascii_case(name)))
}

/// The projected expression behind a select alias (first wins on
/// duplicates, mirroring the ORDER BY alias resolver's rule).
fn alias_projection<'a>(items: &'a [SelectItem], name: &str) -> Option<&'a Expr> {
    items.iter().find_map(|i| match i {
        SelectItem::Expr {
            alias: Some(a),
            expr,
            ..
        } if a.eq_ignore_ascii_case(name) => Some(expr),
        _ => None,
    })
}

/// Fail fast on unknown/ambiguous column references before evaluation.
fn validate_refs(q: &Query, scope: &FromScope, group_keys: &[Expr]) -> SqlResult<()> {
    if let Some(f) = &q.filter {
        scan::check_expr(f, scope)?;
    }
    for g in group_keys {
        scan::check_expr(g, scope)?;
    }
    if let Some(h) = &q.having {
        scan::check_expr(h, scope)?;
    }
    for k in &q.order_by {
        if is_deferred_select_alias(&k.expr, &q.items, scope) {
            continue;
        }
        scan::check_expr(&k.expr, scope)?;
    }
    for item in &q.items {
        if let SelectItem::Expr { expr, .. } = item {
            scan::check_expr(expr, scope)?;
        }
    }
    Ok(())
}

/// Keep rows whose WHERE evaluates true (NULL/Unknown excludes).
pub fn filter_rows(
    rows: &[Vec<Value>],
    scope: &FromScope,
    filter: Option<&Expr>,
) -> SqlResult<Vec<Vec<Value>>> {
    let Some(f) = filter else {
        return Ok(rows.to_vec());
    };
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        if truthy(&eval(f, scope, r)?)? {
            out.push(r.clone());
        }
    }
    Ok(out)
}

/// Group rows by evaluated group-by key values in O(N) via HashMap (03-1).
fn group_by_keys(
    rows: Vec<Vec<Value>>,
    scope: &FromScope,
    keys: &[Expr],
) -> SqlResult<Vec<Vec<Vec<Value>>>> {
    crate::sql::exec::topn::group_by_keys_hash(rows, scope, keys)
}

/// Expand the select list into (expr, metadata) pairs; `*` becomes
/// every column of the FROM scope, in side order.
fn expand_items(items: &[SelectItem], scope: &FromScope) -> SqlResult<Vec<(Expr, ColMeta)>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Wildcard => {
                for side in &scope.sides {
                    for (i, col) in side.columns.iter().enumerate() {
                        if col == "_rdb_rowid" {
                            continue;
                        }
                        out.push((
                            Expr::Col {
                                table: Some(side.qualifier.clone()),
                                name: col.clone(),
                            },
                            ColMeta {
                                table: side.qualifier.clone(),
                                name: col.clone(),
                                sql_type: side.types[i],
                                nullable: side.nullable[i],
                                primary: side.key_pos.contains(&i),
                            },
                        ));
                    }
                }
            }
            SelectItem::Expr { expr, alias } => {
                let (table, name) = output_name(expr, alias, scope);
                let (nullable, primary) = col_flags(expr, scope);
                out.push((
                    expr.clone(),
                    ColMeta {
                        table,
                        name,
                        sql_type: result_type(expr, scope),
                        nullable,
                        primary,
                    },
                ));
            }
        }
    }
    Ok(out)
}

/// Wire flags of a select-list item: a bare column reference inherits
/// its owning side's declared nullability / PRI_KEY; anything computed
/// is nullable and unkeyed. Resolution is already validated before this
/// runs, so misses fall back to the safe (nullable, unkeyed) default.
fn col_flags(e: &Expr, scope: &FromScope) -> (bool, bool) {
    let Expr::Col { table, name } = e else {
        return (true, false);
    };
    let Ok(idx) = scope.resolve_checked(table.as_deref(), name) else {
        return (true, false);
    };
    for side in &scope.sides {
        if idx >= side.offset && idx < side.offset + side.columns.len() {
            let i = idx - side.offset;
            return (side.nullable[i], side.key_pos.contains(&i));
        }
    }
    (true, false)
}

/// Output column naming: alias, else the column name (plain Col), else
/// the rendered expression. Table qualifier: the Col's own qualifier,
/// else the owning side's, else "" for computed columns.
fn output_name(expr: &Expr, alias: &Option<String>, scope: &FromScope) -> (String, String) {
    match expr {
        Expr::Col { table, name } => {
            let t = match table {
                Some(t) => t.clone(),
                None => scope
                    .sides
                    .iter()
                    .find(|s| s.columns.iter().any(|c| c.eq_ignore_ascii_case(name)))
                    .map(|s| s.qualifier.clone())
                    .unwrap_or_default(),
            };
            (t, alias.clone().unwrap_or_else(|| name.clone()))
        }
        other => (
            String::new(),
            alias.clone().unwrap_or_else(|| render::expr_display(other)),
        ),
    }
}

/// Best-effort static result type of an output expression.
fn result_type(e: &Expr, scope: &FromScope) -> SqlType {
    match e {
        Expr::Lit(v) => v.sql_type().unwrap_or(SqlType::VarChar),
        Expr::Subquery(_) | Expr::InSubquery { .. } => SqlType::VarChar, // rewritten pre-typing
        Expr::Exists { .. } | Expr::InHashSet { .. } => SqlType::Int,
        Expr::IndexedPlaceholder(_) => SqlType::VarChar, // boolean result column
        // Bound after rewrite; typed from the first pre-computed
        // scalar result, else the safe text default.
        Expr::Correlated { kind, cases, .. } => match kind {
            CorrelatedKind::Exists { .. } | CorrelatedKind::In { .. } => SqlType::Int,
            CorrelatedKind::Scalar => cases
                .iter()
                .find_map(|(_, out)| match out {
                    CorrelatedOut::Scalar(v) => Some(v.sql_type().unwrap_or(SqlType::VarChar)),
                    CorrelatedOut::Rows(_) => None,
                })
                .unwrap_or(SqlType::VarChar),
        },
        // VALUES(col) markers never appear in projections (parse-time
        // rejection); a defensive default keeps typing total.
        Expr::InsertValues(_) => SqlType::VarChar,

        Expr::Col { table, name } => scope
            .resolve_checked(table.as_deref(), name)
            .ok()
            .and_then(|idx| scope.type_at(idx))
            .unwrap_or(SqlType::VarChar),
        Expr::Agg { func, arg, .. } => match func {
            AggFunc::Count => SqlType::Int,
            // GROUP_CONCAT joins text with the separator -> a string
            // column regardless of the argument type.
            AggFunc::GroupConcat => SqlType::VarChar,
            // SUM keeps its integer width; a DECIMAL argument sums to
            // an exact decimal at the column scale (agg.rs decimal_sum)
            // and AVG divides at scale+4 (avg_values -> div_decimal
            // caps at MAX_DECIMAL_SCALE). Declaring DOUBLE here would
            // mislabel the wire column (SDK clients parse the exact
            // text cell as a float, e.g. mycli shows 0.6 for "0.60")
            // and the binary encoder rejects decimal cells on
            // non-NEWDECIMAL columns outright (conv.rs DecimalCell).
            AggFunc::Sum => match arg.as_deref().map(|a| result_type(a, scope)) {
                Some(SqlType::Int) => SqlType::Int,
                Some(SqlType::Decimal { scale, .. }) => SqlType::Decimal {
                    precision: crate::sql::storage::schema::MAX_DECIMAL_SCALE,
                    scale,
                },
                _ => SqlType::Double,
            },
            AggFunc::Avg => match arg.as_deref().map(|a| result_type(a, scope)) {
                Some(SqlType::Int) => SqlType::Decimal {
                    precision: crate::sql::storage::schema::MAX_DECIMAL_SCALE,
                    scale: 4,
                },
                Some(SqlType::Decimal { scale, .. }) => SqlType::Decimal {
                    precision: crate::sql::storage::schema::MAX_DECIMAL_SCALE,
                    scale: (scale + 4).min(crate::sql::storage::schema::MAX_DECIMAL_SCALE),
                },
                _ => SqlType::Double,
            },
            AggFunc::Min | AggFunc::Max => arg
                .as_deref()
                .map(|a| result_type(a, scope))
                .unwrap_or(SqlType::VarChar),
        },
        Expr::Neg(x) => result_type(x, scope),
        Expr::Not(_)
        | Expr::IsNull { .. }
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::Like { .. } => SqlType::Bool,
        // REGEXP answers 1/0 on the wire (MySQL LONGLONG).
        Expr::Regexp { .. } => SqlType::Int,
        // CASE types as its first THEN (the value path only ever
        // produces one branch's type per row); ELSE-only or empty
        // falls back to the string default.
        Expr::Case {
            branches,
            else_expr,
            ..
        } => branches
            .first()
            .map(|(_, t)| result_type(t, scope))
            .or_else(|| else_expr.as_deref().map(|e| result_type(e, scope)))
            .unwrap_or(SqlType::VarChar),
        Expr::Cast { to, .. } => cast_result_type(to),
        Expr::BinaryOp { left, op, right } => match op {
            BinOp::And
            | BinOp::Or
            | BinOp::LogicalXor
            | BinOp::Eq
            | BinOp::NullSafeEq
            | BinOp::NotEq
            | BinOp::Lt
            | BinOp::LtEq
            | BinOp::Gt
            | BinOp::GtEq => SqlType::Bool,
            // Bitwise ops are 64-bit unsigned on the Int domain.
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => SqlType::Int,
            _ => {
                let (lt, rt) = (result_type(left, scope), result_type(right, scope));
                if lt == SqlType::Double || rt == SqlType::Double {
                    SqlType::Double
                } else {
                    // Exact decimal arithmetic stays NEWDECIMAL: the
                    // value path (expr_decimal.rs) computes Add/Sub/Mod
                    // at the coarser scale, Mul at sa+sb, Div at sa+4
                    // -- mirroring those scales keeps SDK clients and
                    // the binary encoder on the decimal track instead
                    // of parsing exact text cells as ints/floats.
                    let dec_scale = |t: &SqlType| match t {
                        SqlType::Decimal { scale, .. } => Some(*scale),
                        _ => None,
                    };
                    let wide = crate::sql::storage::schema::MAX_DECIMAL_SCALE;
                    match (dec_scale(&lt), dec_scale(&rt)) {
                        (None, None) => SqlType::Int,
                        (Some(a), Some(b)) => SqlType::Decimal {
                            precision: wide,
                            scale: match op {
                                BinOp::Mul => a.saturating_add(b).min(wide),
                                BinOp::Div => a.saturating_add(4).min(wide),
                                _ => a.max(b),
                            },
                        },
                        (Some(a), None) | (None, Some(a)) => SqlType::Decimal {
                            precision: wide,
                            scale: match op {
                                BinOp::Div => a.saturating_add(4).min(wide),
                                _ => a,
                            },
                        },
                    }
                }
            }
        },
        // Scalar function result types live in the pure lookup table
        // (`func::meta`, shared with nothing else -- metadata only,
        // evaluation stays dynamic). Unknown names type as VarChar.
        Expr::Func { name, args } => {
            crate::sql::exec::func::meta::result_type(name, args, &|a| result_type(a, scope))
        }
        Expr::Placeholder => SqlType::VarChar, // unknown until bind
    }
}

/// Result-column type of a CAST target: integers stay Int, CHAR is a
/// string, DECIMAL reports the declared (precision, scale).
fn cast_result_type(to: &crate::sql::parse::ast::CastSpec) -> SqlType {
    use crate::sql::parse::ast::CastSpec;
    match to {
        CastSpec::Signed | CastSpec::Unsigned => SqlType::Int,
        CastSpec::Char(_) => SqlType::VarChar,
        CastSpec::Decimal { precision, scale } => SqlType::Decimal {
            precision: *precision,
            scale: *scale,
        },
        CastSpec::Real => SqlType::Double,
        CastSpec::Blob => SqlType::Blob,
    }
}

/// Stable sort by pre-evaluated order keys; NULLs sort smallest (first
/// ascending, last descending).
pub fn sort_pairs(pairs: &mut [(Vec<Value>, Vec<Value>)], keys: &[OrderKey]) {
    let cmp = order_cmp(keys);
    pairs.sort_by(|a, b| cmp(a, b));
}

/// Key-comparison closure shared by the full sort and the top-N
/// partition step (they must agree exactly or Nth-select would cut the
/// window on a different ordering than the sort produces).
/// Sort payload pair: (ordering keys, projected values).
type SortPair = (Vec<Value>, Vec<Value>);

fn order_cmp<'k>(keys: &'k [OrderKey]) -> impl Fn(&SortPair, &SortPair) -> std::cmp::Ordering + 'k {
    move |a, b| {
        for (i, k) in keys.iter().enumerate() {
            let ord = if k.asc {
                cmp_null_first(&a.0[i], &b.0[i])
            } else {
                cmp_null_first(&a.0[i], &b.0[i]).reverse()
            };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    }
}

/// SQL ordering with NULLs smallest; inhomogeneous pairs compare Equal.
pub fn cmp_null_first(l: &Value, r: &Value) -> std::cmp::Ordering {
    match (l, r) {
        (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
        (Value::Null, _) => std::cmp::Ordering::Less,
        (_, Value::Null) => std::cmp::Ordering::Greater,
        (a, b) => cmp_values(a, b).unwrap_or(std::cmp::Ordering::Equal),
    }
}

/// ORDER BY a row set (UPDATE/DELETE reuse this): evaluate the keys per
/// row, stable-sort, write the rows back in order.
pub fn order_rows(
    rows: &mut Vec<Vec<Value>>,
    keys: &[OrderKey],
    scope: &FromScope,
) -> SqlResult<()> {
    let mut pairs: Vec<(Vec<Value>, Vec<Value>)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut kv = Vec::with_capacity(keys.len());
        for k in keys {
            kv.push(eval(&k.expr, scope, &r)?);
        }
        pairs.push((kv, r));
    }
    sort_pairs(&mut pairs, keys);
    *rows = pairs.into_iter().map(|(_, r)| r).collect();
    Ok(())
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;

fn from_has_subquery(t: &TableRef) -> bool {
    match t {
        TableRef::Join {
            left, right, on, ..
        } => {
            on.as_ref()
                .is_some_and(crate::sql::exec::correlated::expr_has_subquery)
                || from_has_subquery(left)
                || from_has_subquery(right)
        }
        _ => false,
    }
}

fn is_deferred_select_alias(expr: &Expr, items: &[SelectItem], scope: &FromScope) -> bool {
    let Expr::Col { table: None, name } = expr else {
        return false;
    };
    if scope.resolve(None, name).is_some() {
        return false;
    }
    items.iter().any(
        |it| matches!(it, SelectItem::Expr { alias: Some(a), .. } if a.eq_ignore_ascii_case(name)),
    )
}

fn match_select_alias(expr: &Expr, items: &[(Expr, ColMeta)], scope: &FromScope) -> Option<usize> {
    let Expr::Col { table: None, name } = expr else {
        return None;
    };
    if scope.resolve(None, name).is_some() {
        return None;
    }
    items
        .iter()
        .position(|(_, meta)| meta.name.eq_ignore_ascii_case(name))
}
