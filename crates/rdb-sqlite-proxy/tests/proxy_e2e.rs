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

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    let _env_guard = ENV_LOCK.lock().await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cabi_sqlite3_exec_callback_abort_stops_later_statements_and_preserves_changes() {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::ptr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use rdb_sqlite_proxy::cabi::{
        sqlite3_changes, sqlite3_close, sqlite3_errcode, sqlite3_exec, sqlite3_free,
        sqlite3_last_insert_rowid, sqlite3_open, SQLITE_ABORT, SQLITE_OK,
    };

    unsafe extern "C" fn abort_on_first_row(
        arg: *mut c_void,
        _ncols: c_int,
        _vals: *mut *mut c_char,
        _cols: *mut *mut c_char,
    ) -> c_int {
        let counter = &*(arg as *const AtomicUsize);
        counter.fetch_add(1, Ordering::SeqCst);
        1 // non-zero -> abort immediately
    }

    let _env_guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let token = "proxy-test-secret-token-16-1";
    std::env::set_var("RDB_AUTH_TOKEN", token);
    let (url, srv) = boot_hrana_orkv_server(&tmp.path().join("orkv_cabi"), token).await;
    std::env::set_var("RDB_SQLITE_SERVER", &url);

    let db_path = tmp.path().join("cabi_abort.db");
    let c_path = CString::new(db_path.to_str().unwrap()).unwrap();

    let (abort_rc, abort_errcode, abort_msg, rows_seen, changes_after_select, rowid_after_select) =
        tokio::task::spawn_blocking(move || unsafe {
            let mut db = ptr::null_mut();
            assert_eq!(sqlite3_open(c_path.as_ptr(), &mut db), SQLITE_OK);
            let setup = CString::new(
                "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);                  INSERT INTO t (v) VALUES ('a');                  INSERT INTO t (v) VALUES ('b');                  SELECT id, v FROM t;",
            )
            .unwrap();
            let mut errmsg = ptr::null_mut();
            assert_eq!(
                sqlite3_exec(db, setup.as_ptr(), None, ptr::null_mut(), &mut errmsg),
                SQLITE_OK
            );
            assert!(errmsg.is_null());
            // Trailing SELECT in pipeline must NOT wipe sqlite3_changes / last_insert_rowid!
            let ch = sqlite3_changes(db);
            let rid = sqlite3_last_insert_rowid(db);

            // Multi-statement sqlite3_exec WITH callback: statement 1 yields rows and aborts;
            // statement 2 (INSERT) MUST NOT execute on the server!
            let seen = AtomicUsize::new(0);
            let script = CString::new(
                "SELECT id, v FROM t; INSERT INTO t (v) VALUES ('should_not_exist');",
            )
            .unwrap();
            let rc = sqlite3_exec(
                db,
                script.as_ptr(),
                Some(abort_on_first_row),
                (&seen as *const AtomicUsize) as *mut c_void,
                &mut errmsg,
            );
            let code = sqlite3_errcode(db);
            assert!(!errmsg.is_null());
            let msg = CStr::from_ptr(errmsg).to_string_lossy().into_owned();
            sqlite3_free(errmsg as *mut c_void);
            sqlite3_free(ptr::null_mut()); // NULL free must be a safe no-op

            assert_eq!(sqlite3_close(db), SQLITE_OK);
            (rc, code, msg, seen.load(Ordering::SeqCst), ch, rid)
        })
        .await
        .unwrap();

    assert_eq!(abort_rc, SQLITE_ABORT);
    assert_eq!(abort_errcode, SQLITE_ABORT);
    assert_eq!(abort_msg, "query aborted");
    assert_eq!(rows_seen, 1);
    assert_eq!(changes_after_select, 1);
    assert_eq!(rowid_after_select, 2);

    // Verify statement 2 ('should_not_exist') was NEVER executed on the server!
    let verify = SqliteFileProxy::open_with_server(
        db_path.to_str().unwrap(),
        Some(&url),
        true,
        false,
    )
    .unwrap();
    let cnt = verify
        .execute_async("SELECT COUNT(*) FROM t WHERE v = 'should_not_exist'", &[])
        .await
        .unwrap();
    assert_eq!(cnt.rows[0][0], RdbValue::Integer(0));
    verify.close_async().await;
    srv.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unix_uds_mixed_sync_async_tx_ddl_cache_and_session_limit_e2e() {
    let _env_guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let token = "proxy-uds-18-1-token";
    std::env::set_var("RDB_AUTH_TOKEN", token);

    let dir = tmp.path().join("orkv_uds_srv");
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
    let rt = hrana::baton::create_runtime(2, std::time::Duration::from_secs(60));
    let sock_path = tmp.path().join("hrana.sock");
    let unix_listener = tokio::net::UnixListener::bind(&sock_path).expect("bind uds");
    let srv_shared = Arc::clone(&shared);
    let srv_rt = Arc::clone(&rt);
    let srv = tokio::spawn(async move {
        while let Ok((sock, _)) = unix_listener.accept().await {
            let sh = Arc::clone(&srv_shared);
            let r = Arc::clone(&srv_rt);
            tokio::spawn(hrana::http::handle_stream(sock, sh, r, "unix".to_string()));
        }
    });
    let uds_url = format!("unix://{}", sock_path.display());

    // 1. Mixed execute_sync("BEGIN") -> execute_async("INSERT") -> execute_pipeline_async
    //    -> execute_sync("COMMIT") -> vacuum_into_proxy_async on the SAME SqliteFileProxy!
    let db_a = tmp.path().join("uds_a.db");
    let proxy = Arc::new(
        SqliteFileProxy::open_with_server(db_a.to_str().unwrap(), Some(&uds_url), false, true)
            .unwrap(),
    );
    proxy
        .execute_async("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", &[])
        .await
        .unwrap();

    let p_bg = Arc::clone(&proxy);
    tokio::task::spawn_blocking(move || p_bg.execute_sync("BEGIN", &[]))
        .await
        .unwrap()
        .unwrap();
    proxy
        .execute_async(
            "INSERT INTO t (id, v) VALUES (?, ?)",
            &[RdbValue::Integer(1), RdbValue::Text("from_async".into())],
        )
        .await
        .unwrap();
    proxy
        .execute_pipeline_async(&[(
            "INSERT INTO t (id, v) VALUES (?, ?)",
            vec![RdbValue::Integer(2), RdbValue::Text("from_pipe".into())],
        )])
        .await
        .unwrap();
    let p_cm = Arc::clone(&proxy);
    tokio::task::spawn_blocking(move || p_cm.execute_sync("COMMIT", &[]))
        .await
        .unwrap()
        .unwrap();

    // DDL on pinned RDBP stream must invalidate StreamStmtCache cleanly.
    proxy
        .execute_async("ALTER TABLE t ADD COLUMN extra INT", &[])
        .await
        .unwrap();
    let res = proxy
        .execute_async("SELECT id, v, extra FROM t ORDER BY id", &[])
        .await
        .unwrap();
    assert_eq!(res.rows.len(), 2);
    assert_eq!(res.rows[0][1], RdbValue::Text("from_async".into()));
    assert_eq!(res.rows[1][1], RdbValue::Text("from_pipe".into()));

    // 2. Enforce max_sessions=2 across live pinned RDBP UDS streams.
    let db_b = tmp.path().join("uds_b.db");
    let proxy2 =
        SqliteFileProxy::open_with_server(db_b.to_str().unwrap(), Some(&uds_url), false, true)
            .unwrap();
    proxy2.execute_async("SELECT 1", &[]).await.unwrap();

    let db_c = tmp.path().join("uds_c.db");
    let proxy3 =
        SqliteFileProxy::open_with_server(db_c.to_str().unwrap(), Some(&uds_url), false, true)
            .unwrap();
    let over_limit = proxy3.execute_async("SELECT 1", &[]).await;
    assert!(
        over_limit.is_err(),
        "3rd concurrent pinned RDBP stream must hit max_sessions=2 STREAM_LIMIT"
    );

    // Close proxy2 -> frees pinned slot -> proxy3 succeeds + VACUUM INTO works over UDS.
    proxy2.close_async().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    proxy3.execute_async("SELECT 1", &[]).await.unwrap();
    proxy3.close_async().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let backup_db = tmp.path().join("uds_backup.db");
    let copied = proxy.vacuum_into_proxy_async(&backup_db).await.unwrap();
    assert_eq!(copied, 2);
    proxy.close_async().await;
    srv.abort();
}
