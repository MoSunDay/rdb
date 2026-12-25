//! WP5 production-readiness E2E: real-process MySQL-wire tests for
//! - H2-1 concurrent UNIQUE INSERT serialization (12 racers -> 1 winner, 11x 1062);
//! - H2-2 same-column index isolation, duplicate same-kind refusal, and
//!   failed CREATE UNIQUE INDEX backfill catalog rollback;
//! - Per-session `LAST_INSERT_ID()` isolation across two connections;
//! - `FOR UPDATE` row latches blocking concurrent DML writes with MySQL 1205;
//! - 3-way hash join (`side.offset` + typed keys), `DateTime` vs `Date`,
//!   `NULL LIKE`, prepared `JOIN ON` & `InSubquery` placeholder ordering,
//!   Vector ANN nearest ordering + WHERE fallback, arithmetic/string/depth
//!   DoS guards, and per-connection prepared-statement cap (1024 -> 1461).

use std::sync::Arc;

use mysql_async::prelude::Queryable;
use mysql_async::Value as MVal;

use crate::common;
use common::mysql::{connect_root, ddl, one, rows, run, s, server_error, world, ER_DUP_ENTRY};

const ER_LOCK_WAIT_TIMEOUT: u16 = 1205;
const ER_MAX_PREPARED_STMT_COUNT_REACHED: u16 = 1461;

#[tokio::test]
async fn h2_1_concurrent_unique_inserts_enforce_exactly_one_winner() {
    let (node, mut admin) = world("wp5-h2-1").await;
    ddl(
        &mut admin,
        "CREATE TABLE uq_race (id BIGINT PRIMARY KEY, email VARCHAR(64) UNIQUE)",
    )
    .await;

    const RACERS: usize = 12;
    let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut conns = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        conns.push(connect_root(&node).await);
    }

    let mut handles = Vec::with_capacity(RACERS);
    for (idx, mut c) in conns.into_iter().enumerate() {
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            let sql = format!(
                "INSERT INTO uq_race VALUES ({}, 'dup@example.com')",
                idx + 1
            );
            c.query_drop(sql).await
        }));
    }

    let mut ok_count = 0usize;
    let mut dup_count = 0usize;
    for h in handles {
        match h.await.expect("racer task") {
            Ok(()) => ok_count += 1,
            Err(mysql_async::Error::Server(se)) if se.code == ER_DUP_ENTRY => dup_count += 1,
            Err(other) => panic!("unexpected racer error: {other:?}"),
        }
    }
    assert_eq!(ok_count, 1, "exactly one concurrent UNIQUE insert must win");
    assert_eq!(
        dup_count,
        RACERS - 1,
        "all losing racers must receive MySQL 1062"
    );
    assert_eq!(
        one(&mut admin, "SELECT COUNT(*) FROM uq_race").await,
        s("1")
    );
}

#[tokio::test]
async fn h2_2_same_column_index_isolation_and_failed_backfill_rollback() {
    let (_node, mut c) = world("wp5-h2-2").await;
    ddl(&mut c, "CREATE TABLE idx_t (id BIGINT PRIMARY KEY, v INT)").await;
    run(&mut c, "INSERT INTO idx_t VALUES (1, 10), (2, 10)").await;

    // 1. Sibling secondary indexes on the same column get isolated namespaces
    //    (COMPOSITE_INDEX_NS_BIT | id), so DROP INDEX on one never wipes the other.
    ddl(&mut c, "CREATE INDEX idx_v ON idx_t (v)").await;
    ddl(&mut c, "CREATE INDEX idx_v2 ON idx_t (v)").await;
    ddl(&mut c, "DROP INDEX idx_v2 ON idx_t").await;
    let after_drop = rows(&mut c, "SELECT id FROM idx_t WHERE v = 10 ORDER BY id").await;
    assert_eq!(
        after_drop.len(),
        2,
        "dropping sibling idx_v2 must preserve idx_v"
    );

    // 2. CREATE UNIQUE INDEX fails on existing duplicates AND rolls back
    //    its catalog entry (must not linger in SHOW INDEX).
    let dup_backfill = server_error(&mut c, "CREATE UNIQUE INDEX uk_v ON idx_t (v)").await;
    assert_eq!(dup_backfill.code, ER_DUP_ENTRY, "{dup_backfill:?}");
    let indexes = rows(&mut c, "SHOW INDEX FROM idx_t").await;
    let names: Vec<String> = indexes
        .iter()
        .filter_map(|r| match r.get(2) {
            Some(MVal::Bytes(b)) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        })
        .collect();
    assert!(
        !names.iter().any(|n| n.eq_ignore_ascii_case("uk_v")),
        "failed CREATE UNIQUE INDEX must roll back catalog: {names:?}"
    );

    // 3. Remove duplicate row -> CREATE UNIQUE INDEX succeeds alongside idx_v.
    //    Dropping idx_v sweeps ONLY 0x21 keys and leaves uk_v (0x22) intact!
    run(&mut c, "DELETE FROM idx_t WHERE id = 2").await;
    ddl(&mut c, "CREATE UNIQUE INDEX uk_v ON idx_t (v)").await;
    ddl(&mut c, "DROP INDEX idx_v ON idx_t").await;
    let still_unique = server_error(&mut c, "INSERT INTO idx_t VALUES (3, 10)").await;
    assert_eq!(
        still_unique.code, ER_DUP_ENTRY,
        "dropping secondary idx_v must NOT wipe coexisting unique uk_v: {still_unique:?}"
    );
}

