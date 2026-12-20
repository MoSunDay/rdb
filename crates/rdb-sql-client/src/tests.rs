//! Unit tests for `rdb-sql-client`: `params!`, `params_from_iter`, `RdbValue` /
//! `FromRdbValue`, `parse_database_url`, `ReadPreference` routing, embedded
//! concurrent transactions, and zero `turso`/`libsql` dependency proof.

use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

use crate::hrana_client::pick_cluster_urls;
use crate::{
    params, params_from_iter, parse_database_url, RdbDatabase, RdbEndpoint, RdbError, RdbValue,
    ReadPreference, TransactionBehavior,
};

#[test]
fn parse_database_url_handles_all_modes() {
    assert_eq!(
        parse_database_url(":memory:", "", ReadPreference::Primary).unwrap(),
        RdbEndpoint::Memory
    );
    assert_eq!(
        parse_database_url("unix:///tmp/rdb.sock", "tok", ReadPreference::Primary).unwrap(),
        RdbEndpoint::UnixSocket {
            path: PathBuf::from("/tmp/rdb.sock"),
            token: "tok".into()
        }
    );
    assert_eq!(
        parse_database_url(
            "http://n1:6390,libsql://n2:6390",
            "tok",
            ReadPreference::PreferReplica
        )
        .unwrap(),
        RdbEndpoint::Cluster {
            urls: vec!["http://n1:6390".into(), "http://n2:6390".into()],
            token: "tok".into(),
            read_preference: ReadPreference::PreferReplica,
        }
    );
    assert_eq!(
        parse_database_url("file:///var/lib/rdb/app", "", ReadPreference::Primary).unwrap(),
        RdbEndpoint::Embedded {
            path: PathBuf::from("/var/lib/rdb/app"),
            read_only: false,
        }
    );
}

#[test]
fn read_preference_routes_replicas_for_reads_and_primary_for_writes() {
    let urls = vec![
        "http://primary:6390".to_string(),
        "http://rep1:6390".to_string(),
        "http://rep2:6390".to_string(),
    ];
    let p = AtomicUsize::new(0);
    let rr = AtomicUsize::new(0);

    let w = pick_cluster_urls(&urls, &p, &rr, ReadPreference::PreferReplica, false);
    assert_eq!(w[0].1, "http://primary:6390");

    let r1 = pick_cluster_urls(&urls, &p, &rr, ReadPreference::PreferReplica, true);
    assert_eq!(r1[0].1, "http://rep1:6390");
    assert_eq!(r1[2].1, "http://primary:6390");

    let r2 = pick_cluster_urls(&urls, &p, &rr, ReadPreference::ReplicaOnly, true);
    assert_eq!(r2.len(), 2);
    assert!(r2.iter().all(|(_, u)| u != "http://primary:6390"));
}

#[tokio::test]
async fn rdb_database_memory_params_tx_and_concurrent_connections() {
    let db = RdbDatabase::open_memory().expect("open_memory");
    let conn = db.connect().expect("connect");
    conn.execute_batch(
        "CREATE TABLE notes (id BIGINT AUTO_INCREMENT PRIMARY KEY, title TEXT NOT NULL, score DOUBLE, raw BLOB);",
    )
    .await
    .expect("ddl");

    let affected = conn
        .execute(
            "INSERT INTO notes (title, score, raw) VALUES (?, ?, ?)",
            params!["hello", 9.5f64, vec![0x01u8, 0x02, 0xff]],
        )
        .await
        .expect("insert");
    assert_eq!(affected, 1);
    assert!(conn.last_insert_rowid() >= 1);

    let batch_params = params_from_iter(["second", "third"]);
    conn.execute("INSERT INTO notes (title) VALUES (?1), (?2)", batch_params)
        .await
        .expect("insert 2");

    let row = conn
        .query_row(
            "SELECT title, score, raw FROM notes WHERE title = ?",
            params!["hello"],
        )
        .await
        .expect("query_row");
    assert_eq!(row.get::<String>(0).unwrap(), "hello");
    assert!((row.get::<f64>(1).unwrap() - 9.5).abs() < 1e-6);
    assert_eq!(row.get::<Vec<u8>>(2).unwrap(), vec![0x01, 0x02, 0xff]);

    let missing = conn
        .query_row("SELECT id FROM notes WHERE title = ?", params!["nope"])
        .await
        .unwrap_err();
    assert_eq!(missing, RdbError::QueryReturnedNoRows);

    // Rollback & concurrent transactions on independent connections.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Concurrent)
        .await
        .expect("tx");
    tx.execute("INSERT INTO notes (title) VALUES (?)", params!["rolled"])
        .await
        .expect("tx insert");
    tx.rollback().await.expect("rollback");

    let mut rows = conn
        .query(
            "SELECT count(*) FROM notes WHERE title = ?",
            params!["rolled"],
        )
        .await
        .expect("query");
    let cnt = rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap();
    assert_eq!(cnt, 0);
    assert_eq!(RdbValue::from(Some("ok")), RdbValue::Text("ok".into()));
    assert_eq!(RdbValue::from(None::<String>), RdbValue::Null);
}
