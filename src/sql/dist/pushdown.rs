//! Distributed SQL column projection & predicate pushdown + bounded concurrent
//! `FuturesUnordered` fan-out (`19-5`).

use std::cmp::Ordering;
use std::future::Future;

use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};

use crate::sql::exec::expr::cmp_values;
use crate::sql::parse::ast::{BinOp, Expr};
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::row::HEADER_LIVE;
use crate::sql::storage::row_project::encode_row_into;
use crate::sql::storage::row_proj::decode_version_projected;
use crate::sql::storage::schema::{TableSchema, Value};

/// Maximum concurrent in-flight remote RPCs per scatter-gather or 2PC phase.
pub const DIST_FANOUT_MAX_CONCURRENCY: usize = 16;

/// Serializable simple predicate pushed down to `ScanBand` / `ScanRegion`
/// participants to prune non-matching rows before cross-node wire encoding.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushFilter {
    Eq { col: usize, val: Value },
    Ne { col: usize, val: Value },
    Gt { col: usize, val: Value },
    Ge { col: usize, val: Value },
    Lt { col: usize, val: Value },
    Le { col: usize, val: Value },
    Between { col: usize, lo: Value, hi: Value },
    IsNull { col: usize, negated: bool },
    And(Vec<PushFilter>),
}

/// Convert a boolean column mask into sorted 0-based column indices.
pub fn projected_cols_from_mask(mask: &[bool]) -> Vec<usize> {
    mask.iter()
        .enumerate()
        .filter_map(|(i, &b)| b.then_some(i))
        .collect()
}

/// Extract a conservative conjunctive [`PushFilter`] from `expr`.
///
/// Any unsupported sub-expression is safely dropped from the pushdown (the
/// coordinator always retains the complete residual `WHERE` predicate).
pub fn extract_push_filter(
    schema: &TableSchema,
    alias: Option<&str>,
    expr: &Expr,
) -> Option<PushFilter> {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinOp::And,
            right,
        } => {
            let mut parts = Vec::new();
            for side in [left.as_ref(), right.as_ref()] {
                if let Some(f) = extract_push_filter(schema, alias, side) {
                    match f {
                        PushFilter::And(sub) => parts.extend(sub),
                        other => parts.push(other),
                    }
                }
            }
            match parts.len() {
                0 => None,
                1 => parts.pop(),
                _ => Some(PushFilter::And(parts)),
            }
        }
        Expr::BinaryOp { left, op, right } => {
            if let (Some(col), Some(val)) = (
                resolve_col(schema, alias, left),
                resolve_lit(right),
            ) {
                return build_cmp(*op, col, val);
            }
            if let (Some(val), Some(col)) = (
                resolve_lit(left),
                resolve_col(schema, alias, right),
            ) {
                return build_cmp(flip_op(*op)?, col, val);
            }
            None
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            let col = resolve_col(schema, alias, expr)?;
            let lo = resolve_lit(low)?;
            let hi = resolve_lit(high)?;
            if matches!(lo, Value::Null) || matches!(hi, Value::Null) {
                return None;
            }
            Some(PushFilter::Between { col, lo, hi })
        }
        Expr::IsNull { expr, negated } => {
            let col = resolve_col(schema, alias, expr)?;
            Some(PushFilter::IsNull {
                col,
                negated: *negated,
            })
        }
        _ => None,
    }
}

fn resolve_col(schema: &TableSchema, alias: Option<&str>, expr: &Expr) -> Option<usize> {
    let Expr::Col { table, name } = expr else {
        return None;
    };
    if let Some(t) = table {
        let q = alias.unwrap_or(&schema.name);
        if !t.eq_ignore_ascii_case(q) && !t.eq_ignore_ascii_case(&schema.name) {
            return None;
        }
    }
    schema.column_index(name)
}

fn resolve_lit(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Lit(v) => Some(v.clone()),
        Expr::Neg(inner) => match inner.as_ref() {
            Expr::Lit(Value::Int(n)) => n.checked_neg().map(Value::Int),
            Expr::Lit(Value::Double(f)) => Some(Value::Double(-f)),
            _ => None,
        },
        _ => None,
    }
}

fn flip_op(op: BinOp) -> Option<BinOp> {
    match op {
        BinOp::Eq => Some(BinOp::Eq),
        BinOp::NotEq => Some(BinOp::NotEq),
        BinOp::Lt => Some(BinOp::Gt),
        BinOp::LtEq => Some(BinOp::GtEq),
        BinOp::Gt => Some(BinOp::Lt),
        BinOp::GtEq => Some(BinOp::LtEq),
        _ => None,
    }
}

