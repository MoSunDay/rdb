//! 03-3 E2E (Part 1): JSON1 function family + depth guard, `json_each` TVF
//! (JOIN + HashSet IN/NOT IN with SQL NULL 3-valued logic), `IS`/`IS NOT`,
//! 2+ arg scalar MAX/MIN vs 1-arg aggregate, LENGTH, CAST, F32_BLOB & vector aliases.

use std::sync::{Arc, RwLock};

use rdb::sql::exec::{self, ExecOutcome, SqlSession};
use rdb::sql::parse::{bind_placeholders, parse_statement, placeholder_count};
use rdb::sql::storage::schema::Value;
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, monitor, state, store, topology};

fn shared(tag: &str) -> state::Shared {
    let dir = std::env::temp_dir().join(format!("rdb-033-e2e-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port: u16 = tag.parse().unwrap();
    let conf = conf::Config {
        bind: format!("127.0.0.1:{port}"),
        store_path: dir.to_str().unwrap().to_string(),
        raft_tcp_address: format!("127.0.0.1:{}", port + 100),
        raft_token: "test-token".into(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let st = store::open(
        store::data_path(&conf.store_path, &conf.bind)
            .to_str()
            .unwrap(),
    )
    .unwrap();
    state::Shared {
        mode: state::Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(state::stub_raft(&conf))),
        monitor: Arc::new(monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf,
    }
}

async fn ok(sh: &state::Shared, s: &mut SqlSession, sql: &str) -> ExecOutcome {
    exec::execute(sh, s, parse_statement(sql).unwrap())
        .await
        .unwrap_or_else(|e| panic!("SQL failed ({sql}): {e:?}"))
}

async fn qp(
    sh: &state::Shared,
    s: &mut SqlSession,
    sql: &str,
    params: &[Value],
) -> Vec<Vec<Value>> {
    let mut stmt = parse_statement(sql).unwrap();
    assert_eq!(placeholder_count(&stmt), params.len(), "param count: {sql}");
    bind_placeholders(&mut stmt, params).unwrap();
    match exec::execute(sh, s, stmt)
        .await
        .unwrap_or_else(|e| panic!("SQL failed ({sql}): {e:?}"))
    {
        ExecOutcome::Rows { rows, .. } => rows,
        other => panic!("expected Rows for {sql}, got {other:?}"),
    }
}

async fn q(sh: &state::Shared, s: &mut SqlSession, sql: &str) -> Vec<Vec<Value>> {
    match ok(sh, s, sql).await {
        ExecOutcome::Rows { rows, .. } => rows,
        other => panic!("expected Rows for {sql}, got {other:?}"),
    }
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

#[tokio::test]
async fn json_functions_and_depth_guard() {
    let sh = shared("33001");
    let mut se = SqlSession::default();
    let doc = r#"{"a":{"b":[10,20,30]},"name":"rdb","flag":true,"nil":null}"#;
    let r = qp(
        &sh,
        &mut se,
        "SELECT json_extract(?1, '$.a.b[0]'), json_extract(?1, '$.a.b[#-1]'), \
                json_extract(?1, '$.missing'), ?1 -> '$.name', ?1 ->> '$.name', \
                json_type(?1, '$.flag'), json_type(?1, '$.nil'), json_array_length(?1, '$.a.b'), \
                json_valid(?1), json_valid('{bad}')",
        &[s(doc)],
    )
    .await;
    assert_eq!(
        r[0],
        vec![
            Value::Int(10),
            Value::Int(30),
            Value::Null,
            s("\"rdb\""),
            s("rdb"),
            s("true"),
            s("null"),
            Value::Int(3),
            Value::Int(1),
            Value::Int(0),
        ]
    );

    let r2 = q(
        &sh,
        &mut se,
        "SELECT json_object('k', 1, 'v', 'ok'), json_array(1, 'two', NULL), \
                json_extract(json_set('{\"a\":1}', '$.b', 2, '$.a', 9), '$.a', '$.b'), \
                json_remove('{\"a\":1,\"b\":2}', '$.a')",
    )
    .await;
    assert_eq!(
        r2[0],
        vec![
            s("{\"k\":1,\"v\":\"ok\"}"),
            s("[1,\"two\",null]"),
            s("[9,2]"),
            s("{\"b\":2}")
        ]
    );

    let deep = format!("{}{}", "[".repeat(135), "]".repeat(135));
    assert_eq!(
        qp(&sh, &mut se, "SELECT json_valid(?1)", &[s(&deep)]).await,
        vec![vec![Value::Int(0)]]
    );
    let mut stmt = parse_statement("SELECT json_extract(?1, '$')").unwrap();
    bind_placeholders(&mut stmt, &[s(&deep)]).unwrap();
    assert!(exec::execute(&sh, &mut se, stmt)
        .await
        .unwrap_err()
        .msg
        .contains("depth"));
}

#[tokio::test]
async fn json_each_tvf_join_and_in_not_in_hashset() {
    let sh = shared("33002");
    let mut se = SqlSession::default();
    ok(
        &sh,
        &mut se,
        "CREATE TABLE nodes (id TEXT PRIMARY KEY, path TEXT NOT NULL)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO nodes VALUES ('n1','a.rs'), ('n2','b.rs'), ('n3','c.rs')",
    )
    .await;

    let payload = r#"[{"id":"n1","score":90},{"id":"n3","score":75}]"#;
    let joined = qp(
        &sh,
        &mut se,
        "SELECT n.id, json_extract(incoming.value, '$.score') AS sc \
         FROM json_each(?1) AS incoming JOIN nodes n ON n.id = json_extract(incoming.value, '$.id') \
         ORDER BY n.id",
        &[s(payload)],
    )
    .await;
    assert_eq!(
        joined,
        vec![vec![s("n1"), Value::Int(90)], vec![s("n3"), Value::Int(75)]]
    );

    let mut big: Vec<String> = (0..1000).map(|i| format!("\"f{i}.rs\"")).collect();
    big[500] = "\"b.rs\"".into();
    let big_json = format!("[{}]", big.join(","));
    assert_eq!(
        qp(
            &sh,
            &mut se,
            "SELECT id FROM nodes WHERE path IN (SELECT value FROM json_each(?1)) ORDER BY id",
            &[s(&big_json)]
        )
        .await,
        vec![vec![s("n2")]],
    );
    assert_eq!(
        qp(
            &sh,
            &mut se,
            "SELECT id FROM nodes WHERE path NOT IN (SELECT value FROM json_each(?1)) ORDER BY id",
            &[s(&big_json)]
        )
        .await,
        vec![vec![s("n1")], vec![s("n3")]],
    );
    assert!(qp(
        &sh,
        &mut se,
        "SELECT id FROM nodes WHERE path NOT IN (SELECT value FROM json_each(?1))",
        &[s(r#"["a.rs", null]"#)]
    )
    .await
    .is_empty());
    assert_eq!(
        qp(
            &sh,
            &mut se,
            "SELECT id FROM nodes WHERE path IN (SELECT value FROM json_each(?1))",
            &[s(r#"["a.rs", null]"#)]
        )
        .await,
        vec![vec![s("n1")]],
    );
}

#[tokio::test]
async fn is_not_scalar_max_min_cast_length_and_f32_blob_vectors() {
    let sh = shared("33003");
    let mut se = SqlSession::default();
    ok(
        &sh,
        &mut se,
        "CREATE TABLE players (id INT PRIMARY KEY, name TEXT, hp INT, tag TEXT)",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO players VALUES (1,'a',20,NULL), (2,'longname',80,'vip'), (3,'mid',50,'arc')",
    )
    .await;

    assert_eq!(
        q(
            &sh,
            &mut se,
            "SELECT id FROM players WHERE tag IS NOT 'arc' ORDER BY id"
        )
        .await,
        vec![vec![Value::Int(1)], vec![Value::Int(2)]],
    );
    assert_eq!(
        q(&sh, &mut se, "SELECT id FROM players WHERE tag IS NULL").await,
        vec![vec![Value::Int(1)]]
    );
    assert_eq!(
        q(&sh, &mut se, "SELECT MAX(0, hp - 30), MIN(100, hp + 50), IFNULL(tag, 'none') FROM players WHERE id = 1").await,
        vec![vec![Value::Int(0), Value::Int(70), s("none")]],
    );
    assert_eq!(
        q(&sh, &mut se, "SELECT MAX(hp), MIN(hp) FROM players").await,
        vec![vec![Value::Int(80), Value::Int(20)]]
    );
    assert_eq!(
        qp(&sh, &mut se, "SELECT name FROM players WHERE hp >= ?1 AND hp <= ?2 ORDER BY LENGTH(name) ASC LIMIT ?3", &[Value::Int(10), Value::Int(100), Value::Int(2)]).await,
        vec![vec![s("a")], vec![s("mid")]],
    );
    assert_eq!(
        q(&sh, &mut se, "SELECT CAST(123 AS TEXT), CAST('42' AS INTEGER), CAST('3.5' AS REAL), CAST('ab' AS BLOB)").await,
        vec![vec![s("123"), Value::Int(42), Value::Double(3.5), Value::Bytes(b"ab".to_vec())]],
    );

    ok(
        &sh,
        &mut se,
        "CREATE TABLE emb (id INTEGER PRIMARY KEY AUTOINCREMENT, v F32_BLOB(3))",
    )
    .await;
    ok(
        &sh,
        &mut se,
        "INSERT INTO emb (v) VALUES (vector32('[1.0, 0.0, 0.0]')), (vector32('[0.0, 1.0, 0.0]'))",
    )
    .await;
    let vr = q(
        &sh,
        &mut se,
        "SELECT id, vector_extract(v), vector_distance_cos(v, vector32('[1.0, 0.0, 0.0]')), \
                vector_distance_l2(v, vector32('[1.0, 0.0, 0.0]')), \
                vector_distance_dot(v, vector32('[1.0, 0.0, 0.0]')) FROM emb ORDER BY id",
    )
    .await;
    assert_eq!(vr.len(), 2);
    assert_eq!(vr[0][1], s("[1,0,0]"));
    assert_eq!(
        (&vr[0][2], &vr[0][3], &vr[0][4]),
        (
            &Value::Double(0.0),
            &Value::Double(0.0),
            &Value::Double(-1.0)
        )
    );
    assert_eq!(vr[1][2], Value::Double(1.0));
}
