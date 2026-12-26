//! O(N) Hash `GROUP BY`, O(N) `DISTINCT`, and streaming Top-N heap sort (03-1).
//!
//! Replaces the O(N * G) linear scan in `select.rs::group_by_keys` and provides
//! bounded-memory O(N log K) Top-N selection for `ORDER BY ... LIMIT K`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::sql::exec::expr::{cmp_values, eval};
use crate::sql::exec::scan::FromScope;
use crate::sql::parse::ast::{Expr, OrderKey};
use crate::sql::parse::error::SqlResult;
use crate::sql::storage::schema::Value;

/// Canonical hashable representation of a SQL [`Value`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HashVal {
    Null,
    Bool(bool),
    Int(i64),
    /// IEEE-754 bits with `-0.0` normalized to `+0.0` and `NaN` canonicalized.
    Double(u64),
    Decimal(i128, u8),
    Date(i64),
    DateTime(i64),
    Str(String),
    Bytes(Vec<u8>),
    Vector(Vec<u32>),
}

/// Convert a [`Value`] into a canonical [`HashVal`].
pub fn hash_val(v: &Value) -> HashVal {
    match v {
        Value::Null => HashVal::Null,
        Value::Bool(b) => HashVal::Bool(*b),
        Value::Int(i) => HashVal::Int(*i),
        Value::Double(d) => {
            let bits = if d.is_nan() {
                f64::NAN.to_bits()
            } else if *d == 0.0 {
                0.0f64.to_bits()
            } else {
                d.to_bits()
            };
            HashVal::Double(bits)
        }
        Value::Decimal(m, s) => HashVal::Decimal(*m, *s),
        Value::Date(d) => HashVal::Date(*d),
        Value::DateTime(dt) => HashVal::DateTime(*dt),
        Value::Str(s) => HashVal::Str(s.clone()),
        Value::Bytes(b) => HashVal::Bytes(b.clone()),
        Value::Vector(vs) => HashVal::Vector(vs.iter().map(|f| f.to_bits()).collect()),
    }
}

/// Group rows in O(N) via `HashMap`, preserving exact first-appearance group order
/// and grouping `NULL`s together.
pub fn group_by_keys_hash(
    rows: Vec<Vec<Value>>,
    scope: &FromScope,
    keys: &[Expr],
) -> SqlResult<Vec<Vec<Vec<Value>>>> {
    if keys.is_empty() {
        return Ok(if rows.is_empty() {
            Vec::new()
        } else {
            vec![rows]
        });
    }
    let mut index: HashMap<Vec<HashVal>, usize> = HashMap::with_capacity(rows.len().min(4096));
    let mut groups: Vec<Vec<Vec<Value>>> = Vec::new();
    for row in rows {
        let mut hkey = Vec::with_capacity(keys.len());
        for k in keys {
            hkey.push(hash_val(&eval(k, scope, &row)?));
        }
        if let Some(&slot) = index.get(&hkey) {
            groups[slot].push(row);
        } else {
            let slot = groups.len();
            index.insert(hkey, slot);
            groups.push(vec![row]);
        }
    }
    Ok(groups)
}

/// Deduplicate projected rows in O(N) via `HashSet`, preserving first-seen order.
pub fn dedupe_pairs_hash(pairs: &mut Vec<(Vec<Value>, Vec<Value>)>) {
    let mut seen: HashSet<Vec<HashVal>> = HashSet::with_capacity(pairs.len());
    pairs.retain(|(_, projected)| {
        let key: Vec<HashVal> = projected.iter().map(hash_val).collect();
        seen.insert(key)
    });
}

/// Compare two `(order_keys, projected_row)` pairs according to `order_by`.
pub fn cmp_order_pairs(
    order_by: &[OrderKey],
    a: &(Vec<Value>, Vec<Value>),
    b: &(Vec<Value>, Vec<Value>),
) -> Ordering {
    for (i, key) in order_by.iter().enumerate() {
        let o = cmp_values(&a.0[i], &b.0[i]).unwrap_or(Ordering::Equal);
        let directed = if key.asc { o } else { o.reverse() };
        if directed != Ordering::Equal {
            return directed;
        }
    }
    Ordering::Equal
}

struct HeapItem<'a> {
    pair: (Vec<Value>, Vec<Value>),
    order_by: &'a [OrderKey],
}

impl PartialEq for HeapItem<'_> {
    fn eq(&self, other: &Self) -> bool {
        cmp_order_pairs(self.order_by, &self.pair, &other.pair) == Ordering::Equal
    }
}

