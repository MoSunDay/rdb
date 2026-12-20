//! 02-1 concurrency correctness E2E (real-process MySQL wire):
//! 1) 16 concurrent connections performing disjoint INSERT/UPDATE/DELETE with
//!    immediate read-your-own-writes linearizability assertions;
//! 2) 12 concurrent writers racing on the SAME PK inside explicit BEGIN/COMMIT
//!    enforcing First-Committer-Wins (MySQL 1213) with zero lost updates;
//! 3) 16 concurrent explicit transactions updating disjoint PKs succeeding with
//!    zero false conflicts;
//! 4) Concurrent UNIQUE UPDATE race enforcing exactly one winner + MySQL 1062.

use std::sync::Arc;

use mysql_async::prelude::Queryable;

use crate::common;
use common::mysql::{connect_root, ddl, one, run, s, world, ER_DUP_ENTRY};

const ER_LOCK_DEADLOCK: u16 = 1213;

#[tokio::test]
async fn disjoint_16_clients_autocommit_write_and_read_your_writes() {
    let (node, mut admin) = world("02-1-disjoint-ac").await;
    ddl(
        &mut admin,
        "CREATE TABLE kv_conc (id BIGINT PRIMARY KEY, val BIGINT NOT NULL, tag VARCHAR(32) UNIQUE)",
    )
    .await;

    const CLIENTS: usize = 16;
    const ROUNDS: usize = 10;
    let barrier = Arc::new(tokio::sync::Barrier::new(CLIENTS));
    let mut handles = Vec::with_capacity(CLIENTS);

    for cid in 0..CLIENTS {
        let mut conn = connect_root(&node).await;
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            let pk = (cid + 1) as i64;
            conn.query_drop(format!(
                "INSERT INTO kv_conc VALUES ({pk}, 0, 'tag-{cid}-0')"
            ))
            .await
            .expect("disjoint insert");
            for r in 1..=ROUNDS {
                let v = (cid * 100 + r) as i64;
                conn.query_drop(format!(
                    "UPDATE kv_conc SET val = {v}, tag = 'tag-{cid}-{r}' WHERE id = {pk}"
                ))
                .await
                .expect("disjoint update");
                // Strict linearizability: immediate read must see our just-committed value.
                let got: Option<i64> = conn
                    .query_first(format!("SELECT val FROM kv_conc WHERE id = {pk}"))
                    .await
                    .expect("read-your-writes select");
                assert_eq!(got, Some(v), "client {cid} round {r} missed own commit");
            }
        }));
    }

    for h in handles {
        h.await.expect("worker panicked");
    }
    assert_eq!(
        one(&mut admin, "SELECT COUNT(*) FROM kv_conc").await,
        s(&CLIENTS.to_string())
    );
    let expected_sum: usize = (0..CLIENTS).map(|c| c * 100 + ROUNDS).sum();
    assert_eq!(
        one(&mut admin, "SELECT SUM(val) FROM kv_conc").await,
        s(&expected_sum.to_string())
    );
}

#[tokio::test]
async fn disjoint_16_explicit_txns_commit_with_zero_false_conflicts() {
    let (node, mut admin) = world("02-1-disjoint-tx").await;
    ddl(
        &mut admin,
        "CREATE TABLE acct_disjoint (id BIGINT PRIMARY KEY, bal BIGINT NOT NULL)",
    )
    .await;

    const CLIENTS: usize = 16;
    for id in 1..=CLIENTS {
        run(
            &mut admin,
            &format!("INSERT INTO acct_disjoint VALUES ({id}, 100)"),
        )
        .await;
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(CLIENTS));
    let mut handles = Vec::with_capacity(CLIENTS);
    for cid in 0..CLIENTS {
        let mut conn = connect_root(&node).await;
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let pk = (cid + 1) as i64;
            b.wait().await;
            for step in 1..=5 {
                conn.query_drop("BEGIN").await.expect("begin");
                let cur: i64 = conn
                    .query_first(format!("SELECT bal FROM acct_disjoint WHERE id = {pk}"))
                    .await
                    .expect("select")
                    .expect("row");
                conn.query_drop(format!(
                    "UPDATE acct_disjoint SET bal = {} WHERE id = {pk}",
                    cur + 10
                ))
                .await
                .expect("update");
                conn.query_drop("COMMIT")
                    .await
                    .expect("disjoint commit must not conflict");
                let after: i64 = conn
                    .query_first(format!("SELECT bal FROM acct_disjoint WHERE id = {pk}"))
                    .await
                    .expect("post-commit select")
                    .expect("row");
                assert_eq!(after, 100 + step * 10);
            }
        }));
    }

    for h in handles {
        h.await.expect("worker panicked");
    }
    assert_eq!(
        one(&mut admin, "SELECT SUM(bal) FROM acct_disjoint").await,
        s(&(CLIENTS * 150).to_string())
    );
}

