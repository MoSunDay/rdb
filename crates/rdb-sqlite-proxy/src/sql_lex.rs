//! Lexical SQL splitter and read-only mutation guard for `rdb-sqlite-proxy` (`14-3`).
//!
//! Properly skips `-- ...` line comments, `/* ... */` block comments, single/double
//! quoted strings with doubled escapes (`''` / `""`), and backtick/bracket identifiers
//! so neither `is_mutating_sql` nor `split_sql_statements` can be confused or bypassed.

/// Split a `;`-delimited SQL script into trimmed statements while ignoring
/// semicolons inside comments (`--`, `/* */`) and quoted literals/identifiers.
pub fn split_sql_statements(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = script;
    while !rest.is_empty() {
        let (stmt, consumed) = split_first_stmt(rest);
        if !stmt.is_empty() {
            out.push(stmt);
        }
        if consumed == 0 || consumed >= rest.len() {
            break;
        }
        rest = &rest[consumed..];
    }
    out
}

/// Extract the first SQL statement up to the next top-level `;` and return
/// `(trimmed_statement, bytes_consumed_including_semicolon)`.
pub fn split_first_stmt(input: &str) -> (String, usize) {
    let b = input.as_bytes();
    let mut i = 0usize;
    let n = b.len();
    while i < n {
        match b[i] {
            b'-' if i + 1 < n && b[i + 1] == b'-' => {
                i += 2;
                while i < n && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(n);
            }
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < n {
                    if b[i] == q {
                        i += 1;
                        if i < n && b[i] == q {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'[' => {
                i += 1;
                while i < n && b[i] != b']' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
            }
            b';' => return (input[..i].trim().to_string(), i + 1),
            _ => i += 1,
        }
    }
    (input.trim().to_string(), n)
}

/// Tokenize top-level SQL keywords/symbols outside comments and string literals.
fn scan_top_level_tokens(sql: &str) -> Vec<String> {
    let b = sql.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut tokens = Vec::new();
    while i < n {
        match b[i] {
            b'-' if i + 1 < n && b[i + 1] == b'-' => {
                i += 2;
                while i < n && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(n);
            }
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < n {
                    if b[i] == q {
                        i += 1;
                        if i < n && b[i] == q {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'[' => {
                i += 1;
                while i < n && b[i] != b']' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'=' if depth == 0 => {
                tokens.push("=".to_string());
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                if depth == 0 {
                    tokens.push(sql[start..i].to_ascii_uppercase());
                }
            }
            _ => i += 1,
        }
    }
    tokens
}

const MUTATING_VERBS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "REPLACE", "CREATE", "DROP", "ALTER", "TRUNCATE", "VACUUM",
    "ATTACH", "DETACH", "REINDEX", "ANALYZE",
];

/// Returns `true` if any statement in `sql` attempts to mutate database state
/// (immune to leading `--` / `/* */` comments, `WITH ... INSERT/UPDATE/DELETE`,
/// `VACUUM`/`ATTACH`/`REINDEX`, and `PRAGMA key = val` assignments).
pub fn is_mutating_sql(sql: &str) -> bool {
    for stmt in split_sql_statements(sql) {
        let toks = scan_top_level_tokens(&stmt);
        let Some(first) = toks.first().map(String::as_str) else {
            continue;
        };
        if MUTATING_VERBS.contains(&first) {
            return true;
        }
        if first == "WITH"
            && toks
                .iter()
                .skip(1)
                .any(|t| matches!(t.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE"))
        {
            return true;
        }
        if first == "PRAGMA" && toks.iter().any(|t| t == "=") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_comment_and_cte_and_pragma_write_bypasses() {
        assert!(is_mutating_sql("/* sneaky */ INSERT INTO t VALUES (1)"));
        assert!(is_mutating_sql("-- comment\nDELETE FROM t"));
        assert!(is_mutating_sql("WITH cte AS (SELECT 1) INSERT INTO t SELECT * FROM cte"));
        assert!(is_mutating_sql("WITH c AS (SELECT 1) UPDATE t SET a = 2"));
        assert!(is_mutating_sql("VACUUM"));
        assert!(is_mutating_sql("ATTACH DATABASE 'x.db' AS x"));
        assert!(is_mutating_sql("PRAGMA writable_schema = ON"));
        assert!(!is_mutating_sql("-- safe\nSELECT 'INSERT; DELETE' FROM t"));
        assert!(!is_mutating_sql("/* ok */ WITH c AS (SELECT 1) SELECT * FROM c"));
        assert!(!is_mutating_sql("PRAGMA journal_mode"));
    }

    #[test]
    fn splits_statements_ignoring_semicolons_in_comments_and_quotes() {
        let script = "-- lead; comment\nSELECT 'a;b''c'; /* mid; block */ SELECT 2;";
        let stmts = split_sql_statements(script);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("SELECT 'a;b''c'"));
        assert!(stmts[1].contains("SELECT 2"));
    }
}
