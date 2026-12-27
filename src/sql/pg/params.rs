//! PostgreSQL `$1..$N` lexical parameter scanner/rewriter and side-effect-free
//! `Describe` column metadata inference (pure functions).

use crate::sql::parse::ast::{Expr, Query, QueryBody, SelectItem, Statement, TableRef};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::state::Shared;

use super::types::sql_type_to_pg;
use super::wire::PgColDesc;

/// Rewritten PG statement ready for `parse_statement` + `bind_placeholders`.
#[derive(Debug, Clone)]
pub struct RewrittenPgSql {
    pub sql: String,
    /// For each sequential `?` emitted in `sql`, the 1-based PG `$N` index.
    pub param_indices: Vec<usize>,
    /// Highest `$N` index referenced (`0` when no placeholders appear).
    pub max_param: usize,
}

/// Scan `sql` outside quoted literals/identifiers, dollar-quoted strings, and
/// comments, replacing every `$N` (1-based) or bare `?` placeholder with
/// sequential `?` markers while recording their 1-based parameter indices.
pub fn rewrite_pg_sql(sql: &str) -> Result<RewrittenPgSql, String> {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut indices = Vec::new();
    let mut next_pos = 0usize;
    let mut max_param = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(end) = skip_pg_literal_or_comment(bytes, i) {
            out.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        let b = bytes[i];
        if b == b'$' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digits = std::str::from_utf8(&bytes[i + 1..j]).unwrap_or("");
            let idx = digits
                .parse::<usize>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| format!("invalid parameter placeholder '${digits}'"))?;
            max_param = max_param.max(idx);
            next_pos = next_pos.max(idx);
            out.push('?');
            indices.push(idx);
            i = j;
            continue;
        }
        if b == b'?' {
            next_pos += 1;
            max_param = max_param.max(next_pos);
            out.push('?');
            indices.push(next_pos);
            i += 1;
            continue;
        }
        let Some(ch) = sql[i..].chars().next() else { break; };
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(RewrittenPgSql {
        sql: out,
        param_indices: indices,
        max_param,
    })
}

/// Materialize ordered [`Value`] vector matching `rewritten.param_indices` from
/// client-supplied 0-based `params`.
pub fn bind_pg_values(rewritten: &RewrittenPgSql, params: &[Value]) -> Result<Vec<Value>, String> {
    if params.len() < rewritten.max_param {
        return Err(format!(
            "bind message supplies {} parameters, but prepared statement requires {}",
            params.len(),
            rewritten.max_param
        ));
    }
    let mut out = Vec::with_capacity(rewritten.param_indices.len());
    for &idx in &rewritten.param_indices {
        out.push(params[idx - 1].clone());
    }
    Ok(out)
}

/// True iff `stmt` returns a rowset (`SELECT`, `EXPLAIN`, `SHOW`, or DML with
/// `RETURNING`).
pub fn stmt_returns_rows(stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(_)
        | Statement::SelectCompound(_)
        | Statement::Explain(_)
        | Statement::ExplainQueryPlan(_)
        | Statement::ShowTables
        | Statement::ShowColumns(_)
        | Statement::ShowFullColumns(_)
        | Statement::ShowIndexes(_)
        | Statement::ShowCreateTable(_)
        | Statement::ShowDatabases
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. }
        | Statement::Pragma { is_set: false, .. } => true,
        Statement::Insert { returning, .. }
        | Statement::Update { returning, .. }
        | Statement::Delete { returning, .. } => !returning.is_empty(),
        _ => false,
    }
}

/// Best-effort side-effect-free `RowDescription` inference for `Describe('S')`
/// and DML `RETURNING` portals.
pub fn infer_describe_cols(shared: &Shared, stmt: &Statement, fmts: &[i16]) -> Vec<PgColDesc> {
    match stmt {
        Statement::Select(q) => infer_query_cols(shared, q, fmts),
        Statement::SelectCompound(cq) => match &cq.body {
            QueryBody::Select(q) => infer_query_cols(shared, q, fmts),
            _ => Vec::new(),
        },
        Statement::Insert {
            table, returning, ..
        }
        | Statement::Update {
            table, returning, ..
        }
        | Statement::Delete {
            table, returning, ..
        } if !returning.is_empty() => {
            let schema = catalog::lookup(shared, table).ok().flatten();
            infer_items_cols(schema.as_ref(), returning, fmts)
        }
        _ => Vec::new(),
    }
}

