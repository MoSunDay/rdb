//! Unit tests for `sql::exec::sequence` (split from `sequence.rs` in `20-4`).

use super::*;

fn rows(specs: &[(i64, &str)]) -> Vec<Vec<Value>> {
    specs
        .iter()
        .map(|&(id, v)| vec![Value::Int(id), Value::Str(v.into())])
        .collect()
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Int(i) => i,
            _ => panic!("not an int"),
        })
        .collect()
}

#[test]
fn null_and_zero_auto_allocate_consecutively() {
    // 0 = i64 sentinel for a NULL slot (pre-coercion rows carry
    // Value::Null; use the real forms here).
    let mut r = vec![
        vec![Value::Null, Value::Str("a".into())],
        vec![Value::Int(0), Value::Str("b".into())],
        vec![Value::Null, Value::Str("c".into())],
    ];
    let w = assign(&mut r, 0, 1);
    assert_eq!(ids(&r), vec![1, 2, 3], "consecutive across the statement");
    assert_eq!(w.first_auto, Some(1));
    assert_eq!(w.next, 4);
}

#[test]
fn explicit_values_bump_the_floor() {
    // explicit 100 with autos after it: autos continue above 101
    let mut r = rows(&[(100, "a"), (0, "b"), (0, "c")]);
    let w = assign(&mut r, 0, 1);
    assert_eq!(ids(&r), vec![100, 101, 102]);
    assert_eq!(w.first_auto, Some(101));
    assert_eq!(w.next, 103);

    // explicit below the floor never bumps
    let mut r = rows(&[(5, "a"), (0, "b")]);
    let w = assign(&mut r, 0, 50);
    assert_eq!(ids(&r), vec![5, 50]);
    assert_eq!(w.next, 51, "floor 50 untouched by explicit 5");

    // non-positive explicit values are kept and never auto-allocated
    let mut r = rows(&[(-3, "a"), (0, "b")]);
    let w = assign(&mut r, 0, 7);
    assert_eq!(ids(&r), vec![-3, 7]);
    assert_eq!(w.next, 8);
}

#[test]
fn persist_target_reserves_batches() {
    // auto-allocating statements reserve a full batch ahead
    let w = Walk {
        next: 4,
        first_auto: Some(1),
    };
    assert_eq!(persist_target(1, &w), 65);

    // big statements reserve exactly what they consumed
    let w = Walk {
        next: 101,
        first_auto: Some(1),
    };
    assert_eq!(persist_target(1, &w), 101);

    // pure-explicit statements persist value+1 exactly (no padding)
    let w = Walk {
        next: 101,
        first_auto: None,
    };
    assert_eq!(persist_target(1, &w), 101);
}

#[test]
fn last_insert_id_value_set_and_get() {
    // Single test owns the mirror: unit tests run in parallel in one
    // process, so only this test may touch it.
    assert!(matches!(
        last_insert_id_value(&[Value::Int(41)]),
        Ok(Value::Int(41))
    ));
    assert!(matches!(last_insert_id_value(&[]), Ok(Value::Int(41))));
    assert!(last_insert_id_value(&[Value::Str("x".into())]).is_err());
    assert!(last_insert_id_value(&[Value::Int(1), Value::Int(2)]).is_err());
}

mod insert_path {
    //! INSERT-allocation integration over the stub engine (same
    //! shape as exec/write_tests.rs): proves the write path calls
    //! [`allocate`], rewrites rows and sets the session value.

    use super::super::*;
    use crate::sql::exec::{ddl, write, SqlSession};
    use crate::sql::parse::parse_statement;
    use crate::sql::storage::catalog;
    use crate::state::testutil;

    async fn world() -> crate::state::Shared {
        let shared = testutil::shared_with(testutil::test_config());
        ddl::run(
            &shared,
            parse_statement(
                "CREATE TABLE ai \
                 (id BIGINT AUTO_INCREMENT PRIMARY KEY, v VARCHAR(64) NULL)",
            )
            .unwrap(),
        )
        .await
        .unwrap();
        shared
    }

