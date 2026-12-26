//! Zero-materialization streaming `GROUP BY col, COUNT(*)` (Index-Only &
//! single-column projected) and projected scalar `AVG/SUM/MIN/MAX` (`13-2`).

use std::collections::HashMap;

use crate::sql::dist::gather;
use crate::sql::exec::ColMeta;
use crate::sql::index::{composite, keys};
use crate::sql::parse::ast::{AggFunc, Expr, OrderKey, Query, SelectItem, TableRef};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::storage::catalog;
use crate::sql::storage::codec::KIND_SQL_INDEX;
use crate::sql::storage::row;
use crate::sql::storage::row_proj::decode_version_projected;
use crate::sql::storage::schema::{IndexDef, SqlType, TableSchema, Value};
use crate::state::Shared;
use crate::store::{ops, Store};

pub(crate) type FastGroupOut = SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)>;

#[derive(Clone, Copy)]
enum CountArg {
    Star,
    GroupCol,
}

struct GroupCountPlan {
    schema: TableSchema,
    group_col_idx: usize,
    group_col_name: String,
    group_col_type: SqlType,
    group_nullable: bool,
    count_arg: CountArg,
    count_col_name: String,
    group_first: bool,
    metas: Vec<ColMeta>,
    order_by: Vec<OrderKey>,
    limit: Option<usize>,
    offset: usize,
}

fn col_matches_name(e: &Expr, target: &str, alias: Option<&str>, table: &str) -> bool {
    let Expr::Col { table: qt, name } = e else {
        return false;
    };
    if !name.eq_ignore_ascii_case(target) {
        return false;
    }
    match qt {
        None => true,
        Some(q) => {
            q.eq_ignore_ascii_case(table)
                || alias.is_some_and(|a| q.eq_ignore_ascii_case(a))
        }
    }
}

fn parse_group_count_plan(shared: &Shared, q: &Query) -> Option<GroupCountPlan> {
    if q.distinct || q.group_by.len() != 1 || q.having.is_some() || q.lock.is_some() || q.filter.is_some() || q.items.len() != 2 {
        return None;
    }
    let TableRef::Table { name, alias, index_hint } = &q.from else { return None; };
    if !matches!(index_hint, crate::sql::parse::ast::IndexHint::Auto)
        || gather::headline(shared, &q.from).is_some()
        || crate::sql::exec::sqlite_meta::is_meta_table(name)
    {
        return None;
    }
    let schema = catalog::lookup(shared, name).ok()??;
    if schema.engine.is_columnar() || !schema.ordered_native {
        return None;
    }
    let Expr::Col { table: gt, name: gname } = &q.group_by[0] else { return None; };
    if let Some(t) = gt {
        if !(t.eq_ignore_ascii_case(&schema.name)
            || alias.as_deref().is_some_and(|a| t.eq_ignore_ascii_case(a)))
        {
            return None;
        }
    }
    let group_col_idx = schema.column_index(gname)?;
    let gcol = &schema.columns[group_col_idx];

    let parse_item = |it: &SelectItem| -> Option<(bool, String, Option<CountArg>)> {
        let SelectItem::Expr { expr, alias: al } = it else {
            return None;
        };
        if col_matches_name(expr, &gcol.name, alias.as_deref(), &schema.name) {
            return Some((true, al.clone().unwrap_or_else(|| gcol.name.clone()), None));
        }
        if let Expr::Agg {
            func: AggFunc::Count,
            arg,
            distinct: false,
            ..
        } = expr
        {
            let carg = match arg.as_deref() {
                None => CountArg::Star,
                Some(Expr::Lit(v)) if !matches!(v, Value::Null) => CountArg::Star,
                Some(e) if col_matches_name(e, &gcol.name, alias.as_deref(), &schema.name) => {
                    CountArg::GroupCol
                }
                _ => return None,
            };
            let cname = al.clone().unwrap_or_else(|| {
                if arg.is_none() {
                    "COUNT(*)".to_string()
                } else {
                    crate::sql::exec::render::expr_display(expr)
                }
            });
            return Some((false, cname, Some(carg)));
        }
        None
    };

    let i0 = parse_item(&q.items[0])?;
    let i1 = parse_item(&q.items[1])?;
    if i0.0 == i1.0 {
        return None;
    }
    let (group_first, group_col_name, count_col_name, count_arg) = if i0.0 {
        (true, i0.1, i1.1, i1.2?)
    } else {
        (false, i1.1, i0.1, i0.2?)
    };

    let g_meta = ColMeta { table: alias.clone().unwrap_or_else(|| schema.name.clone()), name: group_col_name.clone(), sql_type: gcol.sql_type, nullable: gcol.nullable, primary: false };
    let c_meta = ColMeta { table: String::new(), name: count_col_name.clone(), sql_type: SqlType::Int, nullable: false, primary: false };
    let metas = if group_first {
        vec![g_meta, c_meta]
    } else {
        vec![c_meta, g_meta]
    };

    let limit = match &q.limit {
        Some(e) => Some(limit_u64(e).ok()? as usize),
        None => None,
    };
    let offset = limit_u64(&q.offset).ok()? as usize;

    Some(GroupCountPlan {
        group_col_type: gcol.sql_type,
        group_nullable: gcol.nullable,
        schema,
        group_col_idx,
        group_col_name,
        count_arg,
        count_col_name,
        group_first,
        metas,
        order_by: q.order_by.clone(),
        limit,
        offset,
    })
}

