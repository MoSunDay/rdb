//! End-to-end conformance tests for `rdb::embedded`, Unix Domain Socket (`0600`),
//! online `hot_backup_to`, true multi-process `open_reader` / `open_writer`,
//! 16-connection concurrent parallel MVCC writes, and `rdb-sql-client` 3-mode
//! parity (`Embedded` vs `UnixSocket` vs `Cluster` Hrana HTTP).

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rdb_sql_client::{
    params, params_from_iter, RdbDatabase, RdbEndpoint, RdbError, ReadPreference,
    TransactionBehavior,
};

use crate::common;

async fn wait_unix_socket(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if path.exists() && tokio::net::UnixStream::connect(path).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("unix socket {} did not become ready", path.display());
}

async fn wait_leader_ddl(db: &RdbDatabase, sql: &str) {
    let conn = db.connect().expect("connect");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match conn.execute_batch(sql).await {
            Ok(()) => return,
            Err(e) if Instant::now() < deadline && e.to_string().contains("leader") => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => panic!("ddl failed: {e}"),
        }
    }
}

/// Exact same SQL workload executed across Embedded, UnixSocket, and Cluster
/// modes; asserts 100% identical semantics, values, error types, and txn behavior.
async fn run_three_mode_parity_workload(db: &RdbDatabase, tbl: &str) {
    wait_leader_ddl(
        db,
        &format!(
            "CREATE TABLE {tbl} (id BIGINT AUTO_INCREMENT PRIMARY KEY, slug TEXT NOT NULL, score DOUBLE, raw BLOB, UNIQUE KEY uq_{tbl}_slug (slug));"
        ),
    )
    .await;
    let conn = db.connect().expect("connect");

    let n = conn
        .execute(
            &format!("INSERT INTO {tbl} (id, slug, score, raw) VALUES (?, ?, ?, ?)"),
            params![1i64, "alpha", 9.5f64, vec![0x00u8, 0x7f, 0xff]],
        )
        .await
        .expect("insert 1");
    assert_eq!(n, 1);
    assert_eq!(conn.changes(), 1);

    // `params_from_iter` positional binding.
    let p_iter = params_from_iter(["beta", "gamma"]);
    let n2 = conn
        .execute(
            &format!("INSERT INTO {tbl} (id, slug) VALUES (2, ?1), (3, ?2)"),
            p_iter,
        )
        .await
        .expect("insert 2");
    assert_eq!(n2, 2);

    // `ON CONFLICT ... DO UPDATE ... RETURNING` round-trip.
    let ret = conn
        .query_row(
            &format!(
                "INSERT INTO {tbl} (id, slug, score) VALUES (?, ?, ?) ON CONFLICT (id) DO UPDATE SET score = EXCLUDED.score RETURNING id, slug, score"
            ),
            params![1i64, "alpha", 12.25f64],
        )
        .await
        .expect("upsert returning");
    assert_eq!(ret.get::<i64>(0).unwrap(), 1);
    assert_eq!(ret.get::<String>(1).unwrap(), "alpha");
    assert!((ret.get::<f64>(2).unwrap() - 12.25).abs() < 1e-6);

    // BLOB + typed extraction check.
    let fetched = conn
        .query_row(
            &format!("SELECT slug, score, raw FROM {tbl} WHERE id = ?"),
            params![1i64],
        )
        .await
        .expect("select 1");
    assert_eq!(fetched.get::<String>(0).unwrap(), "alpha");
    assert!((fetched.get::<f64>(1).unwrap() - 12.25).abs() < 1e-6);
    assert_eq!(fetched.get::<Vec<u8>>(2).unwrap(), vec![0x00, 0x7f, 0xff]);

    // `QueryReturnedNoRows` + `Constraint` taxonomy parity.
    assert_eq!(
        conn.query_row(
            &format!("SELECT id FROM {tbl} WHERE id = ?"),
            params![9999i64]
        )
        .await
        .unwrap_err(),
        RdbError::QueryReturnedNoRows
    );
    let dup_err = conn
        .execute(
            &format!("INSERT INTO {tbl} (id, slug) VALUES (99, 'alpha')"),
            (),
        )
        .await
        .unwrap_err();
    assert!(matches!(dup_err, RdbError::Constraint(_)), "got {dup_err}");

    // Explicit MVCC transaction commit + rollback parity.
    let tx_ok = conn
        .transaction_with_behavior(TransactionBehavior::Concurrent)
        .await
        .expect("begin commit tx");
    tx_ok
        .execute(
            &format!("INSERT INTO {tbl} (id, slug) VALUES (10, 'committed')"),
            (),
        )
        .await
        .expect("tx insert 10");
    tx_ok.commit().await.expect("commit");

    let tx_rb = conn.transaction().await.expect("begin rollback tx");
    tx_rb
        .execute(
            &format!("INSERT INTO {tbl} (id, slug) VALUES (11, 'rolled-back')"),
            (),
        )
        .await
        .expect("tx insert 11");
    tx_rb.rollback().await.expect("rollback");

    let cnt_10 = conn
        .query_row(&format!("SELECT count(*) FROM {tbl} WHERE id = 10"), ())
        .await
        .unwrap()
        .get::<i64>(0)
        .unwrap();
    let cnt_11 = conn
        .query_row(&format!("SELECT count(*) FROM {tbl} WHERE id = 11"), ())
        .await
        .unwrap()
        .get::<i64>(0)
        .unwrap();
    assert_eq!((cnt_10, cnt_11), (1, 0));
}

