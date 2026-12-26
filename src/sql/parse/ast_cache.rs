//! Sharded concurrent LRU cache of parsed SQL [`Statement`] ASTs (`10-3` T09).
//!
//! Shared across all connections on a [`crate::state::Shared`] instance
//! (Embedded, Hrana, PGWire, MySQL Wire) so short-lived sessions reuse parsed
//! `Arc<Statement>` trees instead of reparsing identical SQL templates.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::sql::parse::ast::Statement;
use crate::sql::parse::error::SqlResult;
use crate::sql::parse::{bind_placeholders, parse_statement, placeholder_count};
use crate::sql::storage::schema::Value;

/// Number of independent lock shards (power of two).
pub const AST_CACHE_SHARDS: usize = 16;

/// Default total AST cache capacity across all shards (`128` per shard).
pub const DEFAULT_AST_CACHE_CAP: usize = 2048;

/// Maximum SQL length eligible for caching (avoids large literal bulk INSERTs
/// evicting hot parameterized templates).
pub const MAX_CACHEABLE_SQL_BYTES: usize = 2048;

/// One cached parsed AST template and its precomputed placeholder count.
#[derive(Debug, Clone)]
pub struct CachedAst {
    pub stmt: Arc<Statement>,
    pub placeholders: usize,
}

#[derive(Default)]
struct CacheShard {
    entries: HashMap<String, (CachedAst, u64)>,
    clock: u64,
}

/// Concurrent 16-shard LRU cache storing `Arc<Statement>` templates.
pub struct AstCache {
    shards: Box<[Mutex<CacheShard>]>,
    per_shard_cap: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for AstCache {
    fn default() -> Self {
        new_cache(DEFAULT_AST_CACHE_CAP)
    }
}

/// Construct a new sharded AST cache with approximately `total_cap` capacity.
pub fn new_cache(total_cap: usize) -> AstCache {
    let per_shard_cap = total_cap.div_ceil(AST_CACHE_SHARDS).max(1);
    let mut shards = Vec::with_capacity(AST_CACHE_SHARDS);
    for _ in 0..AST_CACHE_SHARDS {
        shards.push(Mutex::new(CacheShard::default()));
    }
    AstCache {
        shards: shards.into_boxed_slice(),
        per_shard_cap,
        hits: AtomicU64::new(0),
        misses: AtomicU64::new(0),
    }
}

#[inline]
fn shard_index(sql: &str) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in sql.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    (h as usize) & (AST_CACHE_SHARDS - 1)
}

/// Normalize surrounding whitespace/semicolons so minor formatting differences
/// share the same cached AST entry.
#[inline]
pub fn normalize_cache_key(sql: &str) -> &str {
    sql.trim().trim_end_matches(';').trim()
}

/// Look up `sql` in `cache`, parsing outside the shard lock on miss.
pub fn get_or_parse(cache: &AstCache, sql: &str) -> SqlResult<CachedAst> {
    let key = normalize_cache_key(sql);
    let idx = shard_index(key);
    {
        let mut guard = cache.shards[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let s = &mut *guard;
        let next_tick = s.clock.wrapping_add(1);
        if let Some((cached, tick)) = s.entries.get_mut(key) {
            s.clock = next_tick;
            *tick = next_tick;
            let out = cached.clone();
            drop(guard);
            cache.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(out);
        }
    }
    cache.misses.fetch_add(1, Ordering::Relaxed);
    let parsed = parse_statement(key)?;
    let placeholders = placeholder_count(&parsed);
    let cached = CachedAst {
        stmt: Arc::new(parsed),
        placeholders,
    };
    if key.len() <= MAX_CACHEABLE_SQL_BYTES {
        let mut shard = cache.shards[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shard.clock = shard.clock.wrapping_add(1);
        let tick = shard.clock;
        if let Some(slot) = shard.entries.get_mut(key) {
            slot.1 = tick;
        } else {
            if shard.entries.len() >= cache.per_shard_cap {
                if let Some(evict_key) = shard
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, t))| *t)
                    .map(|(k, _)| k.clone())
                {
                    shard.entries.remove(&evict_key);
                }
            }
            shard
                .entries
                .insert(key.to_string(), (cached.clone(), tick));
        }
    }
    Ok(cached)
}

