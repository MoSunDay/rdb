//! Zero-overhead PK point / `IN` / dense integer range & single-column `UNIQUE`
//! index point fast path (`06-3` + `T07`).
//!
//! Fires for clean single-table reads (autocommit AND clean read-only txns with
//! zero staged writes/DDL; `UNIQUE` index path autocommit-only), using
//! `latest_key` shadow reads, batched `multi_get_physical`, and `T03` projected
//! column decoding.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::sql::exec::expr::coerce;
use crate::sql::exec::{ColMeta, SqlSession};
use crate::sql::parse::ast::{BinOp, Expr, Query, SelectItem, TableRef};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::parse::order_limit::limit_u64;
use crate::sql::plan::range_scan::{
    encode_bound_val, execute_index_scan, IndexScanSpec, ScanResult,
};
use crate::sql::storage::catalog;
use crate::sql::storage::latest::{decode_shadow, latest_key};
use crate::sql::storage::row;
use crate::sql::storage::row_proj::decode_version_projected;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::state::Shared;
use crate::store::Store;

const MAX_DENSE_MGET_SPAN: i64 = 256;
const MAX_FAST_IN_KEYS: usize = 8192;

fn eval_const_lit(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Lit(v) => Some(v.clone()),
        Expr::Neg(inner) => match eval_const_lit(inner)? {
            Value::Int(i) => i.checked_neg().map(Value::Int),
            Value::Double(d) => Some(Value::Double(-d)),
            _ => None,
        },
        _ => None,
    }
}

fn col_matches(expr: &Expr, col_name: &str, alias: Option<&str>, tbl_name: &str) -> bool {
    match expr {
        Expr::Col { table, name } => {
            name.eq_ignore_ascii_case(col_name)
                && match table {
                    None => true,
                    Some(t) => {
                        t.eq_ignore_ascii_case(alias.unwrap_or(tbl_name))
                            || t.eq_ignore_ascii_case(tbl_name)
                    }
                }
        }
        _ => false,
    }
}

type ResolvedProjection = (Vec<ColMeta>, Vec<usize>, Option<Vec<bool>>);

fn resolve_projection(
    items: &[SelectItem],
    schema: &TableSchema,
    alias: Option<&str>,
) -> Option<ResolvedProjection> {
    let mut metas = Vec::with_capacity(items.len());
    let mut idxs = Vec::with_capacity(items.len());
    let mut mask = vec![false; schema.columns.len()];
    for item in items {
        match item {
            SelectItem::Wildcard => {
                for (i, c) in schema.columns.iter().enumerate() {
                    if c.name == "_rdb_rowid" {
                        continue;
                    }
                    metas.push(ColMeta {
                        table: schema.name.clone(),
                        name: c.name.clone(),
                        sql_type: c.sql_type,
                        nullable: c.nullable,
                        primary: schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name)),
                    });
                    idxs.push(i);
                    mask[i] = true;
                }
            }
            SelectItem::Expr {
                expr: Expr::Col { table, name },
                alias: col_alias,
            } => {
                if let Some(t) = table {
                    if !t.eq_ignore_ascii_case(alias.unwrap_or(&schema.name))
                        && !t.eq_ignore_ascii_case(&schema.name)
                    {
                        return None;
                    }
                }
                let idx = schema.column_index(name)?;
                let c = &schema.columns[idx];
                metas.push(ColMeta {
                    table: schema.name.clone(),
                    name: col_alias.clone().unwrap_or_else(|| c.name.clone()),
                    sql_type: c.sql_type,
                    nullable: c.nullable,
                    primary: schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name)),
                });
                idxs.push(idx);
                mask[idx] = true;
            }
            _ => return None,
        }
    }
    let proj_mask = (!mask.iter().all(|&b| b)).then_some(mask);
    Some((metas, idxs, proj_mask))
}

