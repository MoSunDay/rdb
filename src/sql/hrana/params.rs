//! Pure SQL-lexer-aware parameter rewriter (`?`, `?N`, `:name`, `@name`,
//! `$name`) and semicolon statement splitter for Hrana `execute`/`sequence`.
//!
//! All placeholders outside string literals, quoted identifiers, and SQL
//! comments are normalized to sequential `?` markers paired with a resolved
//! `Vec<Value>` in exact appearance order, so `bind_placeholders` binds every
//! value safely via AST literals without string interpolation.

use crate::sql::storage::schema::Value;

/// Rewrite positional (`?`, `?N`) and named (`:name`, `@name`, `$name`)
/// placeholders in `sql` to sequential `?` markers and return the ordered
/// parameter values to pass into `crate::sql::parse::bind_placeholders`.
pub fn rewrite_params(
    sql: &str,
    args: &[Value],
    named_args: &[(String, Value)],
) -> Result<(String, Vec<Value>), String> {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut bound: Vec<Value> = Vec::new();
    let mut next_pos: usize = 0;
    let mut max_pos_used: usize = 0;
    let mut saw_indexed = false;
    let mut i: usize = 0;

    while i < bytes.len() {
        if let Some(end) = skip_literal_or_comment(bytes, i) {
            out.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        let b = bytes[i];
        // PostgreSQL-style `::type` cast is never a `:name` placeholder.
        if b == b':' && bytes.get(i + 1) == Some(&b':') {
            out.push_str("::");
            i += 2;
            continue;
        }
        if b == b'?' {
            let (end, val, used_end, indexed) = resolve_positional(bytes, i, args, &mut next_pos)?;
            saw_indexed |= indexed;
            max_pos_used = max_pos_used.max(used_end);
            out.push('?');
            bound.push(val);
            i = end;
            continue;
        }
        if matches!(b, b':' | b'@' | b'$') && is_ident_start(bytes.get(i + 1).copied()) {
            let end = scan_ident_end(bytes, i + 1);
            let full = &sql[i..end];
            let bare = &sql[i + 1..end];
            let val = lookup_named(named_args, full, bare)
                .ok_or_else(|| format!("missing named parameter '{full}'"))?;
            out.push('?');
            bound.push(val);
            i = end;
            continue;
        }
        let Some(ch) = sql[i..].chars().next() else { break; };
        out.push(ch);
        i += ch.len_utf8();
    }

    if !saw_indexed && args.len() > max_pos_used {
        return Err(format!(
            "statement uses {max_pos_used} positional parameters, got {}",
            args.len()
        ));
    }
    Ok((out, bound))
}

/// Extract placeholder names (if named) or `None` (if positional) in appearance
/// order for Hrana `describe`.
pub fn scan_param_names(sql: &str) -> Vec<Option<String>> {
    let bytes = sql.as_bytes();
    let mut names = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = skip_literal_or_comment(bytes, i) {
            i = end;
            continue;
        }
        let b = bytes[i];
        if b == b':' && bytes.get(i + 1) == Some(&b':') {
            i += 2;
            continue;
        }
        if b == b'?' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            names.push(None);
            continue;
        }
        if matches!(b, b':' | b'@' | b'$') && is_ident_start(bytes.get(i + 1).copied()) {
            let end = scan_ident_end(bytes, i + 1);
            names.push(Some(sql[i..end].to_string()));
            i = end;
            continue;
        }
        i += 1;
    }
    names
}

/// Split a multi-statement SQL script (`sequence`) on `;` outside literals,
/// quoted identifiers, comments, and `CREATE TRIGGER ... BEGIN ... END;` blocks.
pub fn split_sql_sequence(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut stmts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut saw_create = false;
    let mut in_trigger = false;
    let mut begin_depth = 0usize;

    while i < bytes.len() {
        if let Some(end) = skip_literal_or_comment(bytes, i) {
            i = end;
            continue;
        }
        if is_ident_start(Some(bytes[i])) {
            let end = scan_ident_end(bytes, i);
            let word = &sql[i..end];
            if word.eq_ignore_ascii_case("create") {
                saw_create = true;
            } else if saw_create && word.eq_ignore_ascii_case("trigger") {
                in_trigger = true;
                saw_create = false;
            } else if !word.eq_ignore_ascii_case("temp") && !word.eq_ignore_ascii_case("temporary")
            {
                saw_create = false;
            }
            if in_trigger && word.eq_ignore_ascii_case("begin") {
                begin_depth += 1;
            } else if in_trigger && begin_depth > 0 && word.eq_ignore_ascii_case("end") {
                begin_depth -= 1;
                if begin_depth == 0 {
                    in_trigger = false;
                }
            }
            i = end;
            continue;
        }
        if bytes[i] == b';' && begin_depth == 0 {
            push_if_executable(&mut stmts, &sql[start..i]);
            start = i + 1;
            saw_create = false;
            in_trigger = false;
        }
        i += 1;
    }
    push_if_executable(&mut stmts, &sql[start..]);
    stmts
}

fn resolve_positional(
    bytes: &[u8],
    pos: usize,
    args: &[Value],
    next_pos: &mut usize,
) -> Result<(usize, Value, usize, bool), String> {
    let mut j = pos + 1;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j > pos + 1 {
        let digits = std::str::from_utf8(&bytes[pos + 1..j]).unwrap_or("");
        let idx = digits
            .parse::<usize>()
            .ok()
            .filter(|&n| n >= 1)
            .ok_or_else(|| format!("invalid placeholder '?{digits}'"))?;
        let val = args
            .get(idx - 1)
            .cloned()
            .ok_or_else(|| format!("parameter ?{idx} out of range (got {} args)", args.len()))?;
        *next_pos = (*next_pos).max(idx);
        Ok((j, val, idx, true))
    } else {
        let idx = *next_pos;
        let val = args.get(idx).cloned().ok_or_else(|| {
            format!(
                "missing positional parameter at index {} (got {} args)",
                idx + 1,
                args.len()
            )
        })?;
        *next_pos = idx + 1;
        Ok((pos + 1, val, *next_pos, false))
    }
}

fn lookup_named(named_args: &[(String, Value)], full: &str, bare: &str) -> Option<Value> {
    named_args
        .iter()
        .find(|(k, _)| k == full || k == bare || strip_param_prefix(k) == bare)
        .map(|(_, v)| v.clone())
}

fn strip_param_prefix(name: &str) -> &str {
    name.strip_prefix([':', '@', '$']).unwrap_or(name)
}

fn is_ident_start(b: Option<u8>) -> bool {
    matches!(b, Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
}

fn scan_ident_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

/// If `bytes[i..]` starts a quoted literal/identifier or SQL comment, return
/// the byte index immediately past its end.
fn skip_literal_or_comment(bytes: &[u8], i: usize) -> Option<usize> {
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
    None
}

fn push_if_executable(out: &mut Vec<String>, segment: &str) {
    let trimmed = segment.trim();
    if trimmed.is_empty() {
        return;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if let Some(end) = skip_comment_only(bytes, i) {
            i = end;
        } else {
            out.push(trimmed.to_string());
            return;
        }
    }
}

fn skip_comment_only(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
        return skip_literal_or_comment(bytes, i);
    }
    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
        return skip_literal_or_comment(bytes, i);
    }
    None
}
