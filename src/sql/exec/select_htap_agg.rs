//! Direct-indexed & HashMap grouped aggregation over columnar HTAP bitmasks (`19-4`).

use std::collections::HashMap;

use crate::sql::parse::ast::AggFunc;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::Value;

use super::{HtapAggSpec, HtapCol, HtapTable};

/// Per-group aggregate accumulator (compact, stack-friendly, zero heap per row).
#[derive(Clone)]
pub(super) struct AggAcc {
    pub(super) count_all: i64,
    pub(super) count_nn: i64,
    pub(super) sum_i128: i128,
    pub(super) sum_f64: f64,
    pub(super) min_i64: i64,
    pub(super) max_i64: i64,
    pub(super) min_f64: f64,
    pub(super) max_f64: f64,
}

impl Default for AggAcc {
    fn default() -> Self {
        Self {
            count_all: 0,
            count_nn: 0,
            sum_i128: 0,
            sum_f64: 0.0,
            min_i64: i64::MAX,
            max_i64: i64::MIN,
            min_f64: f64::INFINITY,
            max_f64: f64::NEG_INFINITY,
        }
    }
}

#[inline]
fn accum_row(acc: &mut AggAcc, col: Option<&HtapCol>, row_idx: usize) {
    acc.count_all += 1;
    let Some(c) = col else { return };
    match c {
        HtapCol::Int { vals, valid, .. } => {
            if valid[row_idx] != 0 {
                let v = vals[row_idx];
                acc.count_nn += 1;
                acc.sum_i128 += i128::from(v);
                acc.sum_f64 += v as f64;
                if v < acc.min_i64 {
                    acc.min_i64 = v;
                }
                if v > acc.max_i64 {
                    acc.max_i64 = v;
                }
            }
        }
        HtapCol::Double { vals, valid } => {
            if valid[row_idx] != 0 {
                let v = vals[row_idx];
                acc.count_nn += 1;
                acc.sum_f64 += v;
                if v < acc.min_f64 {
                    acc.min_f64 = v;
                }
                if v > acc.max_f64 {
                    acc.max_f64 = v;
                }
            }
        }
        HtapCol::Text { ids, .. } => {
            if ids[row_idx] != u32::MAX {
                acc.count_nn += 1;
            }
        }
        HtapCol::Unsupported => {}
    }
}

pub(super) fn finalize_agg(acc: &AggAcc, spec: &HtapAggSpec, table: &HtapTable) -> SqlResult<Value> {
    let val = match spec.func {
        AggFunc::Count => {
            if spec.col_idx.is_none() {
                Value::Int(acc.count_all)
            } else {
                Value::Int(acc.count_nn)
            }
        }
        AggFunc::Sum => {
            if acc.count_nn == 0 {
                return Ok(Value::Null);
            }
            match spec.col_idx.map(|c| &table.cols[c]) {
                Some(HtapCol::Int { .. }) => {
                    let v = i64::try_from(acc.sum_i128).map_err(|_| {
                        SqlError::new(
                            ErrorCode::WrongValue,
                            "BIGINT value is out of range in 'SUM'",
                        )
                    })?;
                    Value::Int(v)
                }
                _ => Value::Double(acc.sum_f64),
            }
        }
        AggFunc::Avg => {
            if acc.count_nn == 0 {
                return Ok(Value::Null);
            }
            match spec.col_idx.map(|c| &table.cols[c]) {
                Some(HtapCol::Int { .. }) => crate::sql::exec::expr_decimal::div_decimal(
                    acc.sum_i128,
                    i128::from(acc.count_nn),
                    0,
                    0,
                )
                .unwrap_or(Value::Double(acc.sum_f64 / (acc.count_nn as f64))),
                _ => Value::Double(acc.sum_f64 / (acc.count_nn as f64)),
            }
        }
        AggFunc::Min => {
            if acc.count_nn == 0 {
                return Ok(Value::Null);
            }
            match spec.col_idx.map(|c| &table.cols[c]) {
                Some(HtapCol::Int { .. }) => Value::Int(acc.min_i64),
                _ => Value::Double(acc.min_f64),
            }
        }
        AggFunc::Max => {
            if acc.count_nn == 0 {
                return Ok(Value::Null);
            }
            match spec.col_idx.map(|c| &table.cols[c]) {
                Some(HtapCol::Int { .. }) => Value::Int(acc.max_i64),
                _ => Value::Double(acc.max_f64),
            }
        }
        AggFunc::GroupConcat => Value::Null,
    };
    Ok(val)
}

