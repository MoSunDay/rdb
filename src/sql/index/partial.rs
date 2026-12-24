//! Partial-index `WHERE` predicate evaluation, implication check, and extended maintenance (03-1).

use std::collections::BTreeMap;

use crate::sql::exec::expr::{eval, truthy};
use crate::sql::exec::scan::{table_side, FromScope};
use crate::sql::parse::ast::{BinOp, Expr, Statement};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::schema::{TableSchema, Value};

use super::composite::{encode_composite_values, index_ns_id_ref};
use super::{dup_entry, keys, IndexOps, IndexRef, RowSide};

/// Parse a persisted partial-index `WHERE` predicate string into an AST [`Expr`].
pub fn parse_predicate_expr(pred_sql: &str) -> Result<Expr, String> {
    let wrapped = format!("SELECT 1 FROM _partial_idx_tbl WHERE {pred_sql}");
    let stmt = crate::sql::parse::parse_statement(&wrapped).map_err(|e| e.msg)?;
    match stmt {
        Statement::Select(q) => q
            .filter
            .ok_or_else(|| "partial index predicate parsed empty".into()),
        _ => Err("unexpected statement shape for partial index predicate".into()),
    }
}

/// Evaluate whether `row_values` satisfies a partial index `WHERE` predicate.
pub fn matches_predicate(
    schema: &TableSchema,
    predicate: Option<&str>,
    row_values: &[Value],
) -> Result<bool, String> {
    let Some(pred_sql) = predicate else {
        return Ok(true);
    };
    let expr = parse_predicate_expr(pred_sql)?;
    let scope = single_table_scope(schema);
    let val = eval(&expr, &scope, row_values).map_err(|e| e.msg)?;
    truthy(&val).map_err(|e| e.msg)
}

/// Parse a persisted expression-index key string into an AST [`Expr`].
pub fn parse_index_expr(expr_sql: &str) -> Result<Expr, String> {
    let wrapped = format!("SELECT {expr_sql} FROM _expr_idx_tbl");
    let stmt = crate::sql::parse::parse_statement(&wrapped).map_err(|e| e.msg)?;
    match stmt {
        Statement::Select(q) => match q.items.into_iter().next() {
            Some(crate::sql::parse::ast::SelectItem::Expr { expr, .. }) => Ok(expr),
            _ => Err("expression index key parsed empty".into()),
        },
        _ => Err("unexpected statement shape for expression index key".into()),
    }
}

/// Evaluate one expression-index key against a row of `schema`.
pub fn eval_index_expr(
    schema: &TableSchema,
    expr_sql: &str,
    row_values: &[Value],
) -> Result<Value, String> {
    let expr = parse_index_expr(expr_sql)?;
    let scope = single_table_scope(schema);
    eval(&expr, &scope, row_values).map_err(|e| e.msg)
}

/// Validate an expression-index key against `schema` at DDL time.
pub fn validate_index_expr(schema: &TableSchema, expr_sql: &str) -> SqlResult<()> {
    let expr = parse_index_expr(expr_sql).map_err(SqlError::parse)?;
    let scope = single_table_scope(schema);
    let dummy_row = vec![Value::Null; schema.columns.len()];
    let _ = eval(&expr, &scope, &dummy_row)?;
    Ok(())
}

/// Validate a partial-index `WHERE` predicate against `schema` at DDL time.
pub fn validate_predicate(schema: &TableSchema, pred_sql: &str) -> SqlResult<()> {
    let expr = parse_predicate_expr(pred_sql).map_err(SqlError::parse)?;
    let scope = single_table_scope(schema);
    let dummy_row = vec![Value::Null; schema.columns.len()];
    let _ = eval(&expr, &scope, &dummy_row)?;
    Ok(())
}

fn single_table_scope(schema: &TableSchema) -> FromScope {
    let mut scope = FromScope::default();
    scope.sides.push(table_side(schema, &None));
    scope
}

/// Compute the encoded index key payload for `row_values`, returning `None` if
/// excluded by the partial predicate or by `UNIQUE` `NULLS DISTINCT` semantics.
pub fn encoded_claim_for_row(
    schema: &TableSchema,
    index: &IndexRef,
    row_values: &[Value],
) -> Result<Option<Vec<u8>>, String> {
    if !matches_predicate(schema, index.predicate.as_deref(), row_values)? {
        return Ok(None);
    }
    let cols = index.effective_columns();
    if index.unique {
        for c in &cols {
            let val = super::composite::eval_index_col(schema, c, row_values)?;
            if matches!(val, Value::Null) {
                return Ok(None);
            }
        }
    }
    if index.uses_composite_codec() {
        Ok(Some(encode_composite_values(schema, &cols, row_values)?))
    } else {
        let pos = super::column_pos(schema, index)?;
        let v = &row_values[pos];
        if matches!(v, Value::Null) {
            return Ok(None);
        }
        Ok(Some(keys::col_key_of(v)?))
    }
}

