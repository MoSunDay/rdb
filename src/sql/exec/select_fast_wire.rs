//! Wire-level fast point/range SQL read helper (split from `select_fast.rs` in `20-4`).

use super::*;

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
