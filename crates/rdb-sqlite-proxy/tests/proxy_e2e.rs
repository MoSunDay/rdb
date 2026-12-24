//! End-to-end tests for `rdb-sqlite-proxy` (`11-4`):
//! multi-`.db` file isolation, transactions/rollback, concurrency, Drop baton
//! cleanup, `ATTACH DATABASE`, `VACUUM INTO`, `RdbDatabase::open_sqlite_proxy`,
//! and zero-token-in-file security hygiene against a live ORkv Hrana server.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use rdb::sql::hrana;
use rdb::state::{self, Mode, Shared};
use rdb::store;
use rdb_sql_client::{RdbDatabase, RdbValue};
use rdb_sqlite_proxy::{SqliteFileProxy, PROXY_MAGIC};

async fn boot_hrana_orkv_server(
    dir: &std::path::Path,
    token: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    let st = Arc::new(store::open(dir.to_str().unwrap()).expect("open orkv store"));
    let conf = rdb::conf::Config {
        bind: "127.0.0.1:0".to_string(),
        store_path: dir.to_string_lossy().into_owned(),
        raft_token: token.to_string(),
        hrana_token: token.to_string(),
        ..Default::default()
    };
    let mut raft = state::stub_raft(&conf);
    raft.is_leader = true;
    raft.local_sink = Some(Arc::clone(&st));
    let shared = Arc::new(Shared {
        mode: Mode::Normal,
        store: Arc::clone(&st),
        topology: Arc::new(RwLock::new(rdb::topology::empty())),
        raft: Arc::new(RwLock::new(raft)),
        monitor: Arc::new(rdb::monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
        conf,
    });
    state::hydrate_local_catalog(&shared);
    let listener = hrana::bind("127.0.0.1:0").expect("bind hrana");
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        hrana::serve(listener, shared).await;
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_file_isolation_tx_concurrency_drop_and_vacuum_into_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let token = "proxy-test-secret-token-11-4";
    std::env::set_var("RDB_AUTH_TOKEN", token);
    let (url, srv) = boot_hrana_orkv_server(&tmp.path().join("orkv_srv"), token).await;

    let path_a = tmp.path().join("app_a.db");
    let path_b = tmp.path().join("app_b.db");

    // 1. Multi-.db file isolation: both app_a.db & app_b.db create `users` with same PKs.
    let db_a = SqliteFileProxy::open_with_server(path_a.to_str().unwrap(), Some(&url), false, true)
        .expect("open app_a.db");
    let db_b = SqliteFileProxy::open_with_server(path_b.to_str().unwrap(), Some(&url), false, true)
        .expect("open app_b.db");
    assert_ne!(db_a.database_id(), db_b.database_id());

    // Security check: local proxy descriptor must contain magic and ZERO token bytes.
    let raw_a = std::fs::read_to_string(&path_a).unwrap();
    assert!(raw_a.starts_with(PROXY_MAGIC));
    assert!(
        !raw_a.contains(token),
        "descriptor must NEVER store auth token"
    );

    db_a.execute_async(
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, score INT)",
        &[],
    )
    .await
    .unwrap();
    db_b.execute_async(
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, score INT)",
        &[],
    )
    .await
    .unwrap();

    db_a.execute_async(
        "INSERT INTO users (name, score) VALUES (?, ?)",
        &[RdbValue::Text("alice_a".into()), RdbValue::Integer(100)],
    )
    .await
    .unwrap();
    assert_eq!(db_a.last_insert_rowid(), 1);
    assert_eq!(db_a.changes(), 1);

    db_b.execute_async(
        "INSERT INTO users (name, score) VALUES (?, ?)",
        &[RdbValue::Text("bob_b".into()), RdbValue::Integer(999)],
    )
    .await
    .unwrap();

    let rows_a = db_a
        .execute_async("SELECT name, score FROM users", &[])
        .await
        .unwrap();
    let rows_b = db_b
        .execute_async("SELECT name, score FROM users", &[])
        .await
        .unwrap();
    assert_eq!(
        rows_a.rows,
        vec![vec![
            RdbValue::Text("alice_a".into()),
            RdbValue::Integer(100)
        ]]
    );
    assert_eq!(
        rows_b.rows,
        vec![vec![RdbValue::Text("bob_b".into()), RdbValue::Integer(999)]]
    );

    // 2. Transaction COMMIT + ROLLBACK + Drop cleanup of uncommitted baton.
    db_a.execute_async("BEGIN", &[]).await.unwrap();
    db_a.execute_async(
        "INSERT INTO users (name, score) VALUES (?, ?)",
        &[RdbValue::Text("rolled_back".into()), RdbValue::Integer(0)],
    )
    .await
    .unwrap();
    db_a.execute_async("ROLLBACK", &[]).await.unwrap();
    let after_rb = db_a
        .execute_async("SELECT COUNT(*) FROM users", &[])
        .await
        .unwrap();
    assert_eq!(after_rb.rows[0][0], RdbValue::Integer(1));

    {
        let temp_conn =
            SqliteFileProxy::open_with_server(path_a.to_str().unwrap(), Some(&url), false, false)
                .unwrap();
        temp_conn.execute_async("BEGIN", &[]).await.unwrap();
        temp_conn
            .execute_async(
                "INSERT INTO users (name, score) VALUES ('abandoned', 7)",
                &[],
            )
            .await
            .unwrap();
        // Drop without COMMIT: server baton must close and roll back uncommitted write.
    }
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let after_drop = db_a
        .execute_async("SELECT COUNT(*) FROM users", &[])
        .await
        .unwrap();
    assert_eq!(after_drop.rows[0][0], RdbValue::Integer(1));

    // 3. Concurrent writes across 4 handles to app_a.db.
    let mut tasks = Vec::new();
    for worker in 0..4i64 {
        let p = path_a.to_string_lossy().into_owned();
        let u = url.clone();
        tasks.push(tokio::spawn(async move {
            let c = SqliteFileProxy::open_with_server(&p, Some(&u), false, false).unwrap();
            for j in 0..5i64 {
                c.execute_async(
                    "INSERT INTO users (name, score) VALUES (?, ?)",
                    &[
                        RdbValue::Text(format!("w{worker}_{j}")),
                        RdbValue::Integer(worker * 10 + j),
                    ],
                )
                .await
                .unwrap();
            }
            c.close_async().await;
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let after_conc = db_a
        .execute_async("SELECT COUNT(*) FROM users", &[])
        .await
        .unwrap();
    assert_eq!(after_conc.rows[0][0], RdbValue::Integer(21));

    // 4. VACUUM INTO another local proxy file & verify full row fidelity.
    let backup_path = tmp.path().join("app_a_backup.db");
    let copied = db_a.vacuum_into_proxy_async(&backup_path).await.unwrap();
    assert_eq!(copied, 21);
    let db_bak =
        SqliteFileProxy::open_with_server(backup_path.to_str().unwrap(), Some(&url), true, false)
            .unwrap();
    let bak_cnt = db_bak
        .execute_async("SELECT COUNT(*) FROM users", &[])
        .await
        .unwrap();
    assert_eq!(bak_cnt.rows[0][0], RdbValue::Integer(21));
    // Readonly handle must reject writes.
    assert!(db_bak
        .execute_async("INSERT INTO users (name, score) VALUES ('ro', 1)", &[])
        .await
        .is_err());

    // 5. ATTACH DATABASE cross-file query & RdbDatabase::open_sqlite_proxy.
    db_a.execute_async(
        &format!("ATTACH DATABASE '{}' AS other", db_b.database_id()),
        &[],
    )
    .await
    .unwrap();
    let joined = db_a
        .execute_async("SELECT name FROM other.users", &[])
        .await
        .unwrap();
    assert_eq!(joined.rows, vec![vec![RdbValue::Text("bob_b".into())]]);

    let client_db = RdbDatabase::open_sqlite_proxy(&path_a).expect("open_sqlite_proxy");
    let client_conn = client_db.connect().unwrap();
    let mut rows = client_conn
        .query("SELECT COUNT(*) FROM users", ())
        .await
        .unwrap();
    let first = rows.next().await.unwrap().unwrap();
    assert_eq!(first.get::<i64>(0).unwrap(), 21);

    db_bak.close_async().await;
    db_a.close_async().await;
    db_b.drop_database_async().await.unwrap();
    assert!(!path_b.exists());
    srv.abort();
}