#[tokio::test]
async fn multiprocess_reader_child() {
    let Ok(path) = std::env::var("RDB_E2E_MP_READER_DIR") else {
        return;
    };
    let reader = RdbDatabase::open_local_readonly(&path).expect("child open_local_readonly");
    let conn = reader.connect().expect("child connect");
    let count = conn
        .query_row("SELECT count(*) FROM mp_items", ())
        .await
        .expect("child count")
        .get::<i64>(0)
        .unwrap();
    assert_eq!(count, 17, "child reader must see all 17 committed rows");
    let err = conn
        .execute("INSERT INTO mp_items (id, tag) VALUES (999, 'deny')", ())
        .await
        .unwrap_err();
    assert!(
        matches!(err, RdbError::ReadOnly(_)),
        "expected ReadOnly, got {err}"
    );
}

#[tokio::test]
async fn embedded_concurrent_multiprocess_uds_backup_and_three_mode_parity() {
    let root = std::env::temp_dir().join(format!("rdb-emb-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    // 1. 16 concurrent connections running parallel MVCC transactions on ONE EmbeddedDb.
    let writer_dir = root.join("writer_db");
    let backup_dir = root.join("backup_db");
    let writer_db = RdbDatabase::open_local(&writer_dir).expect("open writer");
    let wconn = writer_db.connect().expect("wconn");
    wconn
        .execute_batch("CREATE TABLE mp_items (id BIGINT PRIMARY KEY, tag TEXT NOT NULL);")
        .await
        .expect("ddl");
    wconn
        .execute("INSERT INTO mp_items VALUES (0, 'seed')", ())
        .await
        .expect("seed");

    let mut tasks = Vec::new();
    for worker in 1..=16i64 {
        let db_c = writer_db.clone();
        tasks.push(tokio::spawn(async move {
            let c = db_c.connect().expect("conn");
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Concurrent)
                .await
                .expect("begin");
            tx.execute(
                "INSERT INTO mp_items (id, tag) VALUES (?, ?)",
                params![worker, format!("worker-{worker}")],
            )
            .await
            .expect("insert");
            tx.commit().await.expect("commit");
        }));
    }
    for t in tasks {
        t.await.expect("join worker");
    }

    // 2. True multi-process open_reader while primary writer holds the live RocksDB lock!
    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "embedded_e2e::multiprocess_reader_child",
            "--nocapture",
        ])
        .env("RDB_E2E_MP_READER_DIR", &writer_dir)
        .output()
        .expect("spawn child reader process");
    assert!(
        out.status.success(),
        "multi-process reader failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Online hot_backup_to recovery.
    let bk_info = writer_db.hot_backup_to(&backup_dir).expect("hot_backup_to");
    assert!(bk_info.file_count >= 1 && bk_info.total_bytes > 0);
    let restored = RdbDatabase::open_local(&backup_dir).expect("open backup");
    let restored_cnt = restored
        .connect()
        .unwrap()
        .query_row("SELECT count(*) FROM mp_items", ())
        .await
        .unwrap()
        .get::<i64>(0)
        .unwrap();
    assert_eq!(restored_cnt, 17);
    drop(restored);
    drop(writer_db);

    // 4. Spawn real rdb node with Hrana TCP + Unix Socket (mode 0600) and run 3-mode parity!
    let hrana_addr = common::free_addr();
    let sock_path = root.join("rdb.sock");
    let extra = format!(
        "keyspace_layout: ordered_native\nhrana_bind: {hrana_addr}\nunix_socket_path: {}\nunix_socket_protocol: hrana\n",
        sock_path.display()
    );
    let mut node = common::spawn_node_yaml(&root, 0, true, None, &extra);
    common::wait_resp_ready(&mut node, 25).await;
    wait_unix_socket(&sock_path).await;

    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "UDS permissions must be strictly 0600");

    // Auth negative check over UDS.
    let bad_uds = RdbDatabase::open(RdbEndpoint::UnixSocket {
        path: sock_path.clone(),
        token: "wrong-token".into(),
    })
    .unwrap();
    let auth_err = bad_uds
        .connect()
        .unwrap()
        .query_row("SELECT 1", ())
        .await
        .unwrap_err();
    assert!(
        matches!(auth_err, RdbError::Auth(_)),
        "expected Auth error, got {auth_err}"
    );

    let db_emb = RdbDatabase::open(RdbEndpoint::Embedded {
        path: root.join("parity_emb"),
        read_only: false,
    })
    .unwrap();
    let db_uds = RdbDatabase::open(RdbEndpoint::UnixSocket {
        path: sock_path.clone(),
        token: common::TOKEN.to_string(),
    })
    .unwrap();
    let db_cluster = RdbDatabase::open(RdbEndpoint::Cluster {
        urls: vec![format!("http://{hrana_addr}")],
        token: common::TOKEN.to_string(),
        read_preference: ReadPreference::Primary,
    })
    .unwrap();

    run_three_mode_parity_workload(&db_emb, "p_emb").await;
    run_three_mode_parity_workload(&db_uds, "p_uds").await;
    run_three_mode_parity_workload(&db_cluster, "p_cls").await;

    node.kill_now();
    let _ = std::fs::remove_dir_all(&root);
}