    async fn insert(shared: &crate::state::Shared, sess: &mut SqlSession, sql: &str) {
        write::insert(shared, sess, parse_statement(sql).unwrap())
            .await
            .unwrap();
    }

    async fn ids(shared: &crate::state::Shared) -> Vec<i64> {
        let rows = crate::sql::exec::scan::visible_rows(
            &shared.store,
            &catalog::lookup(shared, "ai").unwrap().unwrap(),
            shared.sql_ts.now(),
        )
        .unwrap();
        let mut out: Vec<i64> = rows
            .iter()
            .map(|r| match r[0] {
                Value::Int(i) => i,
                _ => panic!("non-int id"),
            })
            .collect();
        out.sort_unstable();
        out
    }

    #[tokio::test]
    async fn insert_allocates_for_missing_null_and_zero() {
        let shared = world().await;
        let mut sess = SqlSession::default();

        // column omitted entirely -> auto
        insert(&shared, &mut sess, "INSERT INTO ai (v) VALUES ('a')").await;
        assert_eq!(sess.last_insert_id, 1, "first generated id of stmt 1");
        // explicit NULL -> auto; explicit 0 -> auto (MySQL default mode)
        insert(
            &shared,
            &mut sess,
            "INSERT INTO ai (id, v) VALUES (NULL, 'b')",
        )
        .await;
        assert_eq!(sess.last_insert_id, 65);
        insert(&shared, &mut sess, "INSERT INTO ai (id, v) VALUES (0, 'c')").await;
        assert_eq!(sess.last_insert_id, 129);
        // one statement each -> batch reservation burns the tails
        assert_eq!(ids(&shared).await, vec![1, 65, 129]);

        // multi-row: consecutive WITHIN the statement, LAST_INSERT_ID
        // = first of them
        insert(
            &shared,
            &mut sess,
            "INSERT INTO ai (v) VALUES ('d'), ('e'), ('f')",
        )
        .await;
        assert_eq!(ids(&shared).await, vec![1, 65, 129, 193, 194, 195]);
        assert_eq!(sess.last_insert_id, 193);
    }

    #[tokio::test]
    async fn explicit_value_bumps_persisted_counter() {
        let shared = world().await;
        let mut sess = SqlSession::default();
        insert(&shared, &mut sess, "INSERT INTO ai (v) VALUES ('a')").await;
        insert(
            &shared,
            &mut sess,
            "INSERT INTO ai (id, v) VALUES (100, 'b')",
        )
        .await;
        assert_eq!(
            catalog::sequence_next(&shared, "ai"),
            101,
            "counter bumped to value+1"
        );
        assert_eq!(sess.last_insert_id, 1, "explicit rows do not touch it");
        insert(&shared, &mut sess, "INSERT INTO ai (v) VALUES ('c')").await;
        assert_eq!(ids(&shared).await, vec![1, 100, 101]);
        assert_eq!(sess.last_insert_id, 101);
    }

    /// The batch reservation actually persists through the stub raft
    /// path: after one 1-row auto INSERT the counter sits at 65, so
    /// the next statement takes 65 (63 burned ids -- accepted gaps).
    #[tokio::test]
    async fn batch_reservation_persists_through_raft() {
        let shared = world().await;
        let mut sess = SqlSession::default();
        insert(&shared, &mut sess, "INSERT INTO ai (v) VALUES ('a')").await;
        assert_eq!(catalog::sequence_next(&shared, "ai"), 65);
        insert(&shared, &mut sess, "INSERT INTO ai (v) VALUES ('b')").await;
        assert_eq!(ids(&shared).await, vec![1, 65]);
        assert_eq!(sess.last_insert_id, 65);
    }

