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

#[tokio::test]
async fn t13_t16_keepalive_pool_pipeline_and_typed_codec_over_tcp() {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::endpoint::{RdbEndpoint, ReadPreference};
    use crate::hrana_pool::pool_stats;
    use crate::{params, RdbDatabase, RdbValue};

    // 1. Live Hrana TCP listener over embedded Shared
    let dir = std::env::temp_dir().join(format!(
        "rdb-client-t13-t16-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut conf = rdb::conf::Config {
        bind: "127.0.0.1:0".into(),
        store_path: dir.to_string_lossy().into_owned(),
        raft_token: "t13-tok".into(),
        hrana_token: "t13-tok".into(),
        ..Default::default()
    };
    conf.keyspace_layout = rdb::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let store = Arc::new(rdb::store::open(&conf.store_path).expect("open store"));
    let shared = Arc::new(rdb::state::Shared {
        mode: rdb::state::Mode::Normal,
        store,
        topology: Arc::new(std::sync::RwLock::new(rdb::topology::empty())),
        raft: Arc::new(std::sync::RwLock::new(rdb::state::stub_raft(&conf))),
        monitor: Arc::new(rdb::monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf,
    });

    let listener = rdb::sql::hrana::http::bind("127.0.0.1:0").expect("bind hrana");
    let addr = listener.local_addr().expect("local addr");
    let srv = tokio::spawn(rdb::sql::hrana::http::serve(listener, Arc::clone(&shared)));

    let db = RdbDatabase::open(RdbEndpoint::Cluster {
        urls: vec![format!("http://{addr}")],
        token: "t13-tok".into(),
        read_preference: ReadPreference::Primary,
    })
    .expect("open cluster db");
    let conn = db.connect().expect("connect");

    conn.execute(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT, score DOUBLE, raw BLOB)",
        params![],
    )
    .await
    .expect("create table");

    // T14 + T16: Single-RTT execute_pipeline with all 5 typed RdbValue variants
    let pipe_res = conn
        .execute_pipeline(&[
            ("BEGIN", vec![]),
            (
                "INSERT INTO items (id, name, score, raw) VALUES (?, ?, ?, ?)",
                vec![
                    RdbValue::Integer(i64::MAX - 7),
                    RdbValue::Text("alpha".into()),
                    RdbValue::Real(3.25),
                    RdbValue::Blob(vec![0xDE, 0xAD, 0xBE, 0xEF]),
                ],
            ),
            (
                "INSERT INTO items (id, name, score, raw) VALUES (?, ?, ?, ?)",
                vec![
                    RdbValue::Integer(i64::MIN + 7),
                    RdbValue::Null,
                    RdbValue::Real(-1.5),
                    RdbValue::Blob(vec![]),
                ],
            ),
            ("COMMIT", vec![]),
            ("SELECT id, name, score, raw FROM items ORDER BY id", vec![]),
        ])
        .await
        .expect("execute_pipeline");
    assert_eq!(pipe_res.len(), 5);
    let mut rows = pipe_res.into_iter().nth(4).unwrap().rows;
    let r0 = rows.next_row().expect("row0");
    assert_eq!(r0.get_value(0).ok(), Some(&RdbValue::Integer(i64::MIN + 7)));
    assert_eq!(r0.get_value(1).ok(), Some(&RdbValue::Null));
    let r1 = rows.next_row().expect("row1");
    assert_eq!(r1.get_value(0).ok(), Some(&RdbValue::Integer(i64::MAX - 7)));
    assert_eq!(r1.get_value(1).ok(), Some(&RdbValue::Text("alpha".into())));
    assert_eq!(
        r1.get_value(3).ok(),
        Some(&RdbValue::Blob(vec![0xDE, 0xAD, 0xBE, 0xEF]))
    );

    // T13: 30 sequential queries reuse the pooled Keep-Alive TCP socket
    let (reused0, dialed0) = pool_stats();
    for _ in 0..30 {
        let r = conn
            .query_row("SELECT COUNT(*) FROM items", params![])
            .await
            .expect("count");
        assert_eq!(r.get_value(0).ok(), Some(&RdbValue::Integer(2)));
    }
    let (reused1, dialed1) = pool_stats();
    assert!(
        reused1 - reused0 >= 28,
        "expected >= 28 keep-alive pool hits, got {}",
        reused1 - reused0
    );
    assert!(
        dialed1 - dialed0 <= 2,
        "expected <= 2 fresh dials, got {}",
        dialed1 - dialed0
    );

    // T15: 8 concurrent transactions holding live DashMap batons simultaneously
    let mut tasks = Vec::new();
    for w in 0..8i64 {
        let db_c = db.clone();
        tasks.push(tokio::spawn(async move {
            let c = db_c.connect().unwrap();
            let tx = c.transaction().await.unwrap();
            tx.execute_pipeline(&[(
                "INSERT INTO items (id, name, score, raw) VALUES (?, ?, ?, ?)",
                vec![
                    RdbValue::Integer(100 + w),
                    RdbValue::Text(format!("w{w}")),
                    RdbValue::Real(w as f64),
                    RdbValue::Blob(vec![w as u8]),
                ],
            )])
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let total = conn
        .query_row("SELECT COUNT(*) FROM items", params![])
        .await
        .unwrap();
    assert_eq!(total.get_value(0).ok(), Some(&RdbValue::Integer(10)));

    // T13 stale-socket recovery: mock server accepts conn 1, replies once with
    // keep-alive then drops socket; client transparently redials on next request.
    let flakey = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let flakey_addr = flakey.local_addr().unwrap();
    let mock = tokio::spawn(async move {
        let body = r#"{"baton":null,"base_url":null,"results":[{"type":"ok","response":{"type":"execute","result":{"cols":[{"name":"v","decltype":"INTEGER"}],"rows":[[{"type":"integer","value":"42"}]],"affected_row_count":0,"last_insert_rowid":null,"replication_index":null,"rows_read":1,"rows_written":0,"query_duration_ms":0.1}}},{"type":"ok","response":{"type":"close"}}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        for _ in 0..2 {
            if let Ok((mut s, _)) = flakey.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.flush().await;
                // Immediately drop socket so pooled idle handle becomes stale!
            }
        }
    });
    let fdb = RdbDatabase::open(RdbEndpoint::Cluster {
        urls: vec![format!("http://{flakey_addr}")],
        token: "".into(),
        read_preference: ReadPreference::Primary,
    })
    .unwrap();
    let fc = fdb.connect().unwrap();
    let a = fc.query_row("SELECT 42", params![]).await.unwrap();
    assert_eq!(a.get_value(0).ok(), Some(&RdbValue::Integer(42)));
    // Wait briefly so peer FIN reaches client socket before next checkout
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let b = fc.query_row("SELECT 42", params![]).await.unwrap();
    assert_eq!(b.get_value(0).ok(), Some(&RdbValue::Integer(42)));

    mock.abort();
    srv.abort();
    drop(db);
    drop(shared);
    let _ = std::fs::remove_dir_all(&dir);
}
