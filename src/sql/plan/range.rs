//! Left-prefix, range/LIKE pushdown, partial-index implication, `INDEXED BY`,
//! covering index scan, and `ORDER BY ... LIMIT` early-stop planner (03-1).

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::sql::index::partial;
use crate::sql::parse::ast::{Expr, IndexHint, Query};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{IndexColDef, IndexDef, TableSchema, Value};
use crate::store::Store;

use super::bounds::{
    compute_early_limit, extract_bounds, is_covering_query, match_order_direction,
    where_fully_covered, ColBounds,
};
use super::range_scan::{
    count_index_scan, encode_bound_val, execute_index_scan, IndexScanSpec, ScanResult,
};
use super::{collect_conjuncts, resolve_pk, IndexMeta, Path, MAX_INDEX_PKS};

/// Plan a single-table SELECT with full 03-1 composite/partial/range/covering/hint support.
pub fn plan_query(
    store: &Store,
    schema: &TableSchema,
    alias: Option<&str>,
    q: &Query,
    hint: &IndexHint,
    allow_covering: bool,
) -> SqlResult<Path> {
    if matches!(hint, IndexHint::NotIndexed) {
        return Ok(Path::SeqScan);
    }

    let mut conjuncts: Vec<&Expr> = Vec::new();
    if let Some(f) = &q.filter {
        collect_conjuncts(f, &mut conjuncts);
    }

    // Strict `INDEXED BY <name>` resolution & partial-index usability check (SQLite redline).
    let forced_index: Option<&IndexDef> = match hint {
        IndexHint::IndexedBy(idx_name) => {
            let def = schema
                .indexes
                .iter()
                .find(|d| d.vector.is_none() && d.name.eq_ignore_ascii_case(idx_name))
                .ok_or_else(|| {
                    SqlError::new(ErrorCode::BadField, format!("no such index: {idx_name}"))
                })?;
            if let Some(pred) = &def.predicate {
                if !partial::predicate_implied_by(schema, alias, pred, &conjuncts) {
                    return Err(SqlError::new(
                        ErrorCode::NotSupported,
                        format!("cannot use index: {idx_name}"),
                    ));
                }
            }
            Some(def)
        }
        IndexHint::Auto | IndexHint::NotIndexed => None,
    };

    if forced_index.is_none() {
        if let Some(pks) = resolve_pk(schema, alias, &conjuncts) {
            return Ok(Path::PkLookup { pks });
        }
    }

    let bounds = extract_bounds(schema, alias, &conjuncts);
    let candidates: Vec<&IndexDef> = match forced_index {
        Some(def) => vec![def],
        None => schema
            .indexes
            .iter()
            .filter(|d| d.vector.is_none())
            .filter(|d| {
                if d.unique && d.effective_columns().len() > 1 {
                    let all_non_null = d.effective_columns().iter().all(|c| {
                        c.expr_sql.is_none()
                            && schema.column_index(&c.name).is_some_and(|ci| {
                                bounds.get(&ci).is_some_and(|b| {
                                    b.eq.as_ref().is_some_and(|v| !matches!(v, Value::Null))
                                        || b.in_vals.as_ref().is_some_and(|vs| !vs.is_empty())
                                        || b.lower.is_some()
                                        || b.upper.is_some()
                                        || b.like_prefix.is_some()
                                })
                            })
                    });
                    if !all_non_null {
                        return false;
                    }
                }
                d.predicate
                    .as_deref()
                    .is_none_or(|p| partial::predicate_implied_by(schema, alias, p, &conjuncts))
            })
            .collect(),
    };

    let mut best: Option<(i32, Path)> = None;
    if forced_index.is_none() {
        if let Some(pk_range @ Path::PkRange { limit: Some(_), .. }) =
            try_plan_ordered_pk_range(schema, alias, q, &conjuncts, &bounds)
        {
            // Beats unordered secondary eq lookup (100), yields to composite/covering early-stop (>= 200).
            best = Some((180, pk_range));
        }
    }
    for def in candidates {
        // Skip single-eq non-covering secondary scans when an ordered PkRange with early LIMIT already leads.
        if best.as_ref().is_some_and(|(bs, _)| *bs >= 180)
            && forced_index.is_none()
            && !(allow_covering && def.uses_composite_codec() && is_covering_query(schema, q, def))
        {
            let cols = def.effective_columns();
            let first_order_ok =
                cols.len() >= 2 && match_order_direction(schema, alias, q, &cols[1..]).is_some();
            if !first_order_ok {
                continue;
            }
        }
        let Some((score, path)) = try_plan_index(
            store,
            schema,
            alias,
            q,
            def,
            &conjuncts,
            &bounds,
            forced_index.is_some(),
            allow_covering,
        ) else {
            continue;
        };
        if best.as_ref().is_none_or(|(bs, _)| score > *bs) {
            best = Some((score, path));
        }
    }

    if let Some((_, path)) = best {
        return Ok(path);
    }
    if let Some(def) = forced_index {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("cannot use index: {}", def.name),
        ));
    }
    if let Some(pk_range) = try_plan_ordered_pk_range(schema, alias, q, &conjuncts, &bounds) {
        return Ok(pk_range);
    }
    Ok(Path::SeqScan)
}