    /// Stub raft with a REAL queue->apply window: entries sent on
    /// `apply_tx` park for 50ms in a background loop before landing
    /// in the FSM view, so a floor read in `allocate` observes only
    /// FSM-APPLIED bumps -- exactly the production shape, where the
    /// bump becomes visible only after the queued entry commits.
    async fn world_with_delayed_apply() -> crate::state::Shared {
        let shared = testutil::shared_with(testutil::test_config());
        let raft = Arc::clone(&shared.raft);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::state::ApplyReq>(64);
        tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                {
                    let mut guard = raft.write().unwrap();
                    guard
                        .kv
                        .insert(req.entry.key.clone(), req.entry.value.clone());
                    guard.apply_count += 1;
                }
                let _ = req.reply.send(Ok(()));
            }
        });
        shared.raft.write().unwrap().apply_tx = Some(tx);
        shared
    }

    /// Deterministic repro of the queue->apply window race: the
    /// floor read in `allocate` sees only FSM-APPLIED bumps, so a
    /// concurrent INSERT racing a queued-but-unapplied bump re-reads
    /// the OLD floor and hands out overlapping ids -- the row
    /// store's PK upsert then silently overwrites the earlier row
    /// (data corruption, not a visible error). The 50ms apply delay
    /// widens the window to certainty: 4 tasks x (3 single-row + 2
    /// two-row INSERTs) = 28 ids must all stay distinct. Sentinel
    /// for the CATALOG_MUX serialization fix.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_inserts_never_share_ids_when_apply_lags() {
        let shared = Arc::new(world_with_delayed_apply().await);
        ddl::run(
            &shared,
            parse_statement(
                "CREATE TABLE ai \
                 (id BIGINT AUTO_INCREMENT PRIMARY KEY, v VARCHAR(64) NULL)",
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let mut tasks = Vec::new();
        for t in 0..4u8 {
            let shared = Arc::clone(&shared);
            tasks.push(tokio::spawn(async move {
                let mut sess = SqlSession::default();
                for i in 0..3 {
                    insert(
                        &shared,
                        &mut sess,
                        &format!("INSERT INTO ai (v) VALUES ('{t}-{i}')"),
                    )
                    .await;
                }
                for _ in 0..2 {
                    insert(
                        &shared,
                        &mut sess,
                        &format!("INSERT INTO ai (v) VALUES ('{t}-a'), ('{t}-b')"),
                    )
                    .await;
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let got = ids(&shared).await;
        assert_eq!(got.len(), 28, "one visible row per INSERTed row: {got:?}");
        let distinct: std::collections::HashSet<_> = got.iter().collect();
        assert_eq!(
            distinct.len(),
            28,
            "duplicate ids mean the PK upsert silently overwrote a row: {got:?}"
        );
    }

    #[tokio::test]
    async fn with_session_last_insert_id_isolates_concurrent_tasks() {
        let t1 = tokio::spawn(async {
            let (v, updated) = with_session_last_insert_id(10, async {
                tokio::task::yield_now().await;
                let a = last_insert_id_value(&[]).unwrap();
                let _ = last_insert_id_value(&[Value::Int(111)]).unwrap();
                tokio::task::yield_now().await;
                let b = last_insert_id_value(&[]).unwrap();
                (a, b)
            })
            .await;
            (v, updated)
        });
        let t2 = tokio::spawn(async {
            let (v, updated) = with_session_last_insert_id(20, async {
                let a = last_insert_id_value(&[]).unwrap();
                let _ = last_insert_id_value(&[Value::Int(222)]).unwrap();
                tokio::task::yield_now().await;
                let b = last_insert_id_value(&[]).unwrap();
                (a, b)
            })
            .await;
            (v, updated)
        });
        assert_eq!(t1.await.unwrap(), ((Value::Int(10), Value::Int(111)), 111));
        assert_eq!(t2.await.unwrap(), ((Value::Int(20), Value::Int(222)), 222));
    }
}