fn build_cmp(op: BinOp, col: usize, val: Value) -> Option<PushFilter> {
    if matches!(val, Value::Null) {
        return None;
    }
    match op {
        BinOp::Eq => Some(PushFilter::Eq { col, val }),
        BinOp::NotEq => Some(PushFilter::Ne { col, val }),
        BinOp::Gt => Some(PushFilter::Gt { col, val }),
        BinOp::GtEq => Some(PushFilter::Ge { col, val }),
        BinOp::Lt => Some(PushFilter::Lt { col, val }),
        BinOp::LtEq => Some(PushFilter::Le { col, val }),
        _ => None,
    }
}

/// Mark every column index referenced by `filter` into `mask`.
pub fn mark_filter_cols(filter: &PushFilter, mask: &mut [bool]) {
    match filter {
        PushFilter::Eq { col, .. }
        | PushFilter::Ne { col, .. }
        | PushFilter::Gt { col, .. }
        | PushFilter::Ge { col, .. }
        | PushFilter::Lt { col, .. }
        | PushFilter::Le { col, .. }
        | PushFilter::Between { col, .. }
        | PushFilter::IsNull { col, .. } => {
            if let Some(slot) = mask.get_mut(*col) {
                *slot = true;
            }
        }
        PushFilter::And(parts) => {
            for p in parts {
                mark_filter_cols(p, mask);
            }
        }
    }
}

/// Evaluate `filter` against a decoded row using SQL three-valued logic.
pub fn eval_push_filter(filter: &PushFilter, row: &[Value]) -> bool {
    match filter {
        PushFilter::And(parts) => parts.iter().all(|p| eval_push_filter(p, row)),
        PushFilter::IsNull { col, negated } => {
            let is_null = matches!(row.get(*col), None | Some(Value::Null));
            if *negated { !is_null } else { is_null }
        }
        PushFilter::Between { col, lo, hi } => {
            let Some(v) = row.get(*col) else {
                return false;
            };
            if matches!(v, Value::Null) {
                return false;
            }
            matches!(
                cmp_values(v, lo),
                Ok(Ordering::Greater | Ordering::Equal)
            ) && matches!(
                cmp_values(v, hi),
                Ok(Ordering::Less | Ordering::Equal)
            )
        }
        PushFilter::Eq { col, val } => eval_cmp(row, *col, val, |o| o == Ordering::Equal),
        PushFilter::Ne { col, val } => eval_cmp(row, *col, val, |o| o != Ordering::Equal),
        PushFilter::Gt { col, val } => eval_cmp(row, *col, val, |o| o == Ordering::Greater),
        PushFilter::Ge { col, val } => {
            eval_cmp(row, *col, val, |o| matches!(o, Ordering::Greater | Ordering::Equal))
        }
        PushFilter::Lt { col, val } => eval_cmp(row, *col, val, |o| o == Ordering::Less),
        PushFilter::Le { col, val } => {
            eval_cmp(row, *col, val, |o| matches!(o, Ordering::Less | Ordering::Equal))
        }
    }
}

fn eval_cmp(row: &[Value], col: usize, val: &Value, pred: impl FnOnce(Ordering) -> bool) -> bool {
    let Some(v) = row.get(col) else {
        return false;
    };
    if matches!(v, Value::Null) || matches!(val, Value::Null) {
        return false;
    }
    cmp_values(v, val).map(pred).unwrap_or(false)
}

/// Apply optional predicate filtering and column projection on the participant
/// before returning `Resp::BandRows`. Unprojected columns are null-masked in
/// the standard `HEADER_LIVE` row encoding (1 bit / 0 payload bytes per column),
/// preserving full wire compatibility with `decode_band_row`.
/// Precomputed column-mask plan for streaming single-row pushdown (`21-1`).
pub struct PushdownPlan<'a> {
    proj_mask: Option<Vec<bool>>,
    decode_mask: Vec<bool>,
    push_filter: Option<&'a PushFilter>,
    scratch: Vec<u8>,
}

