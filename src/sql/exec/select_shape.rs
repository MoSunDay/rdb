//! SELECT projection metadata, result-type inference, and ORDER BY shaping (14-4).

use crate::sql::exec::expr::{cmp_values, eval};
use crate::sql::exec::render;
use crate::sql::exec::scan::FromScope;
use crate::sql::exec::ColMeta;
use crate::sql::parse::ast::{
    AggFunc, BinOp, CorrelatedKind, CorrelatedOut, Expr, OrderKey, SelectItem,
};
use crate::sql::parse::error::SqlResult;
use crate::sql::storage::schema::{SqlType, Value};

/// Expand the select list into (expr, metadata) pairs; `*` becomes
/// every column of the FROM scope, in side order.
pub(super) fn expand_items(items: &[SelectItem], scope: &FromScope) -> SqlResult<Vec<(Expr, ColMeta)>> {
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
pub(super) fn output_name(expr: &Expr, alias: &Option<String>, scope: &FromScope) -> (String, String) {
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
pub(super) fn result_type(e: &Expr, scope: &FromScope) -> SqlType {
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