/// Derive put/delete index ops for ONE row transition on a composite/extended index.
pub fn entries_for_row_extended(
    schema: &TableSchema,
    index: &IndexRef,
    old: Option<RowSide<'_>>,
    new: Option<RowSide<'_>>,
) -> Result<IndexOps, String> {
    let ns_id = index_ns_id_ref(schema, index)?;
    let old_ck = match old {
        Some(s) => encoded_claim_for_row(schema, index, s.values)?.map(|ck| (s.pk_key, ck)),
        None => None,
    };
    let new_ck = match new {
        Some(s) => encoded_claim_for_row(schema, index, s.values)?.map(|ck| (s.pk_key, ck)),
        None => None,
    };
    if let (Some((opk, ock)), Some((npk, nck))) = (&old_ck, &new_ck) {
        if opk == npk && ock == nck {
            return Ok(Vec::new());
        }
    }
    let mut ops = Vec::with_capacity(2);
    if let Some((pk, ck)) = old_ck {
        ops.push((
            if index.unique {
                keys::unique_key_for(schema, ns_id, &ck)
            } else {
                keys::secondary_key_for(schema, ns_id, &ck, pk)
            },
            None,
        ));
    }
    if let Some((pk, ck)) = new_ck {
        ops.push((
            if index.unique {
                keys::unique_key_for(schema, ns_id, &ck)
            } else {
                keys::secondary_key_for(schema, ns_id, &ck, pk)
            },
            Some(if index.unique {
                pk.to_vec()
            } else {
                Vec::new()
            }),
        ));
    }
    Ok(ops)
}

/// Duplicate detection for composite/partial `CREATE UNIQUE INDEX` backfill.
pub fn assert_no_duplicates_extended(
    schema: &TableSchema,
    index: &IndexRef,
    rows: &[Vec<Value>],
) -> SqlResult<()> {
    let mut owners: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for r in rows {
        let Some(ck) = encoded_claim_for_row(schema, index, r).map_err(SqlError::from)? else {
            continue;
        };
        let pk = row::pk_encode_row(schema, r).map_err(SqlError::from)?;
        if let Some(other) = owners.get(&ck) {
            if other != &pk {
                let first_pos = schema.column_index(&index.column).unwrap_or(0);
                return Err(dup_entry(&r[first_pos], &index.name));
            }
        }
        owners.insert(ck, pk);
    }
    Ok(())
}

/// Check whether a query's top-level `AND` conjuncts imply a partial index's `WHERE`.
pub fn predicate_implied_by(
    schema: &TableSchema,
    alias: Option<&str>,
    predicate_sql: &str,
    query_conjuncts: &[&Expr],
) -> bool {
    let Ok(pred_expr) = parse_predicate_expr(predicate_sql) else {
        return false;
    };
    let mut need = Vec::new();
    collect_and_conjuncts(&pred_expr, &mut need);
    need.iter().all(|req| {
        query_conjuncts
            .iter()
            .any(|have| expr_equiv(schema, alias, req, have))
    })
}

fn collect_and_conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::BinaryOp {
        left,
        op: BinOp::And,
        right,
    } = e
    {
        collect_and_conjuncts(left, out);
        collect_and_conjuncts(right, out);
    } else {
        out.push(e);
    }
}

fn expr_equiv(schema: &TableSchema, alias: Option<&str>, a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Lit(x), Expr::Lit(y)) => x == y,
        (
            Expr::Col { name: na, .. },
            Expr::Col {
                table: tb,
                name: nb,
            },
        ) => {
            let tbl_ok = tb.as_deref().is_none_or(|t| {
                t.eq_ignore_ascii_case(&schema.name)
                    || alias.is_some_and(|al| t.eq_ignore_ascii_case(al))
            });
            tbl_ok && na.eq_ignore_ascii_case(nb)
        }
        (
            Expr::IsNull {
                expr: ea,
                negated: na,
            },
            Expr::IsNull {
                expr: eb,
                negated: nb,
            },
        ) => na == nb && expr_equiv(schema, alias, ea, eb),
        (
            Expr::BinaryOp {
                left: la,
                op: oa,
                right: ra,
            },
            Expr::BinaryOp {
                left: lb,
                op: ob,
                right: rb,
            },
        ) => {
            if oa == ob && expr_equiv(schema, alias, la, lb) && expr_equiv(schema, alias, ra, rb) {
                return true;
            }
            if flip_op(*oa) == Some(*ob)
                && expr_equiv(schema, alias, la, rb)
                && expr_equiv(schema, alias, ra, lb)
            {
                return true;
            }
            false
        }
        _ => a == b,
    }
}

fn flip_op(op: BinOp) -> Option<BinOp> {
    Some(match op {
        BinOp::Eq => BinOp::Eq,
        BinOp::NotEq => BinOp::NotEq,
        BinOp::Lt => BinOp::Gt,
        BinOp::LtEq => BinOp::GtEq,
        BinOp::Gt => BinOp::Lt,
        BinOp::GtEq => BinOp::LtEq,
        _ => return None,
    })
}
