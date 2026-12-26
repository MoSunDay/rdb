//! Single-pass fast parser for multi-row literal `INSERT INTO tbl [(cols)] VALUES (...), ...` (`13-2`/`15-1`).
//!
//! Strictly conservative: returns `None` to fall back transparently to `sqlparser`
//! whenever any non-literal expression, SQL comment, placeholder (`?`), `ON CONFLICT`,
//! `ON DUPLICATE`, `RETURNING`, `DEFAULT`, or complex token is encountered.

use crate::sql::parse::ast::{ConflictAction, InsertSource, Statement};
use crate::sql::storage::schema::Value;

#[inline(always)]
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

#[inline]
fn match_kw(b: &[u8], i: usize, kw: &[u8]) -> Option<usize> {
    let end = i + kw.len();
    if end > b.len() || !b[i..end].eq_ignore_ascii_case(kw) {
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

#[inline]
fn parse_lit_val(b: &[u8], i: usize) -> Option<(Value, usize)> {
    let i = skip_ws(b, i);
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'\'' => {
            let start = i + 1;
            let mut p = start;
            while p < b.len() {
                let c = b[p];
                if c == b'\\' {
                    return None;
                }
                if c == b'\'' {
                    if p + 1 < b.len() && b[p + 1] == b'\'' {
                        // Escaped single-quote slow path: copy prefix then scan remaining bytes.
                        let mut s = Vec::with_capacity((p - start) + 16);
                        s.extend_from_slice(&b[start..p]);
                        s.push(b'\'');
                        p += 2;
                        while p < b.len() {
                            let c2 = b[p];
                            if c2 == b'\\' {
                                return None;
                            }
                            if c2 == b'\'' {
                                if p + 1 < b.len() && b[p + 1] == b'\'' {
                                    s.push(b'\'');
                                    p += 2;
                                    continue;
                                }
                                let txt = String::from_utf8(s).ok()?;
                                return Some((Value::Str(txt), p + 1));
                            }
                            s.push(c2);
                            p += 1;
                        }
                        return None;
                    }
                    let txt = std::str::from_utf8(&b[start..p]).ok()?.to_owned();
                    return Some((Value::Str(txt), p + 1));
                }
                p += 1;
            }
            None
        }
        b'0'..=b'9' => {
            let start = i;
            let mut p = i;
            let mut acc: u64 = 0;
            let mut overflow = false;
            while p < b.len() && b[p].is_ascii_digit() {
                let d = (b[p] - b'0') as u64;
                if let Some(next) = acc.checked_mul(10).and_then(|v| v.checked_add(d)) {
                    acc = next;
                } else {
                    overflow = true;
                }
                p += 1;
            }
            if p < b.len() && (b[p] == b'.' || b[p] == b'e' || b[p] == b'E') {
                if b[p] == b'e' || b[p] == b'E' {
                    return None;
                }
                p += 1;
                while p < b.len() && b[p].is_ascii_digit() {
                    p += 1;
                }
                if p < b.len() && (b[p] == b'e' || b[p] == b'E') {
                    return None;
                }
                let after = skip_ws(b, p);
                if after < b.len() && !matches!(b[after], b',' | b')') {
                    return None;
                }
                let f: f64 = std::str::from_utf8(&b[start..p]).ok()?.parse().ok()?;
                return Some((Value::Double(f), p));
            }
            if p < b.len() && !matches!(b[p], b',' | b')' | b' ' | b'\t' | b'\n' | b'\r') {
                return None;
            }
            let after = skip_ws(b, p);
            if after < b.len() && !matches!(b[after], b',' | b')') {
                return None;
            }
            if overflow || acc > i64::MAX as u64 {
                return None;
            }
            Some((Value::Int(acc as i64), p))
        }
        b'-' => {
            let start = i;
            let mut p = i + 1;
            if p >= b.len() || !b[p].is_ascii_digit() {
                return None;
            }
            while p < b.len() && b[p].is_ascii_digit() {
                p += 1;
            }
            let mut is_float = false;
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
            let after = skip_ws(b, p);
            if after < b.len() && !matches!(b[after], b',' | b')') {
                return None;
            }
            let slice = std::str::from_utf8(&b[start..p]).ok()?;
            if is_float {
                Some((Value::Double(slice.parse().ok()?), p))
            } else {
                Some((Value::Int(slice.parse().ok()?), p))
            }
        }
        _ => {
            if let Some(end) = match_kw(b, i, b"NULL") {
                return Some((Value::Null, end));
            }
            if let Some(end) = match_kw(b, i, b"TRUE") {
                return Some((Value::Bool(true), end));
            }
            if let Some(end) = match_kw(b, i, b"FALSE") {
                return Some((Value::Bool(false), end));
            }
            None
        }
    }
}

/// Fast-path parser for plain `INSERT INTO <table> [(c1, c2, ...)] VALUES (...), (...)`.
pub fn try_fast_parse_insert(sql: &str) -> Option<Statement> {
    let b = sql.as_bytes();
    if b.len() < 64 {
        return None;
    }
    let mut i = skip_ws(b, 0);
    i = match_kw(b, i, b"INSERT")?;
    i = skip_ws(b, i);
    i = match_kw(b, i, b"INTO")?;
    let (table, next) = parse_ident(b, i)?;
    i = skip_ws(b, next);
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

    let est_rows = (b.len() / 48).clamp(4, 512);
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(est_rows);
    let mut expected_width: Option<usize> = None;
    loop {
        if i >= b.len() || b[i] != b'(' {
            return None;
        }
        i += 1;
        let mut row = Vec::with_capacity(expected_width.unwrap_or(8));
        loop {
            let (val, n) = parse_lit_val(b, i)?;
            row.push(val);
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

    if i < b.len() && b[i] == b';' {
        i = skip_ws(b, i + 1);
    }
    if i != b.len() || rows.is_empty() {
        return None;
    }

    Some(Statement::Insert {
        table,
        columns,
        source: InsertSource::LiteralValues(rows),
        conflict: ConflictAction::Error,
        returning: Vec::new(),
    })
}