impl<'a> PushdownPlan<'a> {
    pub fn new(
        schema: &TableSchema,
        projected_cols: Option<&[usize]>,
        push_filter: Option<&'a PushFilter>,
    ) -> Option<Self> {
        let n = schema.columns.len();
        let proj_mask = projected_cols.and_then(|cols| {
            let mut m = vec![false; n];
            for &idx in cols {
                if idx < n {
                    m[idx] = true;
                }
            }
            if m.iter().all(|&b| b) { None } else { Some(m) }
        });
        if proj_mask.is_none() && push_filter.is_none() {
            return None;
        }
        let mut decode_mask = proj_mask.clone().unwrap_or_else(|| vec![false; n]);
        if let Some(f) = push_filter {
            mark_filter_cols(f, &mut decode_mask);
        }
        Some(Self {
            proj_mask,
            decode_mask,
            push_filter,
            scratch: Vec::with_capacity(64),
        })
    }

    /// Filter & project one borrowed live row version directly inside a store scan.
    /// Returns `Ok(None)` when pruned (zero payload copy), `Ok(Some(bytes))` on match.
    pub fn eval_borrowed(&mut self, schema: &TableSchema, raw: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        let (hdr, mut vals) = decode_version_projected(schema, raw, &self.decode_mask)
            .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
        if hdr != HEADER_LIVE {
            return Err(SqlError::new(
                ErrorCode::Unknown,
                format!("pushdown received non-live version (header {hdr:#x})"),
            ));
        }
        if let Some(f) = self.push_filter {
            if !eval_push_filter(f, &vals) {
                return Ok(None);
            }
        }
        if let Some(ref pm) = self.proj_mask {
            for (i, v) in vals.iter_mut().enumerate() {
                if !pm[i] {
                    *v = Value::Null;
                }
            }
            encode_row_into(schema, &vals, &mut self.scratch)
                .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
            Ok(Some(self.scratch.clone()))
        } else {
            Ok(Some(raw.to_vec()))
        }
    }
}

pub fn apply_pushdown(
    schema: &TableSchema,
    rows: Vec<(Vec<u8>, Vec<u8>)>,
    projected_cols: Option<&[usize]>,
    push_filter: Option<&PushFilter>,
) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    let n = schema.columns.len();
    let proj_mask = projected_cols.and_then(|cols| {
        let mut m = vec![false; n];
        for &idx in cols {
            if idx < n {
                m[idx] = true;
            }
        }
        if m.iter().all(|&b| b) { None } else { Some(m) }
    });
    if proj_mask.is_none() && push_filter.is_none() {
        return Ok(rows);
    }
    let mut decode_mask = proj_mask.clone().unwrap_or_else(|| vec![false; n]);
    if let Some(f) = push_filter {
        mark_filter_cols(f, &mut decode_mask);
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut scratch = Vec::with_capacity(64);
    for (pk, raw) in rows {
        let (hdr, mut vals) = decode_version_projected(schema, &raw, &decode_mask)
            .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
        if hdr != HEADER_LIVE {
            return Err(SqlError::new(
                ErrorCode::Unknown,
                format!("pushdown received non-live version (header {hdr:#x})"),
            ));
        }
        if let Some(f) = push_filter {
            if !eval_push_filter(f, &vals) {
                continue;
            }
        }
        if let Some(ref pm) = proj_mask {
            for (i, v) in vals.iter_mut().enumerate() {
                if !pm[i] {
                    *v = Value::Null;
                }
            }
            encode_row_into(schema, &vals, &mut scratch)
                .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
            out.push((pk, scratch.clone()));
        } else {
            out.push((pk, raw));
        }
    }
    Ok(out)
}

/// Drive a batch of async RPC futures with bounded concurrency via
/// [`FuturesUnordered`], avoiding unbounded fan-out storms while eliminating
/// serial multi-region / multi-participant RTT accumulation.
pub async fn run_bounded_fanout<T, F>(futs: Vec<F>, max_concurrency: usize) -> Vec<T>
where
    F: Future<Output = T>,
{
    let n = futs.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return match futs.into_iter().next() {
            Some(f) => vec![f.await],
            None => Vec::new(),
        };
    }
    let limit = max_concurrency.max(1);
    let mut iter = futs.into_iter();
    let mut inflight = FuturesUnordered::new();
    for _ in 0..limit {
        if let Some(f) = iter.next() {
            inflight.push(f);
        }
    }
    let mut results = Vec::with_capacity(n);
    while let Some(item) = inflight.next().await {
        results.push(item);
        if let Some(next_f) = iter.next() {
            inflight.push(next_f);
        }
    }
    results
}