/// Zero-bitmask dense direct-indexed histogram for unfiltered
/// `SELECT <int_col>, COUNT(*) FROM tbl GROUP BY <int_col>` (`21-2`).
pub(super) fn try_unfiltered_dense_int_count(
    table: &HtapTable,
    group_col: usize,
) -> Option<Vec<(Vec<Value>, Vec<AggAcc>)>> {
    let HtapCol::Int {
        vals,
        valid,
        min_v,
        max_v,
    } = &table.cols[group_col]
    else {
        return None;
    };
    let span = max_v.checked_sub(*min_v)?;
    if !(0..65_536).contains(&span) {
        return None;
    }
    let cap = (span as usize) + 1;
    let base_min = *min_v;
    let mut counts = vec![0i64; cap];
    let mut null_cnt = 0i64;
    let all_valid = !valid.contains(&0);
    if all_valid {
        for &v in vals {
            counts[(v - base_min) as usize] += 1;
        }
    } else {
        for (&v, &ok) in vals.iter().zip(valid.iter()) {
            if ok != 0 {
                counts[(v - base_min) as usize] += 1;
            } else {
                null_cnt += 1;
            }
        }
    }
    let mut out = Vec::with_capacity(cap.min(256));
    if null_cnt > 0 {
        let acc = AggAcc { count_all: null_cnt, ..Default::default() };
        out.push((vec![Value::Null], vec![acc]));
    }
    for (slot, &cnt) in counts.iter().enumerate() {
        if cnt > 0 {
            let acc = AggAcc { count_all: cnt, count_nn: cnt, ..Default::default() };
            out.push((vec![Value::Int(base_min + slot as i64)], vec![acc]));
        }
    }
    Some(out)
}

