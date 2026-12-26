//! Hash & nested-loop join execution split from `sql::exec::scan` (`16-4`).

use super::*;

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

