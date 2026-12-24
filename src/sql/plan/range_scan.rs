//! Low-level directional index byte-range scanner & covering row decoder (03-1).
//!
//! Executes physical prefix/range scans over both `ordered_native` (`0x1E`) and
//! legacy slotted (`<slot>/0x21|0x22`) indexes, supporting forward/reverse scan,
//! `ORDER BY ... LIMIT` early-stop, and zero-row-fetch covering index decoding.

use crate::sql::index::composite::{
    decode_composite_values, encode_col_part, encode_like_prefix_bounds, index_ns_id,
};
use crate::sql::index::keys;
use crate::sql::storage::codec::{self, KIND_SQL_INDEX, KIND_SQL_UNIQUE_INDEX};
use crate::sql::storage::row;
use crate::sql::storage::schema::{IndexColDef, IndexDef, TableSchema, Value};
use crate::storage_port::keyspace::prefix_upper_bound;
use crate::store::ops;
use crate::store::Store;

/// Encoded byte-order range specification for one index scan.
#[derive(Debug, Clone)]
pub struct IndexScanSpec {
    pub eq_prefix: Vec<u8>,
    pub range_lo: Option<(Vec<u8>, bool)>,
    pub range_hi: Option<(Vec<u8>, bool)>,
    pub like_prefix: Option<String>,
    pub range_col_asc: bool,
    pub reverse: bool,
    pub limit: Option<usize>,
    /// Hard PK-collection cap for non-covering index scans (`T06`): stops
    /// scanning as soon as `pks.len() >= max_pks` so oversized candidates
    /// bail out immediately instead of scanning hundreds of thousands of keys.
    pub max_pks: Option<usize>,
    pub covering: bool,
}

/// Result of executing one physical index scan.
#[derive(Debug, Clone)]
pub enum ScanResult {
    Pks(Vec<Vec<u8>>),
    CoveringRows(Vec<Vec<Value>>),
}

/// Encode a single value for column `col` according to whether `def` uses the
/// composite codec or legacy single-column key codec.
pub fn encode_bound_val(def: &IndexDef, col: &IndexColDef, val: &Value) -> Result<Vec<u8>, String> {
    if def.uses_composite_codec() {
        encode_col_part(val, col.asc)
    } else {
        keys::col_key_of(val)
    }
}

/// Execute one physical byte-range scan on `def`.
pub fn execute_index_scan(
    store: &Store,
    schema: &TableSchema,
    def: &IndexDef,
    spec: &IndexScanSpec,
) -> Result<ScanResult, String> {
    let kind = if def.unique {
        KIND_SQL_UNIQUE_INDEX
    } else {
        KIND_SQL_INDEX
    };
    let ns_id = index_ns_id(schema, def);
    let head = keys::index_prefix_for(schema, ns_id, kind);
    let mut base = head;
    base.extend_from_slice(&spec.eq_prefix);

    let (scan_start, scan_end) = compute_byte_bounds(def, &base, spec)?;
    if let Some(ref end) = scan_end {
        if scan_start >= *end {
            return Ok(if spec.covering {
                ScanResult::CoveringRows(Vec::new())
            } else {
                ScanResult::Pks(Vec::new())
            });
        }
    }

    let cols = def.effective_columns();
    let max_rows = spec.limit.unwrap_or(usize::MAX);
    let max_pks = spec.max_pks.unwrap_or(usize::MAX).min(max_rows);
    let mut pks: Vec<Vec<u8>> = Vec::new();
    let mut rows: Vec<Vec<Value>> = Vec::new();

    let mut visit = |k: &[u8], v: &[u8]| -> bool {
        if let Some(ref end) = scan_end {
            if k >= end.as_slice() {
                return false;
            }
        }
        if k < scan_start.as_slice() {
            return false;
        }
        let Some((parsed_kind, tid, cpos, tail)) = keys::parse_index_key(k) else {
            return true;
        };
        if parsed_kind != kind || tid != schema.id || cpos != ns_id {
            return true;
        }
        if spec.covering {
            if let Ok(row_vals) = decode_covering_row(schema, def, &cols, &tail, v) {
                rows.push(row_vals);
                return rows.len() < max_rows;
            }
            return true;
        }
        if let Ok(pk) = extract_pk(schema, def, &cols, &tail, v) {
            pks.push(pk);
            return pks.len() < max_pks;
        }
        true
    };

    if spec.reverse {
        if let Some(ref end) = scan_end {
            ops::for_each_down_from(store, end, true, &mut visit)?;
        } else {
            let sentinel = vec![0xFF; 64];
            ops::for_each_down_from(store, &sentinel, false, &mut visit)?;
        }
    } else if let Some(ref end) = scan_end {
        ops::for_each_range(store, &scan_start, end, &mut visit)?;
    } else {
        ops::for_each_from(store, &scan_start, false, &mut visit)?;
    }

    if spec.covering {
        Ok(ScanResult::CoveringRows(rows))
    } else {
        Ok(ScanResult::Pks(pks))
    }
}