#[allow(clippy::too_many_arguments)]
fn try_plan_index(
    store: &Store,
    schema: &TableSchema,
    alias: Option<&str>,
    q: &Query,
    def: &IndexDef,
    conjuncts: &[&Expr],
    bounds: &HashMap<usize, ColBounds>,
    forced: bool,
    allow_covering: bool,
) -> Option<(i32, Path)> {
    let cols = def.effective_columns();
    let mut eq_prefix = Vec::new();
    let mut eq_matched = 0usize;
    let mut used_conjuncts: HashSet<usize> = HashSet::new();

    for col in &cols {
        if let Some(expr_sql) = &col.expr_sql {
            let Some((cidx, eq_val)) = match_expr_eq_conjunct(expr_sql, conjuncts, schema, alias)
            else {
                break;
            };
            if matches!(eq_val, Value::Null) && def.unique {
                return None;
            }
            eq_prefix.extend_from_slice(
                &crate::sql::index::composite::encode_col_part_for(col, eq_val).ok()?,
            );
            used_conjuncts.insert(cidx);
            eq_matched += 1;
            continue;
        }
        let cpos = schema.column_index(&col.name)?;
        let Some(cb) = bounds.get(&cpos) else {
            break;
        };
        let Some(eq_val) = &cb.eq else {
            break;
        };
        if matches!(eq_val, Value::Null) && (!def.uses_composite_codec() || def.unique) {
            return None;
        }
        eq_prefix.extend_from_slice(&encode_bound_val(def, col, eq_val).ok()?);
        used_conjuncts.extend(cb.conjuncts.iter().copied());
        eq_matched += 1;
    }

    let mut in_list: Option<(&IndexColDef, &Vec<Value>)> = None;
    let mut range_lo: Option<(Vec<u8>, bool)> = None;
    let mut range_hi: Option<(Vec<u8>, bool)> = None;
    let mut like_prefix: Option<String> = None;
    let mut range_col_asc = true;
    let mut has_range = false;

    if eq_matched < cols.len() && cols[eq_matched].expr_sql.is_none() {
        let col = &cols[eq_matched];
        let cpos = schema.column_index(&col.name)?;
        if let Some(cb) = bounds.get(&cpos) {
            if let Some(vals) = &cb.in_vals {
                in_list = Some((col, vals));
                used_conjuncts.extend(cb.conjuncts.iter().copied());
            } else if let Some(pfx) = &cb.like_prefix {
                like_prefix = Some(pfx.clone());
                range_col_asc = col.asc;
                has_range = true;
                used_conjuncts.extend(cb.conjuncts.iter().copied());
            } else if cb.lower.is_some() || cb.upper.is_some() {
                range_col_asc = col.asc;
                if let Some((v, inc)) = &cb.lower {
                    if matches!(v, Value::Null) {
                        return None;
                    }
                    range_lo = Some((encode_bound_val(def, col, v).ok()?, *inc));
                }
                if let Some((v, inc)) = &cb.upper {
                    if matches!(v, Value::Null) {
                        return None;
                    }
                    range_hi = Some((encode_bound_val(def, col, v).ok()?, *inc));
                }
                has_range = true;
                used_conjuncts.extend(cb.conjuncts.iter().copied());
            }
        }
    }

    let order_dir = match_order_direction(schema, alias, q, &cols[eq_matched..]);
    let all_where_covered = where_fully_covered(schema, alias, def, conjuncts, &used_conjuncts);
    let early_limit = if all_where_covered && order_dir.is_some() {
        compute_early_limit(q)
    } else {
        None
    };

    let partial_matched = def.predicate.is_some();
    let indexes_all_rows = (def.uses_composite_codec() && !def.unique)
        || schema
            .column_index(&cols[0].name)
            .is_some_and(|p| !schema.columns[p].nullable);
    if !forced
        && eq_matched == 0
        && in_list.is_none()
        && !has_range
        && (early_limit.is_none() || (!partial_matched && !indexes_all_rows))
    {
        return None;
    }

    let covering =
        allow_covering && def.uses_composite_codec() && is_covering_query(schema, q, def);
    let reverse = order_dir == Some(true);
    let meta = IndexMeta {
        name: def.name.clone(),
        column: def.column.clone(),
        col_pos: schema.column_index(&def.column).unwrap_or(0) as u32,
        unique: def.unique,
    };

    let path = if let Some((col, vals)) = in_list {
        let mut all_pks: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut all_rows: Vec<Vec<Value>> = Vec::new();
        let mut seen_vals: Vec<Vec<u8>> = Vec::new();
        for v in vals {
            if matches!(v, Value::Null) {
                continue;
            }
            let enc_v = encode_bound_val(def, col, v).ok()?;
            if seen_vals.contains(&enc_v) {
                continue;
            }
            seen_vals.push(enc_v.clone());
            let mut pfx = eq_prefix.clone();
            pfx.extend_from_slice(&enc_v);
            let rem_cap = if !forced && !covering {
                Some((MAX_INDEX_PKS + 1).saturating_sub(all_pks.len()))
            } else {
                None
            };
            let spec = IndexScanSpec {
                eq_prefix: pfx,
                range_lo: None,
                range_hi: None,
                like_prefix: None,
                range_col_asc: col.asc,
                reverse: false,
                limit: None,
                max_pks: rem_cap,
                covering,
            };
            match execute_index_scan(store, schema, def, &spec).ok()? {
                ScanResult::Pks(pks) => {
                    all_pks.extend(pks);
                    if !forced && !covering && all_pks.len() > MAX_INDEX_PKS {
                        return None;
                    }
                }
                ScanResult::CoveringRows(r) => all_rows.extend(r),
            }
        }
        if !forced && !covering && all_pks.len() > MAX_INDEX_PKS {
            return None;
        }
        if covering {
            Path::CoveringIndexScan {
                index: meta,
                rows: all_rows,
            }
        } else {
            Path::IndexLookup {
                index: meta,
                pks: all_pks.into_iter().collect(),
            }
        }
    } else {
        let max_pks = if !forced && !covering && early_limit.is_none() {
            Some(MAX_INDEX_PKS + 1)
        } else {
            None
        };
        let spec = IndexScanSpec {
            eq_prefix,
            range_lo,
            range_hi,
            like_prefix,
            range_col_asc,
            reverse,
            limit: early_limit,
            max_pks,
            covering,
        };
        match execute_index_scan(store, schema, def, &spec).ok()? {
            ScanResult::CoveringRows(rows) => Path::CoveringIndexScan { index: meta, rows },
            ScanResult::Pks(pks) => {
                if !forced && early_limit.is_none() && pks.len() > MAX_INDEX_PKS {
                    return None;
                }
                let deduped: Vec<Vec<u8>> = if early_limit.is_some() {
                    pks
                } else {
                    pks.into_iter()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect()
                };
                Path::IndexLookup {
                    index: meta,
                    pks: deduped,
                }
            }
        }
    };

    let mut score = (eq_matched as i32) * 100;
    if has_range || in_list.is_some() {
        score += 40;
    }
    if partial_matched {
        score += 50;
    }
    if early_limit.is_some() {
        score += 60;
    }
    if covering {
        score += 25;
    }
    if forced {
        score += 10_000;
    }
    Some((score, path))
}