/// Execute ungrouped or 1-to-2-column grouped aggregation over the filtered bitmask.
pub(super) fn run_grouped_agg(
    table: &HtapTable,
    mask: &[u64],
    group_cols: &[usize],
    aggs: &[HtapAggSpec],
) -> Vec<(Vec<Value>, Vec<AggAcc>)> {
    let agg_cols: Vec<Option<&HtapCol>> = aggs
        .iter()
        .map(|a| a.col_idx.map(|i| &table.cols[i]))
        .collect();

    if group_cols.is_empty() {
        let mut accs = vec![AggAcc::default(); aggs.len()];
        for (wi, &word) in mask.iter().enumerate() {
            let mut bits = word;
            if bits == 0 {
                continue;
            }
            let base = wi * 64;
            while bits != 0 {
                let row_idx = base + bits.trailing_zeros() as usize;
                for (a, c) in accs.iter_mut().zip(&agg_cols) {
                    accum_row(a, *c, row_idx);
                }
                bits &= bits - 1;
            }
        }
        return vec![(Vec::new(), accs)];
    }

    // Ultra-fast direct-indexed dense table when grouping on a single Int column with span < 65,536.
    if group_cols.len() == 1 {
        if let HtapCol::Int {
            vals: gvals,
            valid: gvalid,
            min_v,
            max_v,
        } = &table.cols[group_cols[0]]
        {
            if let Some(span) = max_v.checked_sub(*min_v) {
                if (0..65_536).contains(&span) {
                    let cap = (span as usize) + 1;
                    let stride = aggs.len().max(1);
                    let mut present = vec![false; cap];
                    let mut slots = vec![AggAcc::default(); cap * stride];
                    let mut null_present = false;
                    let mut null_accs = vec![AggAcc::default(); aggs.len()];
                    let base_min = *min_v;
                    for (wi, &word) in mask.iter().enumerate() {
                        let mut bits = word;
                        if bits == 0 {
                            continue;
                        }
                        let base = wi * 64;
                        while bits != 0 {
                            let row_idx = base + bits.trailing_zeros() as usize;
                            if gvalid[row_idx] == 0 {
                                null_present = true;
                                for (a, c) in null_accs.iter_mut().zip(&agg_cols) {
                                    accum_row(a, *c, row_idx);
                                }
                            } else {
                                let slot = (gvals[row_idx] - base_min) as usize;
                                present[slot] = true;
                                let acc_slice = &mut slots[slot * stride..slot * stride + aggs.len()];
                                for (a, c) in acc_slice.iter_mut().zip(&agg_cols) {
                                    accum_row(a, *c, row_idx);
                                }
                            }
                            bits &= bits - 1;
                        }
                    }
                    let mut out = Vec::new();
                    if null_present {
                        out.push((vec![Value::Null], null_accs));
                    }
                    for (slot, &seen) in present.iter().enumerate() {
                        if seen {
                            let acc_vec = slots[slot * stride..slot * stride + aggs.len()].to_vec();
                            out.push((vec![Value::Int(base_min + slot as i64)], acc_vec));
                        }
                    }
                    return out;
                }
            }
        }
    }

    // General 1- or 2-column HashMap aggregation over encoded `(u8 tag, u64 bits)` keys.
    let mut groups: HashMap<[(u8, u64); 2], Vec<AggAcc>> = HashMap::new();
    for (wi, &word) in mask.iter().enumerate() {
        let mut bits = word;
        if bits == 0 {
            continue;
        }
        let base = wi * 64;
        while bits != 0 {
            let row_idx = base + bits.trailing_zeros() as usize;
            let k0 = encode_group_cell(&table.cols[group_cols[0]], row_idx);
            let k1 = if group_cols.len() == 2 {
                encode_group_cell(&table.cols[group_cols[1]], row_idx)
            } else {
                (0, 0)
            };
            let entry = groups
                .entry([k0, k1])
                .or_insert_with(|| vec![AggAcc::default(); aggs.len()]);
            for (a, c) in entry.iter_mut().zip(&agg_cols) {
                accum_row(a, *c, row_idx);
            }
            bits &= bits - 1;
        }
    }
    groups
        .into_iter()
        .map(|(k, accs)| {
            let mut gvals = Vec::with_capacity(group_cols.len());
            gvals.push(decode_group_cell(&table.cols[group_cols[0]], k[0]));
            if group_cols.len() == 2 {
                gvals.push(decode_group_cell(&table.cols[group_cols[1]], k[1]));
            }
            (gvals, accs)
        })
        .collect()
}

#[inline]
fn encode_group_cell(col: &HtapCol, row_idx: usize) -> (u8, u64) {
    match col {
        HtapCol::Int { vals, valid, .. } => {
            if valid[row_idx] == 0 { (0, 0) } else { (1, vals[row_idx] as u64) }
        }
        HtapCol::Double { vals, valid } => {
            if valid[row_idx] == 0 {
                (0, 0)
            } else {
                let v = if vals[row_idx] == 0.0 { 0.0 } else { vals[row_idx] };
                (2, v.to_bits())
            }
        }
        HtapCol::Text { ids, .. } => {
            let id = ids[row_idx];
            if id == u32::MAX { (0, 0) } else { (3, u64::from(id)) }
        }
        HtapCol::Unsupported => (0, 0),
    }
}

fn decode_group_cell(col: &HtapCol, key: (u8, u64)) -> Value {
    match (col, key) {
        (_, (0, _)) => Value::Null,
        (HtapCol::Int { .. }, (1, bits)) => Value::Int(bits as i64),
        (HtapCol::Double { .. }, (2, bits)) => Value::Double(f64::from_bits(bits)),
        (HtapCol::Text { dict, .. }, (3, id)) => Value::Str(dict[id as usize].clone()),
        _ => Value::Null,
    }
}
