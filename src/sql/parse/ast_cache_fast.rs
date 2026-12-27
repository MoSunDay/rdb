//! Zero-lexer literal point lookup/update/insert fast parsers (`32-4`).

use crate::sql::parse::ast::Statement;

fn is_reserved_sql_keyword(s: &str) -> bool {
    const RESERVED: &[&str] = &[
        "SELECT", "FROM", "WHERE", "UPDATE", "SET", "DELETE", "INSERT", "INTO", "VALUES",
        "CREATE", "DROP", "ALTER", "TABLE", "INDEX", "AND", "OR", "NOT", "NULL", "TRUE", "FALSE",
        "AS", "ON", "JOIN", "GROUP", "ORDER", "BY", "LIMIT", "OFFSET", "HAVING", "UNION", "BEGIN",
        "COMMIT", "ROLLBACK", "PRAGMA", "DISTINCT", "IN", "IS", "LIKE", "CASE", "WHEN", "THEN",
        "ELSE", "END", "DEFAULT", "PRIMARY", "KEY", "FOREIGN", "REFERENCES", "CHECK", "UNIQUE",
        "CONSTRAINT", "ALL", "ANY", "EXISTS", "BETWEEN", "CAST", "GLOB", "MATCH", "REGEXP",
        "USING", "LEFT", "RIGHT", "INNER", "OUTER", "CROSS", "FULL", "NATURAL", "ASC", "DESC",
        "NULLS", "FIRST", "LAST", "FOR", "SHARE", "WITH", "RECURSIVE", "RETURNING", "CONFLICT",
        "DO", "NOTHING", "IGNORE", "REPLACE", "EXPLAIN", "VACUUM", "ATTACH", "DETACH", "TRIGGER",
        "VIEW", "DATABASE", "USE", "SHOW", "DESCRIBE", "SAVEPOINT", "RELEASE",
    ];
    RESERVED.iter().any(|kw| s.eq_ignore_ascii_case(kw))
}

fn is_simple_ident(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_alphabetic()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !is_reserved_sql_keyword(s)
}