fn find_covering_group_index(schema: &TableSchema, col_idx: usize) -> Option<&IndexDef> {
    let col_name = &schema.columns[col_idx].name;
    schema.indexes.iter().find(|def| {
        if def.vector.is_some() || def.predicate.is_some() || def.unique {
            return false;
        }
        let cols = def.effective_columns();
        let Some(first) = cols.first() else { return false; };
        first.expr_sql.is_none() && first.name.eq_ignore_ascii_case(col_name)
    })
}

/// Attempt zero-decode Index-Only `GROUP BY col, COUNT(*)` (or single-col projected stream).
pub(crate) fn try_fast_group_count(
    shared: &Shared,
    read_ts: u64,
    is_autocommit: bool,
    q: &Query,
) -> Option<FastGroupOut> {
    let plan = parse_group_count_plan(shared, q)?;

    // Only apply simple ORDER BY (empty or ordering by one of the two output columns).
    if !plan.order_by.is_empty() {
        for ok in &plan.order_by {
            let Expr::Col { table: None, name } = &ok.expr else {
                return None;
            };
            if !(name.eq_ignore_ascii_case(&plan.group_col_name)
                || name.eq_ignore_ascii_case(&plan.count_col_name)
                || name.eq_ignore_ascii_case(&plan.schema.columns[plan.group_col_idx].name))
            {
                return None;
            }
        }
    }

    let groups_res = if is_autocommit && !plan.group_nullable {
        let idx_clean = find_covering_group_index(&plan.schema, plan.group_col_idx).filter(|d| {
            let cp = composite::index_ns_id(&plan.schema, d);
            !shared.sql_ts.is_index_dirty(&shared.store, plan.schema.id, cp)
        });
        if let Some(idx_def) = idx_clean {
            crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "index_lookup");
            scan_index_only_group_count(&shared.store, &plan.schema, idx_def, plan.group_col_type)
        } else {
            crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "seq_scan");
            scan_projected_group_count(&shared.store, &plan, read_ts)
        }
    } else {
        crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "seq_scan");
        scan_projected_group_count(&shared.store, &plan, read_ts)
    };

    let mut pairs = match groups_res {
        Ok(p) => p,
        Err(e) => return Some(Err(e)),
    };

    if !plan.order_by.is_empty() {
        pairs.sort_by(|a, b| {
            for ok in &plan.order_by {
                let Expr::Col { name, .. } = &ok.expr else {
                    continue;
                };
                let ord = if name.eq_ignore_ascii_case(&plan.count_col_name) {
                    a.1.cmp(&b.1)
                } else {
                    crate::sql::exec::expr::cmp_values(&a.0, &b.0)
                        .unwrap_or(std::cmp::Ordering::Equal)
                };
                let ord = if !ok.asc { ord.reverse() } else { ord };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
    }

    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(pairs.len());
    for (gval, cnt) in pairs
        .into_iter()
        .skip(plan.offset)
        .take(plan.limit.unwrap_or(usize::MAX))
    {
        if plan.group_first {
            rows.push(vec![gval, Value::Int(cnt)]);
        } else {
            rows.push(vec![Value::Int(cnt), gval]);
        }
    }
    Some(Ok((plan.metas, rows)))
}

/// Stream ONLY secondary index keys (zero table lookups, zero Value decode on repeated keys!).
fn scan_index_only_group_count(
    store: &Store,
    schema: &TableSchema,
    def: &IndexDef,
    col_type: SqlType,
) -> SqlResult<Vec<(Value, i64)>> {
    let col_pos = composite::index_ns_id(schema, def);
    let prefix = keys::index_prefix_for(schema, col_pos, KIND_SQL_INDEX);
    let pfx_len = prefix.len();
    let uses_comp = def.uses_composite_codec();
    let asc = def
        .effective_columns()
        .first()
        .map(|c| c.asc)
        .unwrap_or(true);

    let mut out: Vec<(Value, i64)> = Vec::new();
    let mut cur_raw: Vec<u8> = Vec::new();
    let mut cur_val: Option<Value> = None;
    let mut cur_cnt: i64 = 0;
    let mut scan_err: Option<SqlError> = None;

    ops::for_each_prefix(store, &[prefix], &mut |key, _val| {
        if key.len() <= pfx_len {
            return true;
        }
        let tail = &key[pfx_len..];
        // Fast path: raw prefix byte match skips decode_col_part / decode_key completely!
        if !cur_raw.is_empty() && tail.starts_with(&cur_raw) {
            cur_cnt += 1;
            return true;
        }
        let decoded = if uses_comp {
            composite::decode_col_part(tail, col_type, asc)
                .map(|(v, rest)| (v, tail.len() - rest.len()))
        } else {
            keys::split_tail(tail, col_type)
                .ok_or_else(|| "corrupt index tail".to_string())
                .and_then(|(col_b, _)| {
                    crate::sql::storage::codec::decode_key(col_b, col_type)
                        .map(|(v, _)| (v, col_b.len()))
                })
        };
        match decoded {
            Ok((val, consumed)) => {
                if let Some(prev) = cur_val.replace(val) {
                    out.push((prev, cur_cnt));
                }
                cur_raw.clear();
                cur_raw.extend_from_slice(&tail[..consumed]);
                cur_cnt = 1;
                true
            }
            Err(e) => {
                scan_err = Some(SqlError::from(e));
                false
            }
        }
    })
    .map_err(SqlError::from)?;

    if let Some(e) = scan_err {
        return Err(e);
    }
    if let Some(last) = cur_val {
        out.push((last, cur_cnt));
    }
    Ok(out)
}

fn scan_projected_group_count(
    store: &Store,
    plan: &GroupCountPlan,
    read_ts: u64,
) -> SqlResult<Vec<(Value, i64)>> {
    let prefix = crate::storage_port::keyspace::ordered_table_prefix(plan.schema.id);
    let mut mask = vec![false; plan.schema.columns.len()];
    mask[plan.group_col_idx] = true;

    let mut int_map: HashMap<i64, i64> = HashMap::new();
    let mut null_cnt: i64 = 0;
    let mut other_groups: Vec<(Value, i64)> = Vec::new();
    let is_int = matches!(plan.group_col_type, SqlType::Int);
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut scan_err: Option<SqlError> = None;

    ops::for_each_prefix(store, &[prefix], &mut |key, val| {
        let Some((tid, pk, ts)) = crate::storage_port::keyspace::parse_ordered_row_key_ref(key) else { return true; };
        if tid != plan.schema.id || ts > read_ts || row::is_prepared(val) {
            return true;
        }
        if have_pk && pk == last_pk.as_slice() {
            return true;
        }
        last_pk.clear();
        last_pk.extend_from_slice(pk);
        have_pk = true;
        if !val.first().copied().is_some_and(row::is_live_header) { return true; }
        match decode_version_projected(&plan.schema, val, &mask) {
            Ok((_, row_vals)) => {
                let gv = &row_vals[plan.group_col_idx];
                let inc = match (plan.count_arg, gv) {
                    (CountArg::GroupCol, Value::Null) => 0,
                    _ => 1,
                };
                if matches!(gv, Value::Null) {
                    null_cnt += inc;
                    if null_cnt == 0 && inc == 0 {
                        // Record presence of NULL group even when COUNT(col)=0
                        null_cnt = i64::MIN;
                    }
                } else if is_int {
                    if let Value::Int(n) = *gv {
                        *int_map.entry(n).or_insert(0) += inc;
                    }
                } else if let Some(slot) = other_groups.iter_mut().find(|(k, _)| k == gv) {
                    slot.1 += inc;
                } else {
                    other_groups.push((gv.clone(), inc));
                }
                true
            }
            Err(e) => {
                scan_err = Some(SqlError::from(e));
                false
            }
        }
    })
    .map_err(SqlError::from)?;
    if let Some(e) = scan_err {
        return Err(e);
    }

    let mut out = if is_int {
        int_map
            .into_iter()
            .map(|(k, c)| (Value::Int(k), c))
            .collect()
    } else {
        other_groups
    };
    if null_cnt == i64::MIN {
        out.push((Value::Null, 0));
    } else if null_cnt > 0 {
        out.push((Value::Null, null_cnt));
    }
    Ok(out)
}
