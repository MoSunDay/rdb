//! Regression tests for `09-3`: PkRange early-limit guards (`DISTINCT`,
//! `GROUP BY`, `HAVING`, aggregates, `OFFSET`), nested JOIN predicate pushdown
//! safety, and non-blocking `generate_baton`.

use std::sync::atomic::AtomicU64;

use crate::sql::exec::{execute, ExecOutcome, SqlSession};
use crate::sql::hrana::baton::generate_baton;
use crate::sql::parse::ast::{BinOp, Expr, IndexHint, TableRef};
use crate::sql::parse::parse_statement;
use crate::sql::plan;
use crate::sql::storage::catalog;
use crate::sql::storage::schema::Value;
use crate::state::testutil;

use super::pushdown_for_side;

async fn exec_sql(shared: &crate::state::Shared, sess: &mut SqlSession, sql: &str) -> ExecOutcome {
    let stmt = parse_statement(sql).unwrap_or_else(|e| panic!("parse `{sql}`: {e}"));
    execute(shared, sess, stmt)
        .await
        .unwrap_or_else(|e| panic!("exec `{sql}`: {e}"))
}

fn rows_of(out: ExecOutcome) -> Vec<Vec<Value>> {
    match out {
        ExecOutcome::Rows { rows, .. } => rows,
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[tokio::test]
async fn pk_range_early_limit_guards_distinct_group_having_and_agg() {
    let mut cfg = testutil::test_config();
    cfg.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = testutil::shared_with(cfg);
    let mut sess = SqlSession::default();
    exec_sql(
        &shared,
        &mut sess,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, grp VARCHAR(32), val BIGINT)",
    )
    .await;
    // Rows 1..=4 share grp=a, rows 5..=6 have grp=b, row 7 has grp=c.
    for (id, grp, val) in [
        (1, "a", 10),
        (2, "a", 20),
        (3, "a", 30),
        (4, "a", 40),
        (5, "b", 50),
        (6, "b", 60),
        (7, "c", 70),
    ] {
        exec_sql(
            &shared,
            &mut sess,
            &format!("INSERT INTO items (id, grp, val) VALUES ({id}, '{grp}', {val})"),
        )
        .await;
    }

    // 1. DISTINCT + LIMIT over PkRange must NOT stop after 2 raw rows (a, a).
    let r = rows_of(
        exec_sql(
            &shared,
            &mut sess,
            "SELECT DISTINCT grp FROM items WHERE id >= 1 ORDER BY grp LIMIT 2",
        )
        .await,
    );
    assert_eq!(
        r,
        vec![vec![Value::Str("a".into())], vec![Value::Str("b".into())]]
    );

    // 2. GROUP BY + COUNT(*) + LIMIT must aggregate ALL rows before limiting groups.
    let r = rows_of(
        exec_sql(
            &shared,
            &mut sess,
            "SELECT grp, COUNT(*) FROM items WHERE id >= 1 GROUP BY grp ORDER BY grp LIMIT 2",
        )
        .await,
    );
    assert_eq!(
        r,
        vec![
            vec![Value::Str("a".into()), Value::Int(4)],
            vec![Value::Str("b".into()), Value::Int(2)],
        ]
    );

    // 3. GROUP BY + HAVING + LIMIT must NOT truncate before HAVING filters.
    let r = rows_of(
        exec_sql(
            &shared,
            &mut sess,
            "SELECT grp, COUNT(*) FROM items WHERE id >= 1 GROUP BY grp HAVING COUNT(*) = 2 LIMIT 1",
        )
        .await,
    );
    assert_eq!(r, vec![vec![Value::Str("b".into()), Value::Int(2)]]);

    // 4. Ungrouped aggregate COUNT(*) + LIMIT 1 must count all 7 rows, NOT stop at 1.
    let r = rows_of(
        exec_sql(
            &shared,
            &mut sess,
            "SELECT COUNT(*) FROM items WHERE id >= 1 LIMIT 1",
        )
        .await,
    );
    assert_eq!(r, vec![vec![Value::Int(7)]]);

    // Verify planner produces PkRange { limit: None } for DISTINCT / GROUP BY / HAVING / COUNT(*).
    let schema = catalog::lookup(&shared, "items").unwrap().unwrap();
    for guarded_sql in [
        "SELECT DISTINCT grp FROM items WHERE id >= 1 ORDER BY grp LIMIT 2",
        "SELECT grp, COUNT(*) FROM items WHERE id >= 1 GROUP BY grp ORDER BY grp LIMIT 2",
        "SELECT grp, COUNT(*) FROM items WHERE id >= 1 GROUP BY grp HAVING COUNT(*) = 2 LIMIT 1",
        "SELECT COUNT(*) FROM items WHERE id >= 1 LIMIT 1",
    ] {
        let crate::sql::parse::ast::Statement::Select(gq) = parse_statement(guarded_sql).unwrap()
        else {
            panic!("select");
        };
        let gp = plan::plan_query(
            &shared.store,
            &schema,
            None,
            &gq,
            &IndexHint::default(),
            true,
        );
        assert!(
            matches!(gp, Ok(plan::Path::PkRange { limit: None, .. })),
            "expected PkRange {{ limit: None }} for `{guarded_sql}`, got {gp:?}"
        );
    }

    // 5. Pure projection + OFFSET + LIMIT still works cleanly with PkRange early-limit.
    let stmt =
        parse_statement("SELECT id, val FROM items WHERE id >= 1 ORDER BY id LIMIT 2 OFFSET 3")
            .unwrap();
    let crate::sql::parse::ast::Statement::Select(q) = stmt else {
        panic!("select");
    };
    let p = plan::plan_query(
        &shared.store,
        &schema,
        None,
        &q,
        &IndexHint::default(),
        true,
    );
    assert!(matches!(p, Ok(plan::Path::PkRange { limit: Some(5), .. })));
    let r = rows_of(
        exec_sql(
            &shared,
            &mut sess,
            "SELECT id, val FROM items WHERE id >= 1 ORDER BY id LIMIT 2 OFFSET 3",
        )
        .await,
    );
    assert_eq!(
        r,
        vec![
            vec![Value::Int(4), Value::Int(40)],
            vec![Value::Int(5), Value::Int(50)],
        ]
    );
}

#[tokio::test]
async fn nested_joins_preserve_left_join_null_semantics_and_pushdown_guards() {
    let shared = testutil::shared_with(testutil::test_config());
    let mut sess = SqlSession::default();
    for tbl in ["ja", "jb", "jc"] {
        exec_sql(
            &shared,
            &mut sess,
            &format!("CREATE TABLE {tbl} (id BIGINT PRIMARY KEY, k BIGINT)"),
        )
        .await;
    }
    exec_sql(&shared, &mut sess, "INSERT INTO ja VALUES (1, 10), (2, 20)").await;
    exec_sql(&shared, &mut sess, "INSERT INTO jb VALUES (1, 10), (2, 20)").await;
    exec_sql(&shared, &mut sess, "INSERT INTO jc VALUES (1, 10)").await;

    // (ja INNER JOIN jb) LEFT JOIN jc WHERE jc.id IS NULL -> row id=2 must survive.
    let r = rows_of(
        exec_sql(
            &shared,
            &mut sess,
            "SELECT ja.id, jc.id FROM ja INNER JOIN jb ON ja.id = jb.id LEFT JOIN jc ON jb.id = jc.id WHERE jc.id IS NULL ORDER BY ja.id",
        )
        .await,
    );
    assert_eq!(r, vec![vec![Value::Int(2), Value::Null]]);

    // pushdown_for_side must reject columnless constants, unqualified columns, and RANDOM().
    let side = TableRef::Table {
        name: "ja".into(),
        alias: Some("a".into()),
        index_hint: IndexHint::default(),
    };
    let const_eq = Expr::BinaryOp {
        left: Box::new(Expr::Lit(Value::Int(1))),
        op: BinOp::Eq,
        right: Box::new(Expr::Lit(Value::Int(1))),
    };
    assert!(pushdown_for_side(&const_eq, &side).is_none());

    let unqual = Expr::BinaryOp {
        left: Box::new(Expr::Col {
            table: None,
            name: "id".into(),
        }),
        op: BinOp::Eq,
        right: Box::new(Expr::Lit(Value::Int(1))),
    };
    assert!(pushdown_for_side(&unqual, &side).is_none());

    let nondet = Expr::BinaryOp {
        left: Box::new(Expr::Col {
            table: Some("a".into()),
            name: "id".into(),
        }),
        op: BinOp::Gt,
        right: Box::new(Expr::Func {
            name: "random".into(),
            args: vec![],
        }),
    };
    assert!(pushdown_for_side(&nondet, &side).is_none());

    // Baton tokens are unique 128-bit hex + sequence via getrandom(2).
    let seq = AtomicU64::new(0);
    let b1 = generate_baton(&seq);
    let b2 = generate_baton(&seq);
    assert_ne!(b1, b2);
    assert!(b1.ends_with("-0") && b2.ends_with("-1"));
}

#[tokio::test]
async fn t05_t08_mget_unique_in_and_lower_like_join() {
    let mut cfg = testutil::test_config();
    cfg.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = testutil::shared_with(cfg);
    let mut s1 = SqlSession::default();
    let mut s2 = SqlSession::default();

    exec_sql(
        &shared,
        &mut s1,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, email VARCHAR(64) UNIQUE, name VARCHAR(64))",
    )
    .await;
    exec_sql(
        &shared,
        &mut s1,
        "CREATE TABLE files (id BIGINT PRIMARY KEY, path VARCHAR(64))",
    )
    .await;
    for i in 1..=200 {
        exec_sql(
            &shared,
            &mut s1,
            &format!("INSERT INTO users VALUES ({i}, 'u{i}@ex', 'Handle_User_{i}')"),
        )
        .await;
        exec_sql(
            &shared,
            &mut s1,
            &format!("INSERT INTO files VALUES ({i}, 'src/file_{i}.rs')"),
        )
        .await;
    }

    // T07: PK IN (...) via multi_get_physical + ORDER BY pk ASC + LIMIT
    let r = rows_of(
        exec_sql(
            &shared,
            &mut s1,
            "SELECT id, email FROM users WHERE id IN (150, 3, 99, 3, 999) ORDER BY id ASC LIMIT 2",
        )
        .await,
    );
    assert_eq!(
        r,
        vec![
            vec![Value::Int(3), Value::Str("u3@ex".into())],
            vec![Value::Int(99), Value::Str("u99@ex".into())],
        ]
    );

    // T07: Single-column UNIQUE index point lookup
    let r = rows_of(
        exec_sql(
            &shared,
            &mut s1,
            "SELECT id, name FROM users WHERE email = 'u123@ex'",
        )
        .await,
    );
    assert_eq!(
        r,
        vec![vec![Value::Int(123), Value::Str("Handle_User_123".into())]]
    );

    // T07 MVCC snapshot safety inside clean read-only txn:
    exec_sql(&shared, &mut s2, "BEGIN").await;
    let before = rows_of(exec_sql(&shared, &mut s2, "SELECT name FROM users WHERE id = 10").await);
    exec_sql(
        &shared,
        &mut s1,
        "UPDATE users SET name = 'Mutated_10' WHERE id = 10",
    )
    .await;
    let during = rows_of(exec_sql(&shared, &mut s2, "SELECT name FROM users WHERE id = 10").await);
    assert_eq!(before, during);
    exec_sql(&shared, &mut s2, "COMMIT").await;

    // T08: Fused LOWER(...) LIKE LOWER(...) + adaptive HashJoin (small left JOIN larger right)
    let r = rows_of(
        exec_sql(
            &shared,
            &mut s1,
            "SELECT u.id, f.path FROM users u INNER JOIN files f ON f.id = u.id WHERE LOWER(u.name) LIKE LOWER('%user\\_19%') ORDER BY u.id LIMIT 3",
        )
        .await,
    );
    assert_eq!(
        r,
        vec![
            vec![Value::Int(19), Value::Str("src/file_19.rs".into())],
            vec![Value::Int(190), Value::Str("src/file_190.rs".into())],
            vec![Value::Int(191), Value::Str("src/file_191.rs".into())],
        ]
    );
}