fn try_plan_ordered_pk_range(
    schema: &TableSchema,
    alias: Option<&str>,
    q: &Query,
    conjuncts: &[&Expr],
    bounds: &HashMap<usize, ColBounds>,
) -> Option<Path> {
    if !schema.ordered_native || schema.pk.len() != 1 {
        return None;
    }
    let pk_col_idx = schema.column_index(&schema.pk[0])?;
    let pk_col = schema.columns.get(pk_col_idx)?;
    if !matches!(
        pk_col.sql_type,
        crate::sql::storage::schema::SqlType::Int
            | crate::sql::storage::schema::SqlType::Bool
            | crate::sql::storage::schema::SqlType::Date
            | crate::sql::storage::schema::SqlType::DateTime
            | crate::sql::storage::schema::SqlType::VarChar
            | crate::sql::storage::schema::SqlType::Blob
    ) {
        return None;
    }
    let cb = bounds.get(&pk_col_idx)?;
    if cb.lower.is_none() && cb.upper.is_none() {
        return None;
    }
    let tbl_pfx = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let lo_key = match &cb.lower {
        Some((v, inclusive)) => {
            let pk_bytes = crate::sql::storage::row::pk_encode(v).ok()?;
            let pfx = crate::sql::storage::row::version_prefix_for(schema, &pk_bytes);
            if *inclusive {
                pfx
            } else {
                crate::store::key_upper_bound(&pfx)?
            }
        }
        None => tbl_pfx.clone(),
    };
    let hi_key = match &cb.upper {
        Some((v, inclusive)) => {
            let pk_bytes = crate::sql::storage::row::pk_encode(v).ok()?;
            let pfx = crate::sql::storage::row::version_prefix_for(schema, &pk_bytes);
            if *inclusive {
                crate::store::key_upper_bound(&pfx)?
            } else {
                pfx
            }
        }
        None => crate::store::key_upper_bound(&tbl_pfx)?,
    };
    if !hi_key.is_empty() && lo_key >= hi_key {
        return Some(Path::PkLookup { pks: Vec::new() });
    }
    let covered: HashSet<usize> = cb.conjuncts.iter().copied().collect();
    let pk_order_col = [IndexColDef {
        name: pk_col.name.clone(),
        asc: true,
        expr_sql: None,
    }];
    let forward_aligned = q.order_by.is_empty()
        || match_order_direction(schema, alias, q, &pk_order_col) == Some(false);
    let has_subq = q
        .filter
        .as_ref()
        .is_some_and(crate::sql::exec::correlated::expr_has_subquery);
    let _ = (covered, conjuncts);
    let limit = if forward_aligned && !has_subq {
        compute_early_limit(q)
    } else {
        None
    };
    Some(Path::PkRange {
        lo_key,
        hi_key,
        limit,
    })
}

