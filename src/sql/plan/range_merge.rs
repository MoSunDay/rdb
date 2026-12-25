//! Expression-index normalization, PK range-bound extraction, and count-via-index planning (14-4).

use std::collections::{BTreeSet, HashSet};

use crate::sql::index::partial;
use crate::sql::parse::ast::{Expr, IndexHint, Query};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::{IndexColDef, IndexDef, TableSchema, Value};
use crate::store::Store;

use super::bounds::{extract_bounds, where_fully_covered};
use super::range_scan::{count_index_scan, encode_bound_val, IndexScanSpec};
use super::collect_conjuncts;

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
