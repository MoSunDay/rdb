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
use super::range_scan::{encode_bound_val, execute_index_scan, IndexScanSpec, ScanResult};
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
                d.predicate
                    .as_deref()
                    .is_none_or(|p| partial::predicate_implied_by(schema, alias, p, &conjuncts))
            })
            .collect(),
    };

    let mut best: Option<(i32, Path)> = None;
    for def in candidates {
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

    if eq_matched < cols.len() {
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
            let spec = IndexScanSpec {
                eq_prefix: pfx,
                range_lo: None,
                range_hi: None,
                like_prefix: None,
                range_col_asc: col.asc,
                reverse: false,
                limit: None,
                covering,
            };
            match execute_index_scan(store, schema, def, &spec).ok()? {
                ScanResult::Pks(pks) => all_pks.extend(pks),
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
        let spec = IndexScanSpec {
            eq_prefix,
            range_lo,
            range_hi,
            like_prefix,
            range_col_asc,
            reverse,
            limit: early_limit,
            covering,
        };
        match execute_index_scan(store, schema, def, &spec).ok()? {
            ScanResult::CoveringRows(rows) => {
                if !forced && early_limit.is_none() && rows.len() > MAX_INDEX_PKS {
                    return None;
                }
                Path::CoveringIndexScan { index: meta, rows }
            }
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
    }];
    let forward_aligned = q.order_by.is_empty()
        || match_order_direction(schema, alias, q, &pk_order_col) == Some(false);
    let limit = if forward_aligned && covered.len() == conjuncts.len() {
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