#[inline]
fn project_row(values: Vec<Value>, idxs: &[usize]) -> Vec<Value> {
    if idxs.len() == values.len() && idxs.iter().enumerate().all(|(p, &i)| p == i) {
        return values;
    }
    let mut out = Vec::with_capacity(idxs.len());
    for &i in idxs {
        out.push(values.get(i).cloned().unwrap_or(Value::Null));
    }
    out
}

#[inline]
fn latest_int_key(table_id: u32, id: i64) -> [u8; 14] {
    let mut key = [0u8; 14];
    key[0] = crate::sql::storage::latest::LATEST_ROW_TAG;
    key[1..5].copy_from_slice(&table_id.to_be_bytes());
    key[5] = 0x02;
    let enc = (id as u64) ^ (1u64 << 63);
    key[6..14].copy_from_slice(&enc.to_be_bytes());
    key
}

fn decode_row_fast(
    schema: &TableSchema,
    raw: &[u8],
    mask: Option<&[bool]>,
) -> Result<(u8, Vec<Value>), String> {
    match mask {
        Some(m) => decode_version_projected(schema, raw, m),
        None => row::decode_version(schema, raw),
    }
}

fn fetch_pk_shadow_single(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    pk_bytes: &[u8],
    idxs: &[usize],
    mask: Option<&[bool]>,
) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let sk = latest_key(schema.id, pk_bytes);
    let buf = match crate::store::get_physical_bytes(store, &sk) {
        Ok(Some(b)) => b,
        Ok(None) => return None,
        Err(e) => return Some(Err(SqlError::from(e))),
    };
    let (ts, raw) = decode_shadow(&buf)?;
    if ts > read_ts || row::is_prepared(raw) {
        return None;
    }
    match decode_row_fast(schema, raw, mask) {
        Ok((h, vals)) if h == row::HEADER_LIVE => Some(Ok(vec![project_row(vals, idxs)])),
        Ok(_) => Some(Ok(Vec::new())),
        Err(e) => Some(Err(SqlError::from(e))),
    }
}

fn try_point_pk(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lit: &Value,
    idxs: &[usize],
    mask: Option<&[bool]>,
) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let pk_idx = schema.column_index(&schema.pk[0])?;
    let coerced = coerce(lit.clone(), schema.columns[pk_idx].sql_type).ok()?;
    if matches!(coerced, Value::Null) {
        return Some(Ok(Vec::new()));
    }
    let pk_bytes = row::pk_encode(&coerced).ok()?;
    fetch_pk_shadow_single(store, schema, read_ts, &pk_bytes, idxs, mask)
}