/// Look up or parse `sql` and bind positional `?` placeholders if required.
pub fn parse_and_bind(cache: &AstCache, sql: &str, bound: &[Value]) -> SqlResult<Statement> {
    let key = normalize_cache_key(sql);
    if key.len() > MAX_CACHEABLE_SQL_BYTES {
        cache.misses.fetch_add(1, Ordering::Relaxed);
        let mut stmt = parse_statement(key)?;
        if !bound.is_empty() || placeholder_count(&stmt) > 0 {
            bind_placeholders(&mut stmt, bound)?;
        }
        return Ok(stmt);
    }
    let cached = get_or_parse(cache, sql)?;
    let mut stmt = (*cached.stmt).clone();
    if !bound.is_empty() || cached.placeholders > 0 {
        bind_placeholders(&mut stmt, bound)?;
    }
    Ok(stmt)
}

/// Return cumulative `(hits, misses)` counters for observability and tests.
pub fn cache_stats(cache: &AstCache) -> (u64, u64) {
    (
        cache.hits.load(Ordering::Relaxed),
        cache.misses.load(Ordering::Relaxed),
    )
}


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
    use super::ast::{BinOp, Expr, IndexHint, LimitValue, Query, SelectItem, TableRef};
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_lru_caches_and_evicts_oldest() {
        let cache = new_cache(AST_CACHE_SHARDS * 2);
        let a = get_or_parse(&cache, "SELECT id, name FROM users WHERE id = ?").unwrap();
        let b = get_or_parse(&cache, "  SELECT id, name FROM users WHERE id = ?; ").unwrap();
        assert!(Arc::ptr_eq(&a.stmt, &b.stmt));
        assert_eq!(a.placeholders, 1);
        let (hits, misses) = cache_stats(&cache);
        assert_eq!((hits, misses), (1, 1));

        for i in 0..64 {
            let sql = format!("SELECT {i}");
            let _ = get_or_parse(&cache, &sql).unwrap();
        }
        let total_entries: usize = cache
            .shards
            .iter()
            .map(|s| s.lock().unwrap().entries.len())
            .sum();
        assert!(total_entries <= AST_CACHE_SHARDS * 2);
    }

    #[test]
    fn fast_literal_point_matches_full_parser_and_rejects_edge_cases() {
        for ok_sql in [
            "SELECT * FROM users WHERE id = 42",
            "  select * from users where id = 0 ; ",
            "UPDATE accounts SET bal = bal + 5 WHERE id = 100",
            "UPDATE players SET gold = gold - 10, xp = xp + 5 WHERE id = 3",
            "UPDATE sessions SET updated_ms = 2042 WHERE id = 7",
        ] {
            let fast = try_fast_literal_point(ok_sql).expect("fast path should match");
            let full = crate::sql::parse::translate::parse_statement(ok_sql).expect("full parser should match");
            assert_eq!(format!("{fast:?}"), format!("{full:?}"), "mismatch on {ok_sql}");
        }
        for reject_sql in [
            "SELECT * FROM select WHERE id = 1",
            "SELECT * FROM users WHERE where = 1",
            "SELECT * FROM users WHERE id = -5",
            "SELECT * FROM users WHERE id = +5",
            "SELECT * FROM users WHERE id = 1; DROP TABLE users",
            "SELECT * FROM users WHERE id = 1 -- comment",
            "SELECT * FROM users WHERE id = 1 /* comment */",
            "UPDATE t SET c = c + -1 WHERE id = 1",
            "UPDATE t SET c = c + 1 WHERE id = 1 AND x = 2",
        ] {
            assert!(
                try_fast_literal_point(reject_sql).is_none(),
                "fast path must reject and fall back on: {reject_sql}"
            );
        }
        for ins_sql in [
            "INSERT INTO ledger (buyer, seller, amt) VALUES (1, 3, 10)",
            "INSERT INTO messages (session_id, role, body) VALUES (1, 'assistant', 'payload_msg_0_0')",
        ] {
            let fast = try_fast_literal_point(ins_sql).expect("fast literal INSERT should match");
            assert!(matches!(fast, Statement::Insert { source: crate::sql::parse::ast::InsertSource::LiteralValues(_), .. }));
        }
        assert!(try_fast_literal_point("INSERT INTO t VALUES (1, 'a''b')").is_none());
        assert!(try_fast_literal_point("INSERT INTO t VALUES (1); DROP TABLE t").is_none());
    }
}
