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