fn parse_plain_nonneg_i64(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// Zero-lexer, zero-DashMap fast path for literal point lookups/updates
/// (`SELECT * FROM t WHERE pk = N` and `UPDATE t SET c = c + K WHERE pk = N`, `15-5` / `16-1`).
pub fn try_fast_literal_point(sql: &str) -> Option<Statement> {
    use super::super::ast::{BinOp, Expr, IndexHint, LimitValue, Query, SelectItem, TableRef};
    use crate::sql::storage::schema::Value;
    let trimmed = sql.trim();
    let core = trimmed.strip_suffix(';').unwrap_or(trimmed).trim_end();
    let bytes = core.as_bytes();
    if bytes.len() < 20 || bytes.len() > 256 {
        return None;
    }
    if bytes.windows(2).any(|w| w == b"--" || w == b"/*") || bytes.contains(&b';') {
        return None;
    }
    if bytes[..6].eq_ignore_ascii_case(b"INSERT") {
        return try_fast_literal_insert(core);
    }
    if bytes.len() < 24 || bytes.len() > 160 {
        return None;
    }
    // Reject any quote, comment, placeholder, or punctuation (except `,` validated strictly
    // in the 2-assignment UPDATE shape); fall back cleanly to the full SQL parser.
    if bytes.iter().any(|&b| {
        matches!(
            b,
            b'/' | b'\'' | b'"' | b'`' | b'?' | b'$' | b':' | b'(' | b')'
        )
    }) {
        return None;
    }
    let parts: Vec<&str> = core.split_ascii_whitespace().collect();
    if parts.len() == 8
        && parts[0].eq_ignore_ascii_case("SELECT")
        && parts[1] == "*"
        && parts[2].eq_ignore_ascii_case("FROM")
        && parts[4].eq_ignore_ascii_case("WHERE")
        && parts[6] == "="
        && is_simple_ident(parts[3])
        && is_simple_ident(parts[5])
    {
        let n = parse_plain_nonneg_i64(parts[7])?;
        return Some(Statement::Select(Query {
            items: vec![SelectItem::Wildcard],
            from: TableRef::Table {
                name: parts[3].to_string(),
                alias: None,
                index_hint: IndexHint::Auto,
            },
            filter: Some(Expr::BinaryOp {
                op: BinOp::Eq,
                left: Box::new(Expr::Col {
                    table: None,
                    name: parts[5].to_string(),
                }),
                right: Box::new(Expr::Lit(Value::Int(n))),
            }),
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: LimitValue::zero(),
            distinct: false,
            lock: None,
        }));
    }
    if parts.len() == 10
        && parts[0].eq_ignore_ascii_case("UPDATE")
        && parts[2].eq_ignore_ascii_case("SET")
        && parts[4] == "="
        && parts[6].eq_ignore_ascii_case("WHERE")
        && parts[8] == "="
        && is_simple_ident(parts[1])
        && is_simple_ident(parts[3])
        && is_simple_ident(parts[7])
    {
        let val = parse_plain_nonneg_i64(parts[5])?;
        let pk = parse_plain_nonneg_i64(parts[9])?;
        return Some(Statement::Update {
            table: parts[1].to_string(),
            assignments: vec![(parts[3].to_string(), Expr::Lit(Value::Int(val)))],
            filter: Some(Expr::BinaryOp {
                op: BinOp::Eq,
                left: Box::new(Expr::Col {
                    table: None,
                    name: parts[7].to_string(),
                }),
                right: Box::new(Expr::Lit(Value::Int(pk))),
            }),
            order_by: Vec::new(),
            limit: None,
            returning: Vec::new(),
            or_ignore: false,
        });
    }
    if parts.len() == 12
        && parts[0].eq_ignore_ascii_case("UPDATE")
        && parts[2].eq_ignore_ascii_case("SET")
        && parts[4] == "="
        && (parts[6] == "+" || parts[6] == "-")
        && parts[8].eq_ignore_ascii_case("WHERE")
        && parts[10] == "="
        && is_simple_ident(parts[1])
        && is_simple_ident(parts[3])
        && is_simple_ident(parts[5])
        && is_simple_ident(parts[9])
    {
        let delta = parse_plain_nonneg_i64(parts[7])?;
        let pk = parse_plain_nonneg_i64(parts[11])?;
        let op = if parts[6] == "+" { BinOp::Add } else { BinOp::Sub };
        return Some(Statement::Update {
            table: parts[1].to_string(),
            assignments: vec![(
                parts[3].to_string(),
                Expr::BinaryOp {
                    op,
                    left: Box::new(Expr::Col {
                        table: None,
                        name: parts[5].to_string(),
                    }),
                    right: Box::new(Expr::Lit(Value::Int(delta))),
                },
            )],
            filter: Some(Expr::BinaryOp {
                op: BinOp::Eq,
                left: Box::new(Expr::Col {
                    table: None,
                    name: parts[9].to_string(),
                }),
                right: Box::new(Expr::Lit(Value::Int(pk))),
            }),
            order_by: Vec::new(),
            limit: None,
            returning: Vec::new(),
            or_ignore: false,
        });
    }
    // 2-assignment literal integer point UPDATE (`UPDATE t SET c1 = c1 +/- d1, c2 = c2 +/- d2 WHERE pk = k`, `19-1`).
    if parts.len() == 17
        && parts[0].eq_ignore_ascii_case("UPDATE")
        && parts[2].eq_ignore_ascii_case("SET")
        && parts[4] == "="
        && (parts[6] == "+" || parts[6] == "-")
        && parts[7].ends_with(',')
        && parts[9] == "="
        && (parts[11] == "+" || parts[11] == "-")
        && parts[13].eq_ignore_ascii_case("WHERE")
        && parts[15] == "="
        && is_simple_ident(parts[1])
        && is_simple_ident(parts[3])
        && is_simple_ident(parts[5])
        && is_simple_ident(parts[8])
        && is_simple_ident(parts[10])
        && is_simple_ident(parts[14])
    {
        let d1 = parse_plain_nonneg_i64(parts[7].trim_end_matches(','))?;
        let d2 = parse_plain_nonneg_i64(parts[12])?;
        let pk = parse_plain_nonneg_i64(parts[16])?;
        let op1 = if parts[6] == "+" { BinOp::Add } else { BinOp::Sub };
        let op2 = if parts[11] == "+" { BinOp::Add } else { BinOp::Sub };
        return Some(Statement::Update {
            table: parts[1].to_string(),
            assignments: vec![
                (
                    parts[3].to_string(),
                    Expr::BinaryOp {
                        op: op1,
                        left: Box::new(Expr::Col { table: None, name: parts[5].to_string() }),
                        right: Box::new(Expr::Lit(Value::Int(d1))),
                    },
                ),
                (
                    parts[8].to_string(),
                    Expr::BinaryOp {
                        op: op2,
                        left: Box::new(Expr::Col { table: None, name: parts[10].to_string() }),
                        right: Box::new(Expr::Lit(Value::Int(d2))),
                    },
                ),
            ],
            filter: Some(Expr::BinaryOp {
                op: BinOp::Eq,
                left: Box::new(Expr::Col { table: None, name: parts[14].to_string() }),
                right: Box::new(Expr::Lit(Value::Int(pk))),
            }),
            order_by: Vec::new(),
            limit: None,
            returning: Vec::new(),
            or_ignore: false,
        });
    }
    // `UPDATE tbl SET col = <nonneg_i64> WHERE pk = <nonneg_i64>` (10 tokens)
    if parts.len() == 10
        && parts[0].eq_ignore_ascii_case("UPDATE")
        && parts[2].eq_ignore_ascii_case("SET")
        && parts[4] == "="
        && parts[6].eq_ignore_ascii_case("WHERE")
        && parts[8] == "="
        && is_simple_ident(parts[1])
        && is_simple_ident(parts[3])
        && is_simple_ident(parts[7])
    {
        let val = parse_plain_nonneg_i64(parts[5])?;
        let pk = parse_plain_nonneg_i64(parts[9])?;
        return Some(Statement::Update {
            table: parts[1].to_string(),
            assignments: vec![(parts[3].to_string(), Expr::Lit(Value::Int(val)))],
            filter: Some(Expr::BinaryOp {
                op: BinOp::Eq,
                left: Box::new(Expr::Col { table: None, name: parts[7].to_string() }),
                right: Box::new(Expr::Lit(Value::Int(pk))),
            }),
            order_by: Vec::new(),
            limit: None,
            returning: Vec::new(),
            or_ignore: false,
        });
    }
    None
}

/// Zero-SQL-parser fast path for single-row literal `INSERT INTO tbl [(cols...)] VALUES (v1, ...)`.
fn try_fast_literal_insert(trimmed: &str) -> Option<Statement> {
    use crate::sql::parse::ast::{ConflictAction, InsertSource};
    use crate::sql::storage::schema::Value;

    let bytes = trimmed.as_bytes();
    if bytes.len() < 20 || !bytes[..6].eq_ignore_ascii_case(b"INSERT") {
        return None;
    }
    let rest = trimmed[6..].trim_start();
    if rest.len() < 12 || !rest.as_bytes()[..4].eq_ignore_ascii_case(b"INTO") {
        return None;
    }
    let rest = rest[4..].trim_start();
    let tbl_end = rest
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'(')?;
    let table = &rest[..tbl_end];
    if !is_simple_ident(table) {
        return None;
    }
    let mut rest = rest[tbl_end..].trim_start();
    let mut columns = Vec::new();
    if let Some(after_lp) = rest.strip_prefix('(') {
        let rp = after_lp.find(')')?;
        let col_list = &after_lp[..rp];
        if col_list.trim().is_empty() {
            return None;
        }
        for raw_col in col_list.split(',') {
            let c = raw_col.trim();
            if !is_simple_ident(c) {
                return None;
            }
            columns.push(c.to_string());
        }
        rest = after_lp[rp + 1..].trim_start();
    }
    if rest.len() < 8 || !rest.as_bytes()[..6].eq_ignore_ascii_case(b"VALUES") {
        return None;
    }
    let rest = rest[6..].trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    if inner.bytes().any(|b| matches!(b, b'(' | b')' | b'"' | b'`' | b'?' | b'$' | b':' | b';')) {
        return None;
    }
    let mut vals = Vec::new();
    let ib = inner.as_bytes();
    let mut p = 0usize;
    while p < ib.len() {
        while p < ib.len() && ib[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= ib.len() {
            return None;
        }
        if ib[p] == b'\'' {
            p += 1;
            let start = p;
            while p < ib.len() && ib[p] != b'\'' {
                if ib[p] == b'\\' {
                    return None;
                }
                p += 1;
            }
            if p >= ib.len() {
                return None;
            }
            let s = &inner[start..p];
            p += 1;
            if p < ib.len() && ib[p] == b'\'' {
                return None; // escaped quote -> full parser
            }
            vals.push(Value::Str(s.to_string()));
        } else {
            let start = p;
            while p < ib.len() && ib[p] != b',' && !ib[p].is_ascii_whitespace() {
                p += 1;
            }
            let tok = &inner[start..p];
            vals.push(Value::Int(parse_plain_nonneg_i64(tok)?));
        }
        while p < ib.len() && ib[p].is_ascii_whitespace() {
            p += 1;
        }
        if p < ib.len() {
            if ib[p] != b',' {
                return None;
            }
            p += 1;
            if p >= ib.len() {
                return None;
            }
        }
    }
    if vals.is_empty() {
        return None;
    }
    Some(Statement::Insert {
        table: table.to_string(),
        columns,
        source: InsertSource::LiteralValues(vec![vals]),
        conflict: ConflictAction::Error,
        returning: Vec::new(),
    })
}

