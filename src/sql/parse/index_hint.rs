//! Pre-parse rewriter for SQLite `INDEXED BY <idx>` & `NOT INDEXED` clauses (03-1).
//!
//! `sqlparser` under `MySqlDialect` natively parses `FORCE INDEX (<idx>)` and
//! `IGNORE INDEX (<idx>)` into `TableFactor::Table { index_hints, .. }`.
//! Rewriting outside quotes/comments lets `INDEXED BY` and `NOT INDEXED` work
//! everywhere a table factor appears (SELECT, JOIN, subqueries, CTEs).

/// Sentinel index name emitted for SQLite `NOT INDEXED`.
pub const NOT_INDEXED_SENTINEL: &str = "__rdb_not_indexed__";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Word(String),
    Raw(String),
}

/// Rewrite `INDEXED BY <ident>` -> `FORCE INDEX (<ident>)` and
/// `NOT INDEXED` -> `IGNORE INDEX (__rdb_not_indexed__)`.
pub fn rewrite(sql: &str) -> String {
    let tokens = tokenize(sql);
    let mut out = String::with_capacity(sql.len() + 32);
    let mut i = 0usize;
    while i < tokens.len() {
        // Match SQLite `IS <ws> NOT <ws> <expr>` (where <expr> is not NULL/TRUE/FALSE/UNKNOWN/DISTINCT)
        if is_word(&tokens[i], "IS") {
            if let Some(j) = next_non_ws(&tokens, i + 1) {
                if is_word(&tokens[j], "NOT") {
                    if let Some(k) = next_non_ws(&tokens, j + 1) {
                        let is_sql_pred = is_word(&tokens[k], "NULL")
                            || is_word(&tokens[k], "TRUE")
                            || is_word(&tokens[k], "FALSE")
                            || is_word(&tokens[k], "UNKNOWN")
                            || is_word(&tokens[k], "DISTINCT");
                        if !is_sql_pred {
                            out.push_str("IS DISTINCT FROM");
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
        }
        // Match `NOT <ws> INDEXED`
        if is_word(&tokens[i], "NOT") {
            if let Some(j) = next_non_ws(&tokens, i + 1) {
                if is_word(&tokens[j], "INDEXED") {
                    out.push_str("IGNORE INDEX (");
                    out.push_str(NOT_INDEXED_SENTINEL);
                    out.push(')');
                    i = j + 1;
                    continue;
                }
            }
        }
        // Match `AS <ws> [NOT <ws>] MATERIALIZED <ws> (` (SQLite 3.35+ CTE hint)
        if is_word(&tokens[i], "AS") {
            if let Some(j) = next_non_ws(&tokens, i + 1) {
                let mat_idx = if is_word(&tokens[j], "MATERIALIZED") {
                    Some(j)
                } else if is_word(&tokens[j], "NOT") {
                    next_non_ws(&tokens, j + 1).filter(|&k| is_word(&tokens[k], "MATERIALIZED"))
                } else {
                    None
                };
                if let Some(m) = mat_idx {
                    if let Some(lp) = next_non_ws(&tokens, m + 1) {
                        if matches!(&tokens[lp], Tok::Raw(r) if r == "(") {
                            out.push_str("AS (");
                            i = lp + 1;
                            continue;
                        }
                    }
                }
            }
        }
        // Match `INDEXED <ws> BY <ws> <ident>`
        if is_word(&tokens[i], "INDEXED") {
            if let Some(j) = next_non_ws(&tokens, i + 1) {
                if is_word(&tokens[j], "BY") {
                    if let Some(k) = next_non_ws(&tokens, j + 1) {
                        if let Some(ident) = ident_text(&tokens[k]) {
                            out.push_str("FORCE INDEX (");
                            out.push_str(ident);
                            out.push(')');
                            i = k + 1;
                            continue;
                        }
                    }
                }
            }
        }
        match &tokens[i] {
            Tok::Word(s) | Tok::Raw(s) => out.push_str(s),
        }
        i += 1;
    }
    out
}

fn is_word(tok: &Tok, kw: &str) -> bool {
    matches!(tok, Tok::Word(w) if w.eq_ignore_ascii_case(kw))
}

fn ident_text(tok: &Tok) -> Option<&str> {
    match tok {
        Tok::Word(w) => Some(w.as_str()),
        Tok::Raw(r)
            if (r.starts_with('`') && r.ends_with('`'))
                || (r.starts_with('"') && r.ends_with('"')) =>
        {
            Some(r.as_str())
        }
        _ => None,
    }
}

fn next_non_ws(tokens: &[Tok], mut idx: usize) -> Option<usize> {
    while idx < tokens.len() {
        match &tokens[idx] {
            Tok::Raw(s) if s.chars().all(char::is_whitespace) => idx += 1,
            _ => return Some(idx),
        }
    }
    None
}

fn tokenize(sql: &str) -> Vec<Tok> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // Line comment `-- ... \n`
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            let start = i;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(Tok::Raw(sql[start..i].to_string()));
            continue;
        }
        // Block comment `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(Tok::Raw(sql[start..i].to_string()));
            continue;
        }
        // Quoted string or identifier (`'...'`, `"..."`, `` `...` ``)
        if b == b'\'' || b == b'"' || b == b'`' {
            let q = b;
            let start = i;
            if q == b'\'' && bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 2) == Some(&b'\'') {
                out.push(Tok::Raw(sql[start..i + 3].to_string()));
                i += 3;
                continue;
            }
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && q == b'\'' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    if bytes.get(i) == Some(&q) {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            out.push(Tok::Raw(sql[start..i].to_string()));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Word(sql[start..i].to_string()));
            continue;
        }
        if b.is_ascii_whitespace() {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push(Tok::Raw(sql[start..i].to_string()));
            continue;
        }
        let ch_len = sql[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push(Tok::Raw(sql[i..i + ch_len].to_string()));
        i += ch_len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_indexed_by_and_not_indexed_outside_quotes() {
        assert_eq!(
            rewrite("SELECT * FROM tasks t INDEXED BY idx_active WHERE note = 'INDEXED BY x'"),
            "SELECT * FROM tasks t FORCE INDEX (idx_active) WHERE note = 'INDEXED BY x'"
        );
        assert_eq!(
            rewrite("SELECT * FROM tasks NOT INDEXED WHERE x = 'NOT INDEXED'"),
            "SELECT * FROM tasks IGNORE INDEX (__rdb_not_indexed__) WHERE x = 'NOT INDEXED'"
        );
    }
}
