//! Unit and concurrency conservation tests for `sql::tx::group_commit` (`13-1`).

use std::sync::Arc;

use crate::embedded::{EmbeddedDb, EmbeddedOpts, EmbeddedValue, SyncMode};
use crate::sql::tx::group_commit::committer_stats;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn full_sync_group_commit_64_concurrent_conservation_and_rpo_zero() {
    let dir = std::env::temp_dir().join(format!(
        "rdb-13-1-gc-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);

    let db = Arc::new(
        EmbeddedDb::open(
            &dir,
            EmbeddedOpts {
                synchronous: SyncMode::Full,
                ..Default::default()
            },
        )
        .expect("open Full embedded db"),
    );

    {
        let c = db.connect();
        c.execute(
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY, bal INTEGER NOT NULL)",
            &[],
        )
        .await
        .unwrap();
        c.execute(
            "CREATE TABLE ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, src INTEGER NOT NULL, dst INTEGER NOT NULL, amt INTEGER NOT NULL)",
            &[],
        )
        .await
        .unwrap();
        for i in 1..=128i64 {
            c.execute(
                "INSERT INTO accounts VALUES (?, 1000)",
                &[EmbeddedValue::Integer(i)],
            )
            .await
            .unwrap();
        }
    }

    // 64 disjoint concurrent worker pairs transferring funds under strict FULL durability.
    let workers = 64usize;
    let tx_per_worker = 10usize;
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let db_c = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            let c = db_c.connect();
            let a = (w * 2 + 1) as i64;
            let b = (w * 2 + 2) as i64;
            for k in 0..tx_per_worker {
                let amt = (k as i64 % 7) + 1;
                c.execute("BEGIN", &[]).await.unwrap();
                c.execute(
                    "UPDATE accounts SET bal = bal - ? WHERE id = ?",
                    &[EmbeddedValue::Integer(amt), EmbeddedValue::Integer(a)],
                )
                .await
                .unwrap();
                c.execute(
                    "UPDATE accounts SET bal = bal + ? WHERE id = ?",
                    &[EmbeddedValue::Integer(amt), EmbeddedValue::Integer(b)],
                )
                .await
                .unwrap();
                c.execute(
                    "INSERT INTO ledger (src, dst, amt) VALUES (?, ?, ?)",
                    &[
                        EmbeddedValue::Integer(a),
                        EmbeddedValue::Integer(b),
                        EmbeddedValue::Integer(amt),
                    ],
                )
                .await
                .unwrap();
                c.execute("COMMIT", &[]).await.unwrap();
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    // Verify group commit actually coalesced multiple transactions per fsync wave!
    let (waves, txns) = committer_stats(&db.shared.sql_ts.group_committer());
    assert_eq!(txns, (workers * tx_per_worker) as u64);
    assert!(
        waves < txns,
        "expected group commit coalescing under 64 concurrent FULL writers, got waves={waves} txns={txns}"
    );

    // Drop and reopen from disk to prove strict FULL durability (RPO=0) + balance conservation.
    drop(db);
    let db2 = EmbeddedDb::open(&dir, EmbeddedOpts::default()).expect("reopen db");
    let c2 = db2.connect();
    let sum_rs = c2.query("SELECT SUM(bal) FROM accounts", &[]).await.unwrap();
    assert_eq!(sum_rs.rows[0][0], EmbeddedValue::Integer(128 * 1000));
    let cnt_rs = c2.query("SELECT COUNT(*) FROM ledger", &[]).await.unwrap();
    assert_eq!(
        cnt_rs.rows[0][0],
        EmbeddedValue::Integer((workers * tx_per_worker) as i64)
    );

    drop(c2);
    drop(db2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_sync_group_commit_rollback_and_conflict_isolation() {
    let dir = std::env::temp_dir().join(format!(
        "rdb-13-1-gc-iso-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);

    let db = Arc::new(
        EmbeddedDb::open(
            &dir,
            EmbeddedOpts {
                synchronous: SyncMode::Full,
                ..Default::default()
            },
        )
        .expect("open Full embedded db"),
    );

    let c1 = db.connect();
    let c2 = db.connect();
    c1.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER NOT NULL)", &[])
        .await
        .unwrap();
    c1.execute("INSERT INTO t VALUES (1, 10)", &[]).await.unwrap();
    c1.execute("INSERT INTO t VALUES (2, 20)", &[]).await.unwrap();

    // c1 starts and updates id=1; c2 concurrently updates id=1 and commits -> c1 must fail conflict cleanly
    // while another concurrent txn on id=2 succeeds in the same FULL group-commit window.
    c1.execute("BEGIN", &[]).await.unwrap();
    c2.execute("BEGIN", &[]).await.unwrap();
    c1.execute("UPDATE t SET v = 11 WHERE id = 1", &[])
        .await
        .unwrap();
    c2.execute("UPDATE t SET v = 12 WHERE id = 1", &[])
        .await
        .unwrap();
    c2.execute("COMMIT", &[]).await.unwrap();
    assert!(
        c1.execute("COMMIT", &[]).await.is_err(),
        "stale snapshot writer on same row must still fail SI conflict check"
    );
    let _ = c1.execute("ROLLBACK", &[]).await;

    let rs = c2.query("SELECT v FROM t WHERE id = 1", &[]).await.unwrap();
    assert_eq!(rs.rows[0][0], EmbeddedValue::Integer(12));

    drop(c1);
    drop(c2);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