#[tokio::test]
async fn hot_pk_12_concurrent_txns_enforce_fcw_and_zero_lost_updates() {
    let (node, mut admin) = world("02-1-hot-fcw").await;
    ddl(
        &mut admin,
        "CREATE TABLE counter_hot (id BIGINT PRIMARY KEY, cnt BIGINT NOT NULL)",
    )
    .await;
    run(&mut admin, "INSERT INTO counter_hot VALUES (1, 0)").await;

    const RACERS: usize = 12;
    let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut handles = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        let mut conn = connect_root(&node).await;
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            conn.query_drop("BEGIN").await.expect("begin");
            let cur: i64 = conn
                .query_first("SELECT cnt FROM counter_hot WHERE id = 1")
                .await
                .expect("select")
                .expect("row");
            conn.query_drop(format!(
                "UPDATE counter_hot SET cnt = {} WHERE id = 1",
                cur + 1
            ))
            .await
            .expect("stage update");
            match conn.query_drop("COMMIT").await {
                Ok(()) => true,
                Err(mysql_async::Error::Server(se)) if se.code == ER_LOCK_DEADLOCK => {
                    let _ = conn.query_drop("ROLLBACK").await;
                    false
                }
                Err(other) => panic!("unexpected commit error: {other:?}"),
            }
        }));
    }

    let mut committed = 0usize;
    let mut conflicts = 0usize;
    for h in handles {
        if h.await.expect("racer task") {
            committed += 1;
        } else {
            conflicts += 1;
        }
    }
    assert!(
        committed >= 1,
        "at least one hot-PK transaction must commit"
    );
    assert_eq!(committed + conflicts, RACERS);
    assert_eq!(
        one(&mut admin, "SELECT cnt FROM counter_hot WHERE id = 1").await,
        s(&committed.to_string()),
        "counter must equal committed txns (zero lost updates)"
    );
}

#[tokio::test]
async fn concurrent_unique_update_race_enforces_single_winner() {
    let (node, mut admin) = world("02-1-uq-upd").await;
    ddl(
        &mut admin,
        "CREATE TABLE uq_upd (id BIGINT PRIMARY KEY, code VARCHAR(32) UNIQUE)",
    )
    .await;
    const RACERS: usize = 10;
    for i in 1..=RACERS {
        run(
            &mut admin,
            &format!("INSERT INTO uq_upd VALUES ({i}, 'init-{i}')"),
        )
        .await;
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut handles = Vec::with_capacity(RACERS);
    for i in 1..=RACERS {
        let mut conn = connect_root(&node).await;
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            conn.query_drop(format!(
                "UPDATE uq_upd SET code = 'claimed-target' WHERE id = {i}"
            ))
            .await
        }));
    }

    let mut wins = 0usize;
    let mut dups = 0usize;
    for h in handles {
        match h.await.expect("racer task") {
            Ok(()) => wins += 1,
            Err(mysql_async::Error::Server(se)) if se.code == ER_DUP_ENTRY => dups += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!(wins, 1, "exactly one racer may claim unique value");
    assert_eq!(dups, RACERS - 1, "all other racers must receive 1062");
    assert_eq!(
        one(
            &mut admin,
            "SELECT COUNT(*) FROM uq_upd WHERE code = 'claimed-target'"
        )
        .await,
        s("1")
    );
}