fn try_pk_in_mget(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lits: &[Expr],
    limit: Option<usize>,
    idxs: &[usize],
    mask: Option<&[bool]>,
) -> Option<SqlResult<Vec<Vec<Value>>>> {
    if lits.len() > MAX_FAST_IN_KEYS {
        return None;
    }
    let pk_idx = schema.column_index(&schema.pk[0])?;
    let pk_ty = schema.columns[pk_idx].sql_type;
    let mut uniq_pks: BTreeSet<Vec<u8>> = BTreeSet::new();
    for item in lits {
        let v = eval_const_lit(item)?;
        if matches!(v, Value::Null) {
            continue;
        }
        let coerced = coerce(v, pk_ty).ok()?;
        uniq_pks.insert(row::pk_encode(&coerced).ok()?);
    }
    if uniq_pks.is_empty() {
        return Some(Ok(Vec::new()));
    }
    let ordered: Vec<Vec<u8>> = uniq_pks.into_iter().collect();
    let mut out = Vec::with_capacity(ordered.len().min(limit.unwrap_or(ordered.len())));
    for chunk in ordered.chunks(512) {
        let skeys: Vec<Vec<u8>> = chunk.iter().map(|pk| latest_key(schema.id, pk)).collect();
        let fetched = match crate::store::multi_get_physical_bytes(store, &skeys) {
            Ok(v) => v,
            Err(e) => return Some(Err(SqlError::from(e))),
        };
        for maybe_buf in fetched {
            let Some(buf) = maybe_buf else {
                continue;
            };
            let (ts, raw) = decode_shadow(&buf)?;
            if ts > read_ts || row::is_prepared(raw) {
                return None;
            }
            match decode_row_fast(schema, raw, mask) {
                Ok((h, vals)) if h == row::HEADER_LIVE => {
                    out.push(project_row(vals, idxs));
                    if let Some(lim) = limit {
                        if out.len() >= lim {
                            return Some(Ok(out));
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => return Some(Err(SqlError::from(e))),
            }
        }
    }
    Some(Ok(out))
}

#[allow(clippy::too_many_arguments)]
fn try_unique_index_point(
    store: &Store,
    schema: &TableSchema,
    alias: Option<&str>,
    read_ts: u64,
    left: &Expr,
    right: &Expr,
    idxs: &[usize],
    mask: Option<&[bool]>,
) -> Option<SqlResult<Vec<Vec<Value>>>> {
    for def in &schema.indexes {
        if !def.unique || def.vector.is_some() || def.predicate.is_some() {
            continue;
        }
        let cols = def.effective_columns();
        if cols.len() != 1 || cols[0].expr_sql.is_some() {
            continue;
        }
        let col = &cols[0];
        let lit = if col_matches(left, &col.name, alias, &schema.name) {
            eval_const_lit(right)
        } else if col_matches(right, &col.name, alias, &schema.name) {
            eval_const_lit(left)
        } else {
            None
        };
        let Some(v) = lit else {
            continue;
        };
        if matches!(v, Value::Null) {
            return Some(Ok(Vec::new()));
        }
        let cidx = schema.column_index(&col.name)?;
        let coerced = coerce(v, schema.columns[cidx].sql_type).ok()?;
        let eq_prefix = encode_bound_val(def, col, &coerced).ok()?;
        let spec = IndexScanSpec {
            eq_prefix,
            range_lo: None,
            range_hi: None,
            like_prefix: None,
            range_col_asc: col.asc,
            reverse: false,
            limit: Some(1),
            max_pks: Some(1),
            covering: false,
        };
        let Ok(ScanResult::Pks(pks)) = execute_index_scan(store, schema, def, &spec) else {
            return None;
        };
        let Some(pk_bytes) = pks.first() else {
            return Some(Ok(Vec::new()));
        };
        return fetch_pk_shadow_single(store, schema, read_ts, pk_bytes, idxs, mask);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn try_dense_int_range(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: i64,
    hi: i64,
    limit: Option<usize>,
    idxs: &[usize],
    mask: Option<&[bool]>,
) -> Option<SqlResult<Vec<Vec<Value>>>> {
    if hi < lo {
        return Some(Ok(Vec::new()));
    }
    let span = hi.checked_sub(lo)?;
    if span > MAX_DENSE_MGET_SPAN {
        return None;
    }
    let count = (span as usize) + 1;
    let mut key_buf = Vec::with_capacity(count * 14);
    for id in lo..=hi {
        key_buf.extend_from_slice(&latest_int_key(schema.id, id));
    }
    let refs: Vec<&[u8]> = key_buf.as_chunks::<14>().0.iter().map(|k| k.as_slice()).collect();
    let fetched = match crate::store::multi_get_physical_slices(store, &refs) {
        Ok(v) => v,
        Err(e) => return Some(Err(SqlError::from(e))),
    };
    let mut out = Vec::with_capacity(limit.map_or(count, |l| l.min(count)));
    for maybe_buf in fetched {
        let Some(buf) = maybe_buf else {
            continue;
        };
        let (ts, raw) = decode_shadow(&buf)?;
        if ts > read_ts || row::is_prepared(raw) {
            return None;
        }
        match decode_row_fast(schema, raw, mask) {
            Ok((h, vals)) if h == row::HEADER_LIVE => {
                out.push(project_row(vals, idxs));
                if let Some(lim) = limit {
                    if out.len() >= lim {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Some(Err(SqlError::from(e))),
        }
    }
    Some(Ok(out))
}

/// Attempt zero-overhead single-table PK point / `IN` / dense range or
/// autocommit `UNIQUE` index point execution.
pub type FastSelectOut = SqlResult<(Vec<ColMeta>, Vec<Vec<Value>>)>;

pub fn try_fast_select(
    shared: &Shared,
    read_ts: u64,
    is_autocommit: bool,
    q: &Query,
) -> Option<FastSelectOut> {
    if q.distinct
        || !q.group_by.is_empty()
        || q.having.is_some()
        || q.lock.is_some()
        || q.offset != crate::sql::parse::ast::LimitValue::Const(0)
    {
        return None;
    }
    let TableRef::Table {
        name,
        alias,
        index_hint,
    } = &q.from
    else {
        return None;
    };
    if !matches!(index_hint, crate::sql::parse::ast::IndexHint::Auto) {
        return None;
    }
    if crate::sql::dist::gather::headline(shared, &q.from).is_some() {
        return None;
    }
    let schema = match catalog::lookup_arc(shared, name) {
        Ok(Some(s)) => s,
        _ => return None,
    };
    if !schema.ordered_native
        || schema.engine.is_columnar()
        || schema.pk.len() != 1
        || shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
    {
        return None;
    }
    let (metas, idxs, proj_mask) = resolve_projection(&q.items, &schema, alias.as_deref())?;
    let mask = proj_mask.as_deref();
    let pk_name = &schema.pk[0];
    let filter = q.filter.as_ref()?;
    let limit = match &q.limit {
        Some(e) => Some(limit_u64(e).ok()? as usize),
        None => None,
    };

    // Case 1: WHERE pk = <lit> or autocommit WHERE unique_col = <lit>
    if q.order_by.is_empty() {
        if let Expr::BinaryOp {
            left,
            op: BinOp::Eq,
            right,
        } = filter
        {
            let lit = if col_matches(left, pk_name, alias.as_deref(), &schema.name) {
                eval_const_lit(right)
            } else if col_matches(right, pk_name, alias.as_deref(), &schema.name) {
                eval_const_lit(left)
            } else {
                None
            };
            if let Some(v) = lit {
                if limit == Some(0) {
                    return Some(Ok((metas, Vec::new())));
                }
                return Some(
                    try_point_pk(&shared.store, &schema, read_ts, &v, &idxs, mask)?
                        .map(|r| (metas, r)),
                );
            }
            if is_autocommit {
                if limit == Some(0) {
                    return Some(Ok((metas, Vec::new())));
                }
                if let Some(res) = try_unique_index_point(
                    &shared.store,
                    &schema,
                    alias.as_deref(),
                    read_ts,
                    left,
                    right,
                    &idxs,
                    mask,
                ) {
                    return Some(res.map(|r| (metas, r)));
                }
            }
        }
    }

    let order_ok = q.order_by.is_empty()
        || (q.order_by.len() == 1
            && q.order_by[0].asc
            && col_matches(&q.order_by[0].expr, pk_name, alias.as_deref(), &schema.name));
    if !order_ok {
        return None;
    }

    // Case 2: WHERE pk IN (<lit>, ...) [ORDER BY pk ASC] [LIMIT K]
    if let Expr::InList {
        expr,
        list,
        negated: false,
    } = filter
    {
        if col_matches(expr, pk_name, alias.as_deref(), &schema.name) {
            if limit == Some(0) {
                return Some(Ok((metas, Vec::new())));
            }
            return Some(
                try_pk_in_mget(&shared.store, &schema, read_ts, list, limit, &idxs, mask)?
                    .map(|r| (metas, r)),
            );
        }
    }

    // Case 3: WHERE pk BETWEEN <lo> AND <hi> [ORDER BY pk ASC] [LIMIT K]
    let pk_idx = schema.column_index(pk_name)?;
    if schema.columns[pk_idx].sql_type != SqlType::Int {
        return None;
    }
    if let Expr::Between {
        expr,
        low,
        high,
        negated: false,
    } = filter
    {
        if col_matches(expr, pk_name, alias.as_deref(), &schema.name) {
            if let (Some(Value::Int(lo)), Some(Value::Int(hi))) =
                (eval_const_lit(low), eval_const_lit(high))
            {
                if limit == Some(0) {
                    return Some(Ok((metas, Vec::new())));
                }
                return Some(
                    try_dense_int_range(
                        &shared.store,
                        &schema,
                        read_ts,
                        lo,
                        hi,
                        limit,
                        &idxs,
                        mask,
                    )?
                    .map(|r| (metas, r)),
                );
            }
        }
    }
    None
}

/// Zero-AST, zero-`TableSchema`-clone, zero-`ColMeta`-alloc fast read path for
/// MySQL Wire (`mysql_point`, `mysql_range`) and PGWire (`pgwire_500_reads`) (`19-4`).
pub type FastWireRead = SqlResult<(Arc<TableSchema>, Option<Vec<usize>>, Vec<Vec<Value>>)>;

fn parse_i64_tok(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 20 {
        return None;
    }
    let b = s.as_bytes();
    let start = usize::from(b[0] == b'-');
    if start == b.len() || !b[start..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.parse::<i64>().ok()
}

fn is_plain_ident(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

pub fn col_metas_for_wire(schema: &TableSchema, proj: Option<&[usize]>) -> Vec<ColMeta> {
    let mk = |c: &crate::sql::storage::schema::ColumnDef| ColMeta {
        table: schema.name.clone(),
        name: c.name.clone(),
        sql_type: c.sql_type,
        nullable: c.nullable,
        primary: schema.pk.iter().any(|p| p.eq_ignore_ascii_case(&c.name)),
    };
    match proj {
        None => schema.columns.iter().map(mk).collect(),
        Some(idxs) => idxs.iter().map(|&i| mk(&schema.columns[i])).collect(),
    }
}

pub fn try_fast_wire_read(shared: &Shared, sess: &SqlSession, trimmed: &str) -> Option<FastWireRead> {
    if sess.txn.is_some() || (!sess.db.is_empty() && !sess.db.eq_ignore_ascii_case("rdb")) {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 24
        || !bytes[..6].eq_ignore_ascii_case(b"SELECT")
        || !bytes[6].is_ascii_whitespace()
    {
        return None;
    }
    let mut it = trimmed.split_ascii_whitespace();
    let _sel = it.next()?;
    let proj_tok = it.next()?;
    let from_kw = it.next()?;
    if !from_kw.eq_ignore_ascii_case("FROM") {
        return None;
    }
    let tbl_tok = it.next()?;
    if !is_plain_ident(tbl_tok) {
        return None;
    }
    let where_kw = it.next()?;
    if !where_kw.eq_ignore_ascii_case("WHERE") {
        return None;
    }
    let col_tok = it.next()?;
    if !is_plain_ident(col_tok) {
        return None;
    }
    let op_tok = it.next()?;
    let is_star = proj_tok == "*";
    if !is_star && !is_plain_ident(proj_tok) {
        return None;
    }
    let (lo, hi) = if op_tok == "=" {
        let val_tok = it.next()?;
        if it.next().is_some() {
            return None;
        }
        let pk = parse_i64_tok(val_tok)?;
        (pk, pk)
    } else if op_tok.eq_ignore_ascii_case("BETWEEN") {
        let lo_tok = it.next()?;
        let and_kw = it.next()?;
        if !and_kw.eq_ignore_ascii_case("AND") {
            return None;
        }
        let hi_tok = it.next()?;
        if it.next().is_some() {
            return None;
        }
        (parse_i64_tok(lo_tok)?, parse_i64_tok(hi_tok)?)
    } else {
        return None;
    };

    let schema = catalog::lookup_arc(shared, tbl_tok).ok()??;
    if !schema.ordered_native
        || schema.engine.is_columnar()
        || schema.pk.len() != 1
        || !schema.pk[0].eq_ignore_ascii_case(col_tok)
        || shared.sql_ts.is_shadow_invalidated(&shared.store, schema.id)
    {
        return None;
    }
    if crate::sql::dist::gather::gatherable_by_name(shared).is_some()
    {
        return None;
    }
    let pk_idx = schema.column_index(&schema.pk[0])?;
    if schema.columns[pk_idx].sql_type != SqlType::Int {
        return None;
    }

    let (proj_opt, mask_opt): (Option<Vec<usize>>, Option<Vec<bool>>) = if is_star {
        if schema.columns.iter().any(|c| c.name == "_rdb_rowid") {
            let idxs: Vec<usize> = schema
                .columns
                .iter()
                .enumerate()
                .filter_map(|(i, c)| (c.name != "_rdb_rowid").then_some(i))
                .collect();
            let mut m = vec![false; schema.columns.len()];
            for &i in &idxs {
                m[i] = true;
            }
            (Some(idxs), Some(m))
        } else {
            (None, None)
        }
    } else {
        let idx = schema.column_index(proj_tok)?;
        let mut m = vec![false; schema.columns.len()];
        m[idx] = true;
        (Some(vec![idx]), Some(m))
    };

    shared.sql_ts.sync_cursor_frontier();
    let read_ts = shared.sql_ts.now();

    let rows = if lo == hi {
        let key = latest_int_key(schema.id, lo);
        let buf = match crate::store::get_physical_bytes(&shared.store, &key) {
            Ok(Some(b)) => b,
            Ok(None) => return None,
            Err(e) => return Some(Err(SqlError::from(e))),
        };
        let (ts, raw) = decode_shadow(&buf)?;
        if ts > read_ts || row::is_prepared(raw) {
            return None;
        }
        match decode_row_fast(&schema, raw, mask_opt.as_deref()) {
            Ok((h, vals)) if h == row::HEADER_LIVE => match &proj_opt {
                None => vec![vals],
                Some(idxs) => vec![project_row(vals, idxs)],
            },
            Ok(_) => Vec::new(),
            Err(e) => return Some(Err(SqlError::from(e))),
        }
    } else {
        if hi < lo {
            return Some(Ok((schema, proj_opt, Vec::new())));
        }
        let span = hi.checked_sub(lo)?;
        if span > MAX_DENSE_MGET_SPAN {
            return None;
        }
        let count = (span as usize) + 1;
        let mut key_buf = Vec::with_capacity(count * 14);
        for id in lo..=hi {
            key_buf.extend_from_slice(&latest_int_key(schema.id, id));
        }
        let refs: Vec<&[u8]> = key_buf.as_chunks::<14>().0.iter().map(|k| k.as_slice()).collect();
        let fetched = match crate::store::multi_get_physical_slices(&shared.store, &refs) {
            Ok(v) => v,
            Err(e) => return Some(Err(SqlError::from(e))),
        };
        let mut out = Vec::with_capacity(count);
        for maybe_buf in fetched {
            let Some(buf) = maybe_buf else {
                continue;
            };
            let (ts, raw) = decode_shadow(&buf)?;
            if ts > read_ts || row::is_prepared(raw) {
                return None;
            }
            match decode_row_fast(&schema, raw, mask_opt.as_deref()) {
                Ok((h, vals)) if h == row::HEADER_LIVE => match &proj_opt {
                    None => out.push(vals),
                    Some(idxs) => out.push(project_row(vals, idxs)),
                },
                Ok(_) => {}
                Err(e) => return Some(Err(SqlError::from(e))),
            }
        }
        out
    };
    Some(Ok((schema, proj_opt, rows)))
}
