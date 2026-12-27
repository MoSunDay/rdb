//! SQLite/Turso control-statement parser (`03-3`):
//! - `PRAGMA name`, `PRAGMA name = value`, `PRAGMA name(arg)`
//! - `BEGIN [DEFERRED | IMMEDIATE | EXCLUSIVE | CONCURRENT] [TRANSACTION]`
//! - `VACUUM` and `VACUUM INTO <expr>` (supporting `?` / `?1` placeholders)

use crate::sql::parse::ast::{Expr, Statement};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::schema::Value;

/// Attempt to parse SQLite control statements that `MySqlDialect` rejects
/// (`PRAGMA ...`, `BEGIN DEFERRED|IMMEDIATE|EXCLUSIVE|CONCURRENT`, `VACUUM [INTO ...]`).
/// Returns `Ok(None)` when the statement should continue to normal `sqlparser` parsing.
pub(crate) fn try_parse_sqlite_control(raw: &str) -> SqlResult<Option<Statement>> {
    let trimmed = strip_leading_comments(raw)
        .trim()
        .trim_end_matches(';')
        .trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let first_word = trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == '(' || c == '=')
        .next()
        .unwrap_or("");
    if first_word.eq_ignore_ascii_case("pragma") {
        return Ok(Some(parse_pragma(trimmed)?));
    }
    if first_word.eq_ignore_ascii_case("begin") {
        return parse_begin(trimmed);
    }
    if first_word.eq_ignore_ascii_case("vacuum") {
        return Ok(Some(parse_vacuum(trimmed)?));
    }
    Ok(None)
}

fn strip_leading_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            match rest.find('\n') {
                Some(idx) => s = &rest[idx + 1..],
                None => return "",
            }
        } else if let Some(rest) = s.strip_prefix("/*") {
            match rest.find("*/") {
                Some(idx) => s = &rest[idx + 2..],
                None => return s,
            }
        } else {
            return s;
        }
    }
}

fn parse_begin(trimmed: &str) -> SqlResult<Option<Statement>> {
    let words: Vec<String> = trimmed
        .split_whitespace()
        .map(|w| w.to_ascii_uppercase())
        .collect();
    match words.as_slice() {
        [b] if b == "BEGIN" => Ok(Some(Statement::Begin)),
        [b, m]
            if b == "BEGIN"
                && matches!(
                    m.as_str(),
                    "TRANSACTION" | "WORK" | "DEFERRED" | "IMMEDIATE" | "EXCLUSIVE" | "CONCURRENT"
                ) =>
        {
            Ok(Some(Statement::Begin))
        }
        [b, m, t]
            if b == "BEGIN"
                && matches!(
                    m.as_str(),
                    "DEFERRED" | "IMMEDIATE" | "EXCLUSIVE" | "CONCURRENT"
                )
                && matches!(t.as_str(), "TRANSACTION" | "WORK") =>
        {
            Ok(Some(Statement::Begin))
        }
        _ => Ok(None),
    }
}

fn parse_pragma(trimmed: &str) -> SqlResult<Statement> {
    let rest = trimmed[6..].trim();
    if rest.is_empty() {
        return Err(SqlError::parse("PRAGMA requires a name"));
    }
    // Strip optional schema qualifier (`PRAGMA main.table_info(...)`).
    let rest = match rest.find('.') {
        Some(dot)
            if rest[..dot]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_') =>
        {
            rest[dot + 1..].trim()
        }
        _ => rest,
    };

    if let Some(eq) = rest.find('=') {
        let name = unquote_ident(rest[..eq].trim())?;
        let rhs = rest[eq + 1..].trim();
        let val = parse_pragma_arg_expr(rhs)?;
        return Ok(Statement::Pragma {
            name: name.to_ascii_lowercase(),
            arg: Some(val),
            is_set: true,
        });
    }
    if let Some(open) = rest.find('(') {
        if !rest.ends_with(')') {
            return Err(SqlError::parse(format!(
                "unclosed '(' in PRAGMA: {trimmed}"
            )));
        }
        let name = unquote_ident(rest[..open].trim())?;
        let inner = rest[open + 1..rest.len() - 1].trim();
        let arg = if inner.is_empty() {
            None
        } else {
            Some(parse_pragma_arg_expr(inner)?)
        };
        return Ok(Statement::Pragma {
            name: name.to_ascii_lowercase(),
            arg,
            is_set: false,
        });
    }
    let name = unquote_ident(rest)?;
    Ok(Statement::Pragma {
        name: name.to_ascii_lowercase(),
        arg: None,
        is_set: false,
    })
}

fn parse_vacuum(trimmed: &str) -> SqlResult<Statement> {
    let rest = trimmed[6..].trim();
    if rest.is_empty() {
        return Ok(Statement::VacuumInto { target: None });
    }
    // Optional schema name before INTO (ignore `main`).
    let rest_upper = rest.to_ascii_uppercase();
    let after_into = if rest_upper.starts_with("INTO") && rest[4..].starts_with(char::is_whitespace)
    {
        rest[4..].trim()
    } else if let Some(idx) = rest_upper.find(" INTO ") {
        rest[idx + 6..].trim()
    } else {
        return Err(SqlError::parse(format!("invalid VACUUM syntax: {trimmed}")));
    };
    let expr = parse_pragma_arg_expr(after_into)?;
    Ok(Statement::VacuumInto { target: Some(expr) })
}

