//! Single-pass fast parser for multi-row literal `INSERT INTO tbl [(cols)] VALUES (...), ...` (`13-2`).
//!
//! Strictly conservative: returns `None` to fall back transparently to `sqlparser`
//! whenever any non-literal expression, SQL comment, placeholder (`?`), `ON CONFLICT`,
//! `ON DUPLICATE`, `RETURNING`, `DEFAULT`, or complex token is encountered.

use crate::sql::parse::ast::{ConflictAction, Expr, InsertSource, Statement};
use crate::sql::storage::schema::Value;

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn match_kw(b: &[u8], i: usize, kw: &[u8]) -> Option<usize> {
    let end = i + kw.len();
    if end > b.len() {
        return None;
    }
    if !b[i..end].eq_ignore_ascii_case(kw) {
        return None;
    }
    if end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
        return None;
    }
    Some(end)
}

fn parse_ident(b: &[u8], i: usize) -> Option<(String, usize)> {
    let i = skip_ws(b, i);
    if i >= b.len() {
        return None;
    }
    if b[i] == b'`' || b[i] == b'"' {
        let q = b[i];
        let start = i + 1;
        let mut p = start;
        while p < b.len() && b[p] != q {
            p += 1;
        }
        if p >= b.len() || p == start {
            return None;
        }
        let s = std::str::from_utf8(&b[start..p]).ok()?.to_string();
        return Some((s, p + 1));
    }
    if !(b[i].is_ascii_alphabetic() || b[i] == b'_') {
        return None;
    }
    let start = i;
    let mut p = i + 1;
    while p < b.len() && (b[p].is_ascii_alphanumeric() || b[p] == b'_') {
        p += 1;
    }
    let s = std::str::from_utf8(&b[start..p]).ok()?.to_string();
    Some((s, p))
}

fn parse_lit(b: &[u8], i: usize) -> Option<(Expr, usize)> {
    let i = skip_ws(b, i);
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'\'' => {
            let mut p = i + 1;
            let mut s = Vec::new();
            while p < b.len() {
                let c = b[p];
                if c == b'\\' {
                    // Defer backslash-escaped strings to sqlparser for dialect exactness.
                    return None;
                }
                if c == b'\'' {
                    if p + 1 < b.len() && b[p + 1] == b'\'' {
                        s.push(b'\'');
                        p += 2;
                        continue;
                    }
                    let txt = String::from_utf8(s).ok()?;
                    return Some((Expr::Lit(Value::Str(txt)), p + 1));
                }
                s.push(c);
                p += 1;
            }
            None
        }
        b'-' | b'0'..=b'9' => {
            let start = i;
            let mut p = if b[i] == b'-' { i + 1 } else { i };
            let mut has_digit = false;
            let mut is_float = false;
            while p < b.len() && b[p].is_ascii_digit() {
                has_digit = true;
                p += 1;
            }
            if !has_digit {
                return None;
            }
            if p < b.len() && b[p] == b'.' {
                is_float = true;
                p += 1;
                while p < b.len() && b[p].is_ascii_digit() {
                    p += 1;
                }
            }
            if p < b.len() && (b[p] == b'e' || b[p] == b'E') {
                return None;
            }
            // Reject arithmetic expressions like `1 + 2`
            let after = skip_ws(b, p);
            if after < b.len() && !matches!(b[after], b',' | b')') {
                return None;
            }
            let slice = std::str::from_utf8(&b[start..p]).ok()?;
            if is_float {
                let f: f64 = slice.parse().ok()?;
                Some((Expr::Lit(Value::Double(f)), p))
            } else {
                let n: i64 = slice.parse().ok()?;
                Some((Expr::Lit(Value::Int(n)), p))
            }
        }
        _ => {
            if let Some(end) = match_kw(b, i, b"NULL") {
                return Some((Expr::Lit(Value::Null), end));
            }
            if let Some(end) = match_kw(b, i, b"TRUE") {
                return Some((Expr::Lit(Value::Bool(true)), end));
            }
            if let Some(end) = match_kw(b, i, b"FALSE") {
                return Some((Expr::Lit(Value::Bool(false)), end));
            }
            None
        }
    }
}

/// Fast-path parser for plain `INSERT INTO <table> [(c1, c2, ...)] VALUES (...), (...)`.
pub fn try_fast_parse_insert(sql: &str) -> Option<Statement> {
    let b = sql.as_bytes();
    // Only engage on multi-row inserts (or longer literal inserts) where sqlparser cost dominates.
    if b.len() < 64 {
        return None;
    }
    let mut i = skip_ws(b, 0);
    i = match_kw(b, i, b"INSERT")?;
    i = skip_ws(b, i);
    i = match_kw(b, i, b"INTO")?;
    let (table, next) = parse_ident(b, i)?;
    i = skip_ws(b, next);
    // Reject schema-qualified `db.tbl` -> fall back to sqlparser
    if i < b.len() && b[i] == b'.' {
        return None;
    }

    let mut columns = Vec::new();
    if i < b.len() && b[i] == b'(' {
        i += 1;
        loop {
            let (col, n) = parse_ident(b, i)?;
            columns.push(col);
            i = skip_ws(b, n);
            if i < b.len() && b[i] == b',' {
                i += 1;
                continue;
            }
            if i < b.len() && b[i] == b')' {
                i += 1;
                break;
            }
            return None;
        }
        i = skip_ws(b, i);
    }

    i = match_kw(b, i, b"VALUES")?;
    i = skip_ws(b, i);

    let mut rows: Vec<Vec<Expr>> = Vec::with_capacity(64);
    let mut expected_width: Option<usize> = None;
    loop {
        if i >= b.len() || b[i] != b'(' {
            return None;
        }
        i += 1;
        let mut row = Vec::with_capacity(expected_width.unwrap_or(8));
        loop {
            let (expr, n) = parse_lit(b, i)?;
            row.push(expr);
            i = skip_ws(b, n);
            if i < b.len() && b[i] == b',' {
                i += 1;
                continue;
            }
            if i < b.len() && b[i] == b')' {
                i += 1;
                break;
            }
            return None;
        }
        if let Some(w) = expected_width {
            if row.len() != w {
                return None;
            }
        } else {
            expected_width = Some(row.len());
        }
        rows.push(row);
        i = skip_ws(b, i);
        if i < b.len() && b[i] == b',' {
            i += 1;
            i = skip_ws(b, i);
            continue;
        }
        break;
    }

    // Optional trailing semicolon + whitespace only; anything else (ON CONFLICT / RETURNING) falls back.
    if i < b.len() && b[i] == b';' {
        i = skip_ws(b, i + 1);
    }
    if i != b.len() || rows.is_empty() {
        return None;
    }

    Some(Statement::Insert {
        table,
        columns,
        source: InsertSource::Values(rows),
        conflict: ConflictAction::Error,
        returning: Vec::new(),
    })
}