#[tokio::test]
async fn last_insert_id_session_isolation_and_for_update_blocks_concurrent_dml() {
    let (node, mut c1) = world("wp5-sess-lock").await;
    let mut c2 = connect_root(&node).await;

    ddl(
        &mut c1,
        "CREATE TABLE seq_t (id BIGINT AUTO_INCREMENT PRIMARY KEY, v VARCHAR(32))",
    )
    .await;

    // 1. Per-session LAST_INSERT_ID() isolation across two live connections.
    run(&mut c1, "INSERT INTO seq_t (v) VALUES ('a')").await;
    let id1 = one(&mut c1, "SELECT LAST_INSERT_ID()").await;
    run(&mut c2, "INSERT INTO seq_t (v) VALUES ('b')").await;
    let id2 = one(&mut c2, "SELECT LAST_INSERT_ID()").await;
    assert_ne!(id1, id2, "two inserts must allocate distinct ids");
    assert_eq!(
        one(&mut c1, "SELECT LAST_INSERT_ID()").await,
        id1,
        "c2's INSERT must NOT clobber c1's LAST_INSERT_ID()"
    );
    assert_eq!(one(&mut c1, "SELECT LAST_INSERT_ID(999)").await, s("999"));
    assert_eq!(
        one(&mut c2, "SELECT LAST_INSERT_ID()").await,
        id2,
        "c1's LAST_INSERT_ID(999) must NOT leak into c2"
    );

    // 2. FOR UPDATE row latch blocks concurrent UPDATE and DELETE with 1205,
    //    and releases cleanly upon COMMIT.
    run(&mut c1, "BEGIN").await;
    let locked = rows(&mut c1, "SELECT id, v FROM seq_t WHERE id = 1 FOR UPDATE").await;
    assert_eq!(locked.len(), 1);

    let upd_err = server_error(&mut c2, "UPDATE seq_t SET v = 'hijack' WHERE id = 1").await;
    assert_eq!(upd_err.code, ER_LOCK_WAIT_TIMEOUT, "{upd_err:?}");
    let del_err = server_error(&mut c2, "DELETE FROM seq_t WHERE id = 1").await;
    assert_eq!(del_err.code, ER_LOCK_WAIT_TIMEOUT, "{del_err:?}");

    run(&mut c1, "COMMIT").await;
    run(&mut c2, "UPDATE seq_t SET v = 'after' WHERE id = 1").await;
    assert_eq!(
        one(&mut c2, "SELECT v FROM seq_t WHERE id = 1").await,
        s("after")
    );
}