impl Eq for HeapItem<'_> {}

impl PartialOrd for HeapItem<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_order_pairs(self.order_by, &self.pair, &other.pair)
    }
}

/// Bounded streaming Top-N sort for `ORDER BY ... LIMIT/OFFSET`:
/// - `bound == 0`: returns empty immediately;
/// - `bound * 2 < pairs.len()`: O(N log K) bounded max-heap with O(K) memory;
/// - otherwise: sorts in-place and truncates to `bound`.
pub fn top_n_pairs(
    mut pairs: Vec<(Vec<Value>, Vec<Value>)>,
    order_by: &[OrderKey],
    bound: usize,
) -> Vec<(Vec<Value>, Vec<Value>)> {
    if bound == 0 || pairs.is_empty() {
        return Vec::new();
    }
    if order_by.is_empty() {
        pairs.truncate(bound);
        return pairs;
    }
    if bound >= pairs.len() || pairs.len() <= bound.saturating_mul(2) {
        pairs.sort_by(|a, b| cmp_order_pairs(order_by, a, b));
        pairs.truncate(bound);
        return pairs;
    }
    let mut heap: BinaryHeap<HeapItem<'_>> = BinaryHeap::with_capacity(bound + 1);
    for pair in pairs {
        if heap.len() < bound {
            heap.push(HeapItem { pair, order_by });
        } else if let Some(worst) = heap.peek() {
            if cmp_order_pairs(order_by, &pair, &worst.pair) == Ordering::Less {
                heap.pop();
                heap.push(HeapItem { pair, order_by });
            }
        }
    }
    let mut out: Vec<(Vec<Value>, Vec<Value>)> = heap.into_iter().map(|h| h.pair).collect();
    out.sort_by(|a, b| cmp_order_pairs(order_by, a, b));
    out
}