/// Normalize an expression string outside quoted literals so `json_extract(body, '$.x')`
/// matches `json_extract(t.body,'$.x')` cleanly.
pub(crate) fn normalize_expr_key(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut in_sq = false;
    for ch in sql.chars() {
        if ch == '\'' {
            in_sq = !in_sq;
            out.push(ch);
        } else if in_sq {
            out.push(ch);
        } else if !ch.is_ascii_whitespace() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn render_expr_unqualified(e: &Expr, table: &str, alias: Option<&str>) -> String {
    let raw = crate::sql::exec::render::expr_display(e);
    let mut s = raw;
    if let Some(a) = alias {
        s = s.replace(&format!("{a}."), "");
    }
    s = s.replace(&format!("{table}."), "");
    normalize_expr_key(&s)
}

pub(crate) fn match_expr_eq_conjunct<'a>(
    expr_sql: &str,
    conjuncts: &[&'a Expr],
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<(usize, &'a Value)> {
    let want = normalize_expr_key(expr_sql);
    for (idx, c) in conjuncts.iter().enumerate() {
        if let Expr::BinaryOp {
            op: crate::sql::parse::ast::BinOp::Eq,
            left,
            right,
        } = c
        {
            if let Expr::Lit(v) = right.as_ref() {
                if render_expr_unqualified(left, &schema.name, alias) == want {
                    return Some((idx, v));
                }
            }
            if let Expr::Lit(v) = left.as_ref() {
                if render_expr_unqualified(right, &schema.name, alias) == want {
                    return Some((idx, v));
                }
            }
        }
    }
    None
}

/// Compute bounded ordered-native PK range `[lo_key, hi_key)` for a filter,
/// returning `None` if no PK bound exists or the table is not `ordered_native`.
pub fn pk_range_bounds_for_filter(
    schema: &TableSchema,
    alias: Option<&str>,
    filter: &Expr,
) -> Option<(Vec<u8>, Vec<u8>)> {
    if !schema.ordered_native || schema.pk.len() != 1 {
        return None;
    }
    let pk_col_idx = schema.column_index(&schema.pk[0])?;
    let pk_col = schema.columns.get(pk_col_idx)?;
    if !matches!(
        pk_col.sql_type,
        crate::sql::storage::schema::SqlType::Int
            | crate::sql::storage::schema::SqlType::Bool
            | crate::sql::storage::schema::SqlType::Date
            | crate::sql::storage::schema::SqlType::DateTime
            | crate::sql::storage::schema::SqlType::VarChar
            | crate::sql::storage::schema::SqlType::Blob
    ) {
        return None;
    }
    let mut conjuncts = Vec::new();
    collect_conjuncts(filter, &mut conjuncts);
    let bounds = extract_bounds(schema, alias, &conjuncts);
    let cb = bounds.get(&pk_col_idx)?;
    if cb.lower.is_none() && cb.upper.is_none() {
        return None;
    }
    let tbl_pfx = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
    let lo_key = match &cb.lower {
        Some((v, inclusive)) => {
            let pk_bytes = crate::sql::storage::row::pk_encode(v).ok()?;
            let pfx = crate::sql::storage::row::version_prefix_for(schema, &pk_bytes);
            if *inclusive {
                pfx
            } else {
                crate::store::key_upper_bound(&pfx)?
            }
        }
        None => tbl_pfx.clone(),
    };
    let hi_key = match &cb.upper {
        Some((v, inclusive)) => {
            let pk_bytes = crate::sql::storage::row::pk_encode(v).ok()?;
            let pfx = crate::sql::storage::row::version_prefix_for(schema, &pk_bytes);
            if *inclusive {
                crate::store::key_upper_bound(&pfx)?
            } else {
                pfx
            }
        }
        None => crate::store::key_upper_bound(&tbl_pfx)?,
    };
    Some((lo_key, hi_key))
}

/// Fast zero-decode `COUNT(*)` using any composite secondary index whose key
/// bounds fully cover `WHERE` (safe for autocommit reads).
pub fn try_count_via_index(
    store: &Store,
    schema: &TableSchema,
    alias: Option<&str>,
    q: &Query,
    hint: &IndexHint,
) -> SqlResult<Option<u64>> {
    if matches!(hint, IndexHint::NotIndexed) {
        return Ok(None);
    }
    let Some(f) = &q.filter else {
        return Ok(None);
    };
    let mut conjuncts: Vec<&Expr> = Vec::new();
    collect_conjuncts(f, &mut conjuncts);
    let bounds = extract_bounds(schema, alias, &conjuncts);

    let candidates: Vec<&IndexDef> = match hint {
        IndexHint::IndexedBy(idx_name) => {
            let def = schema
                .indexes
                .iter()
                .find(|d| d.vector.is_none() && d.name.eq_ignore_ascii_case(idx_name))
                .ok_or_else(|| {
                    SqlError::new(ErrorCode::BadField, format!("no such index: {idx_name}"))
                })?;
            vec![def]
        }
        IndexHint::Auto | IndexHint::NotIndexed => schema
            .indexes
            .iter()
            .filter(|d| d.vector.is_none() && d.uses_composite_codec())
            .collect(),
    };

    for def in candidates {
        if !def.uses_composite_codec() {
            continue;
        }
        if let Some(pred) = &def.predicate {
            if !partial::predicate_implied_by(schema, alias, pred, &conjuncts) {
                continue;
            }
        }
        let cols = def.effective_columns();
        if def.unique && cols.len() > 1 {
            continue;
        }
        let mut eq_prefix = Vec::new();
        let mut eq_matched = 0usize;
        let mut used: HashSet<usize> = HashSet::new();
        let mut null_eq = false;

        for col in &cols {
            if let Some(expr_sql) = &col.expr_sql {
                let Some((cidx, eq_val)) =
                    match_expr_eq_conjunct(expr_sql, &conjuncts, schema, alias)
                else {
                    break;
                };
                if matches!(eq_val, Value::Null) {
                    null_eq = true;
                    break;
                }
                let Ok(part) = crate::sql::index::composite::encode_col_part_for(col, eq_val)
                else {
                    break;
                };
                eq_prefix.extend_from_slice(&part);
                used.insert(cidx);
                eq_matched += 1;
                continue;
            }
            let Some(cpos) = schema.column_index(&col.name) else {
                break;
            };
            let Some(cb) = bounds.get(&cpos) else {
                break;
            };
            let Some(eq_val) = &cb.eq else {
                break;
            };
            if matches!(eq_val, Value::Null) {
                null_eq = true;
                break;
            }
            let Ok(part) = encode_bound_val(def, col, eq_val) else {
                break;
            };
            eq_prefix.extend_from_slice(&part);
            used.extend(cb.conjuncts.iter().copied());
            eq_matched += 1;
        }
        if null_eq {
            continue;
        }

        let mut in_list: Option<(&IndexColDef, &Vec<Value>)> = None;
        let mut range_lo: Option<(Vec<u8>, bool)> = None;
        let mut range_hi: Option<(Vec<u8>, bool)> = None;
        let mut like_prefix: Option<String> = None;
        let mut range_col_asc = true;
        let mut has_range = false;

        if eq_matched < cols.len() && cols[eq_matched].expr_sql.is_none() {
            let col = &cols[eq_matched];
            if let Some(cpos) = schema.column_index(&col.name) {
                if let Some(cb) = bounds.get(&cpos) {
                    if let Some(vals) = &cb.in_vals {
                        in_list = Some((col, vals));
                        used.extend(cb.conjuncts.iter().copied());
                    } else if let Some(pfx) = &cb.like_prefix {
                        like_prefix = Some(pfx.clone());
                        range_col_asc = col.asc;
                        has_range = true;
                        used.extend(cb.conjuncts.iter().copied());
                    } else if cb.lower.is_some() || cb.upper.is_some() {
                        range_col_asc = col.asc;
                        let mut bad = false;
                        if let Some((v, inc)) = &cb.lower {
                            if matches!(v, Value::Null) {
                                bad = true;
                            } else if let Ok(enc) = encode_bound_val(def, col, v) {
                                range_lo = Some((enc, *inc));
                            } else {
                                bad = true;
                            }
                        }
                        if !bad {
                            if let Some((v, inc)) = &cb.upper {
                                if matches!(v, Value::Null) {
                                    bad = true;
                                } else if let Ok(enc) = encode_bound_val(def, col, v) {
                                    range_hi = Some((enc, *inc));
                                } else {
                                    bad = true;
                                }
                            }
                        }
                        if !bad {
                            has_range = true;
                            used.extend(cb.conjuncts.iter().copied());
                        }
                    }
                }
            }
        }

        if (eq_matched == 0 && in_list.is_none() && !has_range)
            || !where_fully_covered(schema, alias, def, &conjuncts, &used)
        {
            continue;
        }

        if let Some((in_col, vals)) = in_list {
            let mut seen = BTreeSet::new();
            let mut total = 0u64;
            for v in vals {
                if matches!(v, Value::Null) {
                    continue;
                }
                let Ok(part) = encode_bound_val(def, in_col, v) else {
                    total = 0;
                    seen.clear();
                    break;
                };
                if !seen.insert(part.clone()) {
                    continue;
                }
                let mut pfx = eq_prefix.clone();
                pfx.extend_from_slice(&part);
                let spec = IndexScanSpec {
                    eq_prefix: pfx,
                    range_lo: None,
                    range_hi: None,
                    like_prefix: None,
                    range_col_asc: true,
                    reverse: false,
                    limit: None,
                    max_pks: None,
                    covering: false,
                };
                total += count_index_scan(store, schema, def, &spec).map_err(SqlError::from)?;
            }
            return Ok(Some(total));
        }

        let spec = IndexScanSpec {
            eq_prefix,
            range_lo,
            range_hi,
            like_prefix,
            range_col_asc,
            reverse: false,
            limit: None,
            max_pks: None,
            covering: false,
        };
        let cnt = count_index_scan(store, schema, def, &spec).map_err(SqlError::from)?;
        return Ok(Some(cnt));
    }
    Ok(None)
}