#[tokio::test]
async fn sql_correctness_three_way_join_datetime_like_ann_and_prepared_limits() {
    let (node, mut c) = world("wp5-exec").await;

    // 1. 3-way hash join (exercises `side.offset + pos` on left multi-side)
    //    plus BOOL / DATE / DATETIME hash-join keys.
    ddl(
        &mut c,
        "CREATE TABLE ja (id BIGINT PRIMARY KEY, tag VARCHAR(16), flag BOOL, d DATE)",
    )
    .await;
    ddl(
        &mut c,
        "CREATE TABLE jb (id BIGINT PRIMARY KEY, a_id BIGINT, tag VARCHAR(16), flag BOOL, d DATE)",
    )
    .await;
    ddl(
        &mut c,
        "CREATE TABLE jc (id BIGINT PRIMARY KEY, b_id BIGINT, label VARCHAR(16))",
    )
    .await;
    run(
        &mut c,
        "INSERT INTO ja VALUES (10, 'alpha', TRUE, '2024-03-01'), (20, 'beta', FALSE, '2024-03-02')",
    )
    .await;
    run(
        &mut c,
        "INSERT INTO jb VALUES (100, 10, 'x', TRUE, '2024-03-01'), (200, 20, 'y', FALSE, '2024-03-02')",
    )
    .await;
    run(
        &mut c,
        "INSERT INTO jc VALUES (1, 100, 'hit1'), (2, 200, 'hit2')",
    )
    .await;

    let joined = rows(
        &mut c,
        "SELECT a.id, b.id, c.label \
         FROM ja a JOIN jb b ON a.id = b.a_id JOIN jc c ON b.id = c.b_id \
         ORDER BY a.id",
    )
    .await;
    assert_eq!(
        joined,
        vec![
            vec![s("10"), s("100"), s("hit1")],
            vec![s("20"), s("200"), s("hit2")],
        ]
    );
    let typed_join = rows(
        &mut c,
        "SELECT a.id FROM ja a JOIN jb b ON a.flag = b.flag AND a.d = b.d ORDER BY a.id",
    )
    .await;
    assert_eq!(typed_join, vec![vec![s("10")], vec![s("20")]]);

    // 2. DateTime vs Date comparison order + NULL LIKE propagation.
    assert_eq!(
        rows(
            &mut c,
            "SELECT (DATETIME '2024-01-02 12:00:00' > DATE '2024-01-02'), \
                    (DATE '2024-01-02' < DATETIME '2024-01-02 12:00:00'), \
                    (NULL LIKE '%a%'), ('abc' LIKE NULL)",
        )
        .await,
        vec![vec![s("1"), s("1"), MVal::NULL, MVal::NULL]]
    );

    // 3. Prepared binary protocol: JOIN ON binds BEFORE WHERE, and
    //    InSubquery counts/binds its left expression.
    let st_join = c
        .prep("SELECT a.id FROM ja a JOIN jb b ON a.id = b.a_id AND b.tag = ? WHERE a.tag = ?")
        .await
        .expect("prep join");
    let got_join: Vec<i64> = c.exec(&st_join, ("x", "alpha")).await.expect("exec join");
    assert_eq!(got_join, vec![10]);

    let st_in = c
        .prep("SELECT 1 WHERE ? IN (SELECT id FROM ja WHERE tag = ?)")
        .await
        .expect("prep in_subquery");
    let got_in: Vec<i64> = c.exec(&st_in, (20i64, "beta")).await.expect("exec in");
    assert_eq!(got_in, vec![1]);

    // 4. Vector ANN returns NEAREST vectors (not farthest) and declines to
    //    exact scan when a WHERE filter is present.
    ddl(
        &mut c,
        "CREATE TABLE vec_t (id BIGINT PRIMARY KEY, v VECTOR(2) NOT NULL)",
    )
    .await;
    let mut vals = Vec::new();
    for i in 1..=25i64 {
        vals.push(format!("({i}, '[{i}.0, 0.0]')"));
    }
    run(
        &mut c,
        &format!("INSERT INTO vec_t VALUES {}", vals.join(", ")),
    )
    .await;
    ddl(
        &mut c,
        "CREATE VECTOR INDEX vidx ON vec_t (v) WITH (METRIC 'euclidean', NPROBE 1)",
    )
    .await;
    let nearest = rows(
        &mut c,
        "SELECT id FROM vec_t ORDER BY DISTANCE(v, '[0.0, 0.0]', 'euclidean') LIMIT 2",
    )
    .await;
    assert_eq!(nearest, vec![vec![s("1")], vec![s("2")]]);
    let filtered = rows(
        &mut c,
        "SELECT id FROM vec_t WHERE id >= 20 ORDER BY DISTANCE(v, '[0.0, 0.0]', 'euclidean') LIMIT 2",
    )
    .await;
    assert_eq!(filtered, vec![vec![s("20")], vec![s("21")]]);

    // 5. Overflow / string-cap / nesting-depth DoS safety over wire.
    assert_eq!(
        one(
            &mut c,
            "SELECT REPLACE(REPEAT('a', 10000), 'a', REPEAT('b', 10000))"
        )
        .await,
        MVal::NULL
    );
    let _ = server_error(
        &mut c,
        "SELECT CAST('9999999999999999999999999999999999999999' AS DECIMAL(38, 0))",
    )
    .await;
    let deep_sql = format!("SELECT {}1{}", "(".repeat(280), ")".repeat(280));
    let _ = server_error(&mut c, &deep_sql).await;

    // 6. Per-connection prepared statement cap (1024 -> 1461).
    //    Disable mysql_async's default 10-entry LRU eviction so all 1024
    //    statements stay open on the server simultaneously.
    let port: u16 = node.mysql.rsplit(':').next().unwrap().parse().unwrap();
    let opts = mysql_async::OptsBuilder::default()
        .ip_or_hostname("127.0.0.1")
        .tcp_port(port)
        .user(Some("root"))
        .pass(Some(common::mysql::PASS))
        .stmt_cache_size(2048);
    let mut cap_conn = mysql_async::Conn::new(opts).await.expect("cap_conn");
    let mut first_stmt = None;
    for i in 0..1024 {
        let st = cap_conn
            .prep(format!("SELECT {i} + ?"))
            .await
            .unwrap_or_else(|e| panic!("prep {i} failed: {e:?}\n{}", node.ctx()));
        if first_stmt.is_none() {
            first_stmt = Some(st);
        }
    }
    match cap_conn.prep("SELECT 1024 + ?").await {
        Err(mysql_async::Error::Server(se)) => {
            assert_eq!(se.code, ER_MAX_PREPARED_STMT_COUNT_REACHED, "{se:?}");
        }
        other => panic!(
            "expected 1461 on 1025th prepared stmt, got {other:?}\n{}",
            node.ctx()
        ),
    }
    // Closing one statement frees a slot so preparing another succeeds again.
    cap_conn
        .close(first_stmt.expect("first stmt"))
        .await
        .expect("close stmt");
    let _ = cap_conn
        .prep("SELECT 1025 + ?")
        .await
        .expect("prep after close frees a slot");
    // Default mysql_async LRU eviction (pipelined COM_STMT_CLOSE +
    // COM_STMT_PREPARE across >10 distinct statements) stays frame-safe.
    let mut lru_conn = connect_root(&node).await;
    for i in 0..30i64 {
        let st = lru_conn
            .prep(format!("SELECT {i} + ?"))
            .await
            .unwrap_or_else(|e| panic!("lru prep {i}: {e:?}"));
        let got: Vec<i64> = lru_conn.exec(&st, (10i64,)).await.expect("lru exec");
        assert_eq!(got, vec![i + 10]);
    }

    // Server stays alive and serves queries normally after hitting cap.
    assert_eq!(one(&mut c, "SELECT 42").await, s("42"));
}