fn compute_byte_bounds(
    def: &IndexDef,
    base: &[u8],
    spec: &IndexScanSpec,
) -> Result<(Vec<u8>, Option<Vec<u8>>), String> {
    let base_upper = prefix_upper_bound(base);
    if let Some(ref pfx) = spec.like_prefix {
        let (lo_part, hi_part) = if def.uses_composite_codec() {
            encode_like_prefix_bounds(pfx.as_bytes(), spec.range_col_asc)
        } else {
            let mut enc = codec::encode_key(&Value::Str(pfx.clone()))?;
            if enc.last() == Some(&0x00) {
                enc.pop();
            }
            let up = prefix_upper_bound(&enc);
            (enc, up)
        };
        let mut lo = base.to_vec();
        lo.extend_from_slice(&lo_part);
        let hi = match hi_part {
            Some(hp) => {
                let mut h = base.to_vec();
                h.extend_from_slice(&hp);
                Some(h)
            }
            None => base_upper,
        };
        return Ok((lo, hi));
    }

    // Map SQL lower/upper to byte-order lo/hi (DESC flips lower <-> upper).
    let (byte_lo, byte_hi) = if spec.range_col_asc {
        (spec.range_lo.as_ref(), spec.range_hi.as_ref())
    } else {
        (spec.range_hi.as_ref(), spec.range_lo.as_ref())
    };

    let start = match byte_lo {
        None => base.to_vec(),
        Some((b, true)) => {
            let mut s = base.to_vec();
            s.extend_from_slice(b);
            s
        }
        Some((b, false)) => {
            let mut s = base.to_vec();
            s.extend_from_slice(b);
            match prefix_upper_bound(&s) {
                Some(next) => next,
                None => return Ok((vec![0xFF], Some(vec![0x00]))), // empty
            }
        }
    };
    let end = match byte_hi {
        None => base_upper,
        Some((b, true)) => {
            let mut e = base.to_vec();
            e.extend_from_slice(b);
            prefix_upper_bound(&e)
        }
        Some((b, false)) => {
            let mut e = base.to_vec();
            e.extend_from_slice(b);
            Some(e)
        }
    };
    Ok((start, end))
}

fn extract_pk(
    schema: &TableSchema,
    def: &IndexDef,
    cols: &[IndexColDef],
    tail: &[u8],
    val: &[u8],
) -> Result<Vec<u8>, String> {
    if def.unique {
        return Ok(val.to_vec());
    }
    if def.uses_composite_codec() {
        let (_, pk_slice) = decode_composite_values(schema, cols, tail)?;
        Ok(pk_slice.to_vec())
    } else {
        let pos = schema
            .column_index(&def.column)
            .ok_or_else(|| format!("missing index column '{}'", def.column))?;
        let (_, pk_slice) = codec::decode_key(tail, schema.columns[pos].sql_type)?;
        Ok(pk_slice.to_vec())
    }
}

fn decode_covering_row(
    schema: &TableSchema,
    def: &IndexDef,
    cols: &[IndexColDef],
    tail: &[u8],
    val: &[u8],
) -> Result<Vec<Value>, String> {
    let mut row_vals = vec![Value::Null; schema.columns.len()];
    let (col_vals, pk_bytes): (Vec<Value>, &[u8]) = if def.uses_composite_codec() {
        let (vals, rest) = decode_composite_values(schema, cols, tail)?;
        let pk_slice = if def.unique { val } else { rest };
        (vals, pk_slice)
    } else {
        let pos = schema
            .column_index(&def.column)
            .ok_or_else(|| format!("missing index column '{}'", def.column))?;
        let (v, rest) = codec::decode_key(tail, schema.columns[pos].sql_type)?;
        let pk_slice = if def.unique { val } else { rest };
        (vec![v], pk_slice)
    };
    for (col, v) in cols.iter().zip(col_vals) {
        if let Some(pos) = schema.column_index(&col.name) {
            row_vals[pos] = v;
        }
    }
    if !pk_bytes.is_empty() {
        if let Ok(pk_vals) = row::pk_decode_row(pk_bytes, schema) {
            for (pk_name, pv) in schema.pk.iter().zip(pk_vals) {
                if let Some(pos) = schema.column_index(pk_name) {
                    row_vals[pos] = pv;
                }
            }
        }
    }
    Ok(row_vals)
}

/// Count matching index keys directly in `[scan_start, scan_end)` without
/// decoding rows or extracting PKs (`T02` zero-allocation `COUNT(*)`).
pub fn count_index_scan(
    store: &Store,
    schema: &TableSchema,
    def: &IndexDef,
    spec: &IndexScanSpec,
) -> Result<u64, String> {
    let kind = if def.unique {
        KIND_SQL_UNIQUE_INDEX
    } else {
        KIND_SQL_INDEX
    };
    let ns_id = index_ns_id(schema, def);
    let head = keys::index_prefix_for(schema, ns_id, kind);
    let mut base = head.clone();
    base.extend_from_slice(&spec.eq_prefix);

    let (scan_start, scan_end) = compute_byte_bounds(def, &base, spec)?;
    if let Some(ref end) = scan_end {
        if scan_start >= *end {
            return Ok(0);
        }
    }

    let mut count = 0u64;
    let upper = scan_end.as_deref().unwrap_or(&[]);
    let ordered = schema.ordered_native;
    ops::for_each_range(store, &scan_start, upper, &mut |k: &[u8], _v: &[u8]| {
        if ordered {
            if k.len() > head.len() && k.starts_with(&head) {
                count += 1;
            }
        } else if let Some((parsed_kind, tid, cpos, _tail)) = keys::parse_index_key(k) {
            if parsed_kind == kind && tid == schema.id && cpos == ns_id {
                count += 1;
            }
        }
        true
    })?;
    Ok(count)
}