/// Resolve the result format code (`0` text / `1` binary) for column `col_idx`
/// per PostgreSQL `Bind` format-code rules.
pub fn result_fmt_for(fmts: &[i16], col_idx: usize) -> i16 {
    match fmts.len() {
        0 => 0,
        1 => fmts[0],
        _ => fmts.get(col_idx).copied().unwrap_or(0),
    }
}

fn infer_query_cols(shared: &Shared, q: &Query, fmts: &[i16]) -> Vec<PgColDesc> {
    let schema = match &q.from {
        TableRef::Table { name, .. } => catalog::lookup(shared, name).ok().flatten(),
        _ => None,
    };
    infer_items_cols(schema.as_ref(), &q.items, fmts)
}

fn infer_items_cols(
    schema: Option<&TableSchema>,
    items: &[SelectItem],
    fmts: &[i16],
) -> Vec<PgColDesc> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard => {
                if let Some(s) = schema {
                    for col in &s.columns {
                        let (oid, type_len) = sql_type_to_pg(col.sql_type);
                        let format = result_fmt_for(fmts, out.len());
                        out.push(PgColDesc {
                            name: col.name.clone(),
                            oid,
                            type_len,
                            format,
                        });
                    }
                }
            }
            SelectItem::Expr { expr, alias } => {
                let (name, ty) = infer_expr_col(schema, expr, alias.as_deref(), out.len());
                let (oid, type_len) = sql_type_to_pg(ty);
                let format = result_fmt_for(fmts, out.len());
                out.push(PgColDesc {
                    name,
                    oid,
                    type_len,
                    format,
                });
            }
        }
    }
    out
}

fn infer_expr_col(
    schema: Option<&TableSchema>,
    expr: &Expr,
    alias: Option<&str>,
    pos: usize,
) -> (String, SqlType) {
    match expr {
        Expr::Col { name, .. } => {
            let ty = schema
                .and_then(|s| s.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)))
                .map_or(SqlType::VarChar, |c| c.sql_type);
            (alias.unwrap_or(name).to_string(), ty)
        }
        Expr::Lit(Value::Int(_)) => (alias.unwrap_or("?column?").to_string(), SqlType::Int),
        Expr::Lit(Value::Double(_)) => (alias.unwrap_or("?column?").to_string(), SqlType::Double),
        Expr::Lit(Value::Bool(_)) => (alias.unwrap_or("?column?").to_string(), SqlType::Bool),
        _ => (
            alias
                .map(str::to_string)
                .unwrap_or_else(|| format!("col_{}", pos + 1)),
            SqlType::VarChar,
        ),
    }
}

fn skip_pg_literal_or_comment(bytes: &[u8], i: usize) -> Option<usize> {
    let b = bytes[i];
    if matches!(b, b'\'' | b'"' | b'`') {
        let mut j = i + 1;
        while j < bytes.len() {
            if bytes[j] == b {
                if bytes.get(j + 1) == Some(&b) {
                    j += 2;
                    continue;
                }
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(bytes.len());
    }
    if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
        let mut j = i + 2;
        while j < bytes.len() && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(if j < bytes.len() { j + 1 } else { bytes.len() });
    }
    if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
        let mut j = i + 2;
        while j + 1 < bytes.len() {
            if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                return Some(j + 2);
            }
            j += 1;
        }
        return Some(bytes.len());
    }
    // Dollar-quoted strings `$$...$$` or `$tag$...$tag$` (never `$1`).
    if b == b'$' && !bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        if let Some(tag_end) = scan_dollar_tag(bytes, i) {
            let tag = &bytes[i..=tag_end];
            let rest = &bytes[tag_end + 1..];
            if let Some(pos) = rest.windows(tag.len()).position(|w| w == tag) {
                return Some(tag_end + 1 + pos + tag.len());
            }
            return Some(bytes.len());
        }
    }
    None
}

fn scan_dollar_tag(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start + 1;
    while j < bytes.len() {
        let c = bytes[j];
        if c == b'$' {
            return Some(j);
        }
        if !(c.is_ascii_alphanumeric() || c == b'_') {
            return None;
        }
        j += 1;
    }
    None
}