/// Query-aware materialization (03-1): passes full [`crate::sql::parse::ast::Query`]
/// & [`crate::sql::parse::ast::IndexHint`] into `plan::plan_query` for composite,
/// partial, range, covering, and ordered early-stop index scans.
pub async fn materialize_query(
    shared: &crate::state::Shared,
    q: &crate::sql::parse::ast::Query,
    read_ts: u64,
    txn: Option<&crate::sql::tx::Txn>,
    ctes: &crate::sql::exec::relation::CteScope,
) -> SqlResult<crate::sql::exec::scan::Source> {
    use crate::sql::exec::scan::{materialize, rows_by_pks, table_side, visible_rows, Source};
    use crate::sql::parse::ast::TableRef;
    use crate::sql::parse::error::SqlError;
    use crate::sql::plan;

    let TableRef::Table {
        name,
        alias,
        index_hint,
    } = &q.from
    else {
        return materialize(shared, &q.from, read_ts, txn, q.filter.as_ref(), ctes).await;
    };
    if let Some(rel) = ctes.lookup(name) {
        let alias = alias.as_deref().unwrap_or(name);
        return Ok(rel.clone().into_source(alias));
    }
    if let Some(src) =
        crate::sql::exec::sqlite_meta::maybe_materialize(shared, txn, name, alias.as_deref())
    {
        return Ok(src);
    }
    let schema = crate::sql::exec::txn_ddl::lookup_effective(shared, txn, name)?
        .ok_or_else(|| SqlError::no_such_table(name))?;
    let rows = if schema.engine.is_columnar() {
        let overlay = txn
            .and_then(|t| t.appends.get(&schema.name))
            .map(|v| v.as_slice());
        crate::sql::columnar::reader::scan_local_async(shared, &schema, read_ts, overlay).await?
    } else {
        let has_staged_ddl = txn.is_some_and(|t| {
            t.staged_schemas
                .contains_key(&schema.name.to_ascii_lowercase())
        });
        let allow_covering = !has_staged_ddl
            && txn.is_none_or(|t| t.writes.is_empty())
            && !shared.sql_ts.has_dirty_index_on_table(&shared.store, schema.id);
        let path = if has_staged_ddl {
            plan::Path::SeqScan
        } else {
            plan::plan_query(
                &shared.store,
                &schema,
                alias.as_deref(),
                q,
                index_hint,
                allow_covering,
            )?
        };
        let rows = match path {
            plan::Path::CoveringIndexScan { rows, .. } => {
                crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "index_lookup");
                rows
            }
            plan::Path::IndexLookup { pks, .. } => {
                crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "index_lookup");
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
                let has_txn_writes =
                    txn.is_some_and(|t| t.writes.keys().any(|(tid, _)| *tid == schema.id));
                let eff_limit = if has_txn_writes { None } else { limit };
                let has_subq = q
                    .filter
                    .as_ref()
                    .is_some_and(crate::sql::exec::correlated::expr_has_subquery);
                let out_mask = if !has_txn_writes && !has_subq {
                    crate::sql::exec::scan_stream::query_column_mask(&schema, alias.as_deref(), q)
                } else {
                    None
                };
                if let (Some(f), false) = (q.filter.as_ref(), has_subq) {
                    let mut pscope = FromScope::default();
                    pscope.sides.push(table_side(&schema, alias));
                    let fmask = crate::sql::exec::scan_stream::expr_column_mask(
                        &schema,
                        alias.as_deref(),
                        f,
                    );
                    crate::sql::exec::scan_stream::rows_by_pk_range_projected(
                        &shared.store,
                        &schema,
                        &lo_key,
                        &hi_key,
                        eff_limit,
                        read_ts,
                        Some((f, &pscope)),
                        fmask.as_deref(),
                        out_mask.as_deref(),
                    )?
                } else {
                    crate::sql::exec::scan_stream::rows_by_pk_range_projected(
                        &shared.store,
                        &schema,
                        &lo_key,
                        &hi_key,
                        eff_limit,
                        read_ts,
                        None,
                        None,
                        out_mask.as_deref(),
                    )?
                }
            }
            plan::Path::SeqScan => {
                crate::monitor_sql::inc_scan_path(&shared.monitor.sql_storage, "seq_scan");
                let has_txn_writes =
                    txn.is_some_and(|t| t.writes.keys().any(|(tid, _)| *tid == schema.id));
                let has_subq = q
                    .filter
                    .as_ref()
                    .is_some_and(crate::sql::exec::correlated::expr_has_subquery);
                if schema.ordered_native && !has_txn_writes && !has_subq {
                    let out_mask = crate::sql::exec::scan_stream::query_column_mask(
                        &schema,
                        alias.as_deref(),
                        q,
                    );
                    if let Some(f) = q.filter.as_ref() {
                        let mut pscope = FromScope::default();
                        pscope.sides.push(table_side(&schema, alias));
                        let fmask = crate::sql::exec::scan_stream::expr_column_mask(
                            &schema,
                            alias.as_deref(),
                            f,
                        );
                        crate::sql::exec::scan_stream::visible_rows_filtered(
                            &shared.store,
                            &schema,
                            read_ts,
                            Some((f, &pscope)),
                            fmask.as_deref(),
                            out_mask.as_deref(),
                        )?
                    } else {
                        crate::sql::exec::scan_stream::visible_rows_filtered(
                            &shared.store,
                            &schema,
                            read_ts,
                            None,
                            None,
                            out_mask.as_deref(),
                        )?
                    }
                } else {
                    visible_rows(&shared.store, &schema, read_ts)?
                }
            }
        };
        match txn {
            Some(t) => crate::sql::tx::merge_rows(&schema, rows, t)?,
            None => rows,
        }
    };
    let mut scope = FromScope::default();
    scope.sides.push(table_side(&schema, alias));
    Ok(Source { scope, rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_val_normalizes_neg_zero_and_nan() {
        assert_eq!(
            hash_val(&Value::Double(-0.0)),
            hash_val(&Value::Double(0.0))
        );
        assert_eq!(
            hash_val(&Value::Double(f64::NAN)),
            hash_val(&Value::Double(f64::NAN))
        );
    }

    #[test]
    fn top_n_heap_matches_full_sort() {
        let order = vec![OrderKey {
            expr: Expr::Lit(Value::Int(0)),
            asc: false,
        }];
        let pairs: Vec<(Vec<Value>, Vec<Value>)> = (0..200i64)
            .map(|i| (vec![Value::Int((i * 37) % 100)], vec![Value::Int(i)]))
            .collect();
        let mut expected = pairs.clone();
        expected.sort_by(|a, b| cmp_order_pairs(&order, a, b));
        expected.truncate(7);
        let got = top_n_pairs(pairs, &order, 7);
        let got_keys: Vec<i64> = got
            .iter()
            .map(|(k, _)| match k[0] {
                Value::Int(v) => v,
                _ => unreachable!(),
            })
            .collect();
        let exp_keys: Vec<i64> = expected
            .iter()
            .map(|(k, _)| match k[0] {
                Value::Int(v) => v,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(got_keys, exp_keys);
    }
}