#[cfg(feature = "legacy-raft")]
#[tokio::test]
async fn cluster_2pc_aborted_unique_update_preserves_live_unique_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let nodes = common::start_sql_cluster(dir.path(), 3).await;
    let mut c0 = connect_root(&nodes[0]).await;

    ddl(
        &mut c0,
        "CREATE TABLE u2pc (id BIGINT PRIMARY KEY, code VARCHAR(32) UNIQUE)",
    )
    .await;
    // Wait for schema replication across all 3 nodes.
    let mut c1 = connect_root(&nodes[1]).await;
    let mut c2 = connect_root(&nodes[2]).await;
    common::mysql::wait_table(&mut c1, "u2pc", true).await;
    common::mysql::wait_table(&mut c2, "u2pc", true).await;

    // Seed 12 rows so PKs and unique keys span all 3 slot owners.
    let vals: Vec<String> = (1..=12).map(|i| format!("({i}, 'code_{i}')")).collect();
    run(
        &mut c0,
        &format!("INSERT INTO u2pc VALUES {}", vals.join(", ")),
    )
    .await;

    // Multi-row distributed 2PC txn: updates row 1's unique key (`code_1` ->
    // `code_1_moved`, generating a UniqueDel('code_1') + UniquePut) AND also
    // updates rows 2..=12 to collide with existing unique value `code_12`.
    // The 2PC prepare MUST veto with 1062 and ABORT across all participants.
    run(&mut c0, "BEGIN").await;
    run(
        &mut c0,
        "UPDATE u2pc SET code = 'code_1_moved' WHERE id = 1",
    )
    .await;
    run(&mut c0, "UPDATE u2pc SET code = 'code_12' WHERE id = 2").await;
    let commit_err = server_error(&mut c0, "COMMIT").await;
    assert_eq!(commit_err.code, ER_DUP_ENTRY, "{commit_err:?}");

    // Critical WP5 2PC invariant: aborting Prepare MUST preserve row 1's live
    // unique entry `code_1` — a fresh INSERT claiming `code_1` must still
    // be rejected with 1062!
    let dup_after_abort = server_error(&mut c1, "INSERT INTO u2pc VALUES (999, 'code_1')").await;
    assert_eq!(
        dup_after_abort.code, ER_DUP_ENTRY,
        "aborted 2PC Prepare must NOT delete live unique key `code_1`: {dup_after_abort:?}"
    );
    assert_eq!(
        one(&mut c2, "SELECT code FROM u2pc WHERE id = 1").await,
        s("code_1")
    );
    assert_eq!(one(&mut c2, "SELECT COUNT(*) FROM u2pc").await, s("12"));
}