fn parse_pragma_arg_expr(raw: &str) -> SqlResult<Expr> {
    let s = raw.trim();
    if s == "?" {
        return Ok(Expr::Placeholder);
    }
    if let Some(num) = s.strip_prefix('?') {
        if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
            let idx: usize = num
                .parse()
                .map_err(|_| SqlError::parse(format!("bad placeholder {s}")))?;
            if idx == 0 {
                return Err(SqlError::parse("placeholder index must be >= 1"));
            }
            return Ok(Expr::IndexedPlaceholder(idx));
        }
    }
    if (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
        || (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
    {
        let q = if s.starts_with('\'') { '\'' } else { '"' };
        let inner = &s[1..s.len() - 1];
        let unescaped = inner.replace(&format!("{q}{q}"), &q.to_string());
        return Ok(Expr::Lit(Value::Str(unescaped)));
    }
    if let Ok(i) = s.parse::<i64>() {
        return Ok(Expr::Lit(Value::Int(i)));
    }
    if s.eq_ignore_ascii_case("true") {
        return Ok(Expr::Lit(Value::Int(1)));
    }
    if s.eq_ignore_ascii_case("false") {
        return Ok(Expr::Lit(Value::Int(0)));
    }
    // Bare identifier (e.g. `PRAGMA journal_mode = WAL`, `PRAGMA table_info(users)`).
    let ident = unquote_ident(s)?;
    Ok(Expr::Lit(Value::Str(ident)))
}

fn unquote_ident(raw: &str) -> SqlResult<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(SqlError::parse("empty identifier"));
    }
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('`') && s.ends_with('`') && s.len() >= 2)
        || (s.starts_with('[') && s.ends_with(']') && s.len() >= 2)
    {
        return Ok(s[1..s.len() - 1].to_string());
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(SqlError::parse(format!("invalid PRAGMA identifier '{s}'")));
    }
    Ok(s.to_string())
}

/// Lexically rewrite SQLite `a IS b` -> `a IS NOT DISTINCT FROM b` and
/// `a IS NOT b` -> `a IS DISTINCT FROM b`, while preserving standard SQL
/// `IS [NOT] NULL | TRUE | FALSE | UNKNOWN | DISTINCT | NORMALIZED` verbatim.
/// Skips single/double/backtick quoted strings and `--` / `/* */` comments.
pub(crate) fn rewrite_sqlite_is(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 32);
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        // Skip string/identifier literals verbatim
        if matches!(b, b'\'' | b'"' | b'`') {
            let q = b;
            let start = i;
            if q == b'\'' && bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 2) == Some(&b'\'') {
                out.push_str(&sql[start..i + 3]);
                i += 3;
                continue;
            }
            i += 1;
            while i < len {
                if bytes[i] == q {
                    i += 1;
                    if i < len && bytes[i] == q {
                        i += 1;
                        continue;
                    }
                    break;
                }
                if b == b'\'' && bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            out.push_str(&sql[start..i]);
            continue;
        }
        // Skip line comment `-- ...`
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push_str(&sql[start..i]);
            continue;
        }
        // Skip block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            out.push_str(&sql[start..i]);
            continue;
        }
        // Word token
        if is_ident_start(b) {
            let start = i;
            while i < len && is_ident_cont(bytes[i]) {
                i += 1;
            }
            let word = &sql[start..i];
            if word.eq_ignore_ascii_case("is") {
                if let Some((w1, w1_end)) = next_word(sql, i) {
                    if is_standard_is_rhs(w1) {
                        out.push_str(word);
                        continue;
                    }
                    if w1.eq_ignore_ascii_case("not") {
                        if let Some((w2, _)) = next_word(sql, w1_end) {
                            if is_standard_is_rhs(w2) {
                                out.push_str(word);
                                continue;
                            }
                        }
                        out.push_str("IS DISTINCT FROM");
                        i = w1_end;
                        continue;
                    }
                }
                // `IS <expr>` (including `IS ?1`, `IS 'x'`, `IS (expr)`, `IS 1`)
                let next_non_ws = skip_ws(sql, i);
                if next_non_ws < len && !matches!(bytes[next_non_ws], b';' | b')' | b',') {
                    out.push_str("IS NOT DISTINCT FROM");
                    continue;
                }
            }
            out.push_str(word);
            continue;
        }
        // Copy UTF-8 char
        let Some(ch) = sql[i..].chars().next() else { break; };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_ws(sql: &str, mut i: usize) -> usize {
    let bytes = sql.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn next_word(sql: &str, from: usize) -> Option<(&str, usize)> {
    let i = skip_ws(sql, from);
    let bytes = sql.as_bytes();
    if i >= bytes.len() || !is_ident_start(bytes[i]) {
        return None;
    }
    let mut end = i;
    while end < bytes.len() && is_ident_cont(bytes[end]) {
        end += 1;
    }
    Some((&sql[i..end], end))
}

fn is_standard_is_rhs(w: &str) -> bool {
    w.eq_ignore_ascii_case("null")
        || w.eq_ignore_ascii_case("true")
        || w.eq_ignore_ascii_case("false")
        || w.eq_ignore_ascii_case("unknown")
        || w.eq_ignore_ascii_case("distinct")
        || w.eq_ignore_ascii_case("normalized")
        || w.eq_ignore_ascii_case("nfc")
        || w.eq_ignore_ascii_case("nfd")
        || w.eq_ignore_ascii_case("nfkc")
        || w.eq_ignore_ascii_case("nfkd")
}
