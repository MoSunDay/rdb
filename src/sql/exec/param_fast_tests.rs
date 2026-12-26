//! Unit tests for `param_fast` zero-clone parameterized execution & composite index commit fast path (`19-1`).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::embedded::{EmbeddedDb, EmbeddedOpts, EmbeddedValue};
use crate::sql::exec::{self, ExecOutcome, SqlSession};
use crate::sql::index::{maintain, RowSide};
use crate::sql::parse::parse_statement;
use crate::sql::storage::catalog;
use crate::sql::storage::row;
use crate::sql::storage::schema::Value;
use crate::sql::tx;
use crate::sql::tx::session::commit_index_ops;
use crate::state::testutil;

#[tokio::test]
async fn param_fast_oltp_update_insert_select_and_query_only_parity() {
    let dir = tempfile::tempdir().unwrap();
    let db = EmbeddedDb::open(dir.path(), EmbeddedOpts::default()).unwrap();
    let conn = db.connect();
    conn.execute(
        "CREATE TABLE players (id INT PRIMARY KEY, gold INT NOT NULL, xp INT NOT NULL)",
        &[],
    )
    .await
    .unwrap();
    conn.execute(
        "CREATE TABLE orders (o_id INT PRIMARY KEY, o_w_id INT, o_d_id INT, o_amount INT)",
        &[],
    )
    .await
    .unwrap();
    conn.execute("CREATE INDEX idx_orders_wd ON orders (o_w_id, o_d_id)", &[])
        .await
        .unwrap();
    conn.execute(
        "INSERT INTO players VALUES (?, ?, ?)",
        &[EmbeddedValue::Integer(1), EmbeddedValue::Integer(1000), EmbeddedValue::Integer(0)],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO players VALUES (?, ?, ?)",
        &[EmbeddedValue::Integer(2), EmbeddedValue::Integer(1000), EmbeddedValue::Integer(0)],
    )
    .await
    .unwrap();

    // Multi-column parameterized UPDATE + composite-indexed INSERT inside explicit txn
    conn.execute("BEGIN", &[]).await.unwrap();
    conn.execute(
        "UPDATE players SET gold = gold - ?, xp = xp + ? WHERE id = ?",
        &[EmbeddedValue::Integer(125), EmbeddedValue::Integer(5), EmbeddedValue::Integer(1)],
    )
    .await
    .unwrap();
    conn.execute(
        "UPDATE players SET gold = gold + ?, xp = xp + ? WHERE id = ?",
        &[EmbeddedValue::Integer(125), EmbeddedValue::Integer(5), EmbeddedValue::Integer(2)],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO orders VALUES (?, ?, ?, ?)",
        &[
            EmbeddedValue::Integer(10),
            EmbeddedValue::Integer(1),
            EmbeddedValue::Integer(2),
            EmbeddedValue::Integer(125),
        ],
    )
    .await
    .unwrap();
    // Intra-txn point SELECT reads uncommitted staged overlay
    let r = conn
        .query_row("SELECT gold, xp FROM players WHERE id = ?", &[EmbeddedValue::Integer(1)])
        .await
        .unwrap();
    assert_eq!(r.values, &[EmbeddedValue::Integer(875), EmbeddedValue::Integer(5)]);

    // Duplicate PK inside txn must fail with DupEntry
    let dup = conn
        .execute(
            "INSERT INTO orders VALUES (?, ?, ?, ?)",
            &[
                EmbeddedValue::Integer(10),
                EmbeddedValue::Integer(1),
                EmbeddedValue::Integer(2),
                EmbeddedValue::Integer(999),
            ],
        )
        .await;
    assert!(dup.is_err(), "duplicate PK inside txn must error");
    conn.execute("COMMIT", &[]).await.unwrap();

    // Verify committed rows and composite index lookup work identically
    let p1 = conn
        .query_row("SELECT gold, xp FROM players WHERE id = ?", &[EmbeddedValue::Integer(1)])
        .await
        .unwrap();
    let p2 = conn
        .query_row("SELECT gold, xp FROM players WHERE id = ?", &[EmbeddedValue::Integer(2)])
        .await
        .unwrap();
    assert_eq!(p1.values, &[EmbeddedValue::Integer(875), EmbeddedValue::Integer(5)]);
    assert_eq!(p2.values, &[EmbeddedValue::Integer(1125), EmbeddedValue::Integer(5)]);
    let ord = conn
        .query_row("SELECT o_id, o_amount FROM orders WHERE o_w_id = 1 AND o_d_id = 2", &[])
        .await
        .unwrap();
    assert_eq!(ord.values, &[EmbeddedValue::Integer(10), EmbeddedValue::Integer(125)]);

    // Literal 2-col fast-path UPDATE (xianmeng_64c shape)
    conn.execute("BEGIN", &[]).await.unwrap();
    conn.execute("UPDATE players SET gold = gold - 75, xp = xp + 5 WHERE id = 1", &[])
        .await
        .unwrap();
    conn.execute("UPDATE players SET gold = gold + 75, xp = xp + 5 WHERE id = 2", &[])
        .await
        .unwrap();
    conn.execute("COMMIT", &[]).await.unwrap();
    let p1 = conn
        .query_row("SELECT gold, xp FROM players WHERE id = ?", &[EmbeddedValue::Integer(1)])
        .await
        .unwrap();
    assert_eq!(p1.values, &[EmbeddedValue::Integer(800), EmbeddedValue::Integer(10)]);

    // PRAGMA query_only blocks parameterized writes
    conn.execute("PRAGMA query_only = ON", &[]).await.unwrap();
    assert!(conn
        .execute(
            "UPDATE players SET gold = gold + ? WHERE id = ?",
            &[EmbeddedValue::Integer(1), EmbeddedValue::Integer(1)],
        )
        .await
        .is_err());
    conn.execute("PRAGMA query_only = OFF", &[]).await.unwrap();
}

#[tokio::test]
async fn composite_index_commit_fast_path_matches_maintain_byte_for_byte() {
    let mut cfg = testutil::test_config();
    cfg.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = testutil::shared_with(cfg);
    let mut sess = SqlSession::default();
    for sql in [
        "CREATE TABLE orders (o_id INT PRIMARY KEY, o_w_id INT, o_d_id INT, o_amt INT)",
        "CREATE INDEX idx_wd ON orders (o_w_id, o_d_id)",
        "INSERT INTO orders VALUES (1, 10, 20, 500)",
        "INSERT INTO orders VALUES (2, NULL, 30, 600)",
    ] {
        let st = parse_statement(sql).unwrap();
        exec::execute(&shared, &mut sess, st).await.unwrap();
    }
    let schema = Arc::new(catalog::lookup(&shared, "orders").unwrap().unwrap());
    let mut txn = tx::begin(&shared.sql_ts);
    let pk1 = row::pk_encode(&Value::Int(1)).unwrap();
    let pk2 = row::pk_encode(&Value::Int(2)).unwrap();
    let pk3 = row::pk_encode(&Value::Int(3)).unwrap();
    let old1 = vec![Value::Int(1), Value::Int(10), Value::Int(20), Value::Int(500)];
    let new1 = vec![Value::Int(1), Value::Int(10), Value::Int(25), Value::Int(500)];
    let old2 = vec![Value::Int(2), Value::Null, Value::Int(30), Value::Int(600)];
    let new3 = vec![Value::Int(3), Value::Int(11), Value::Null, Value::Int(700)];

    tx::session::stage_upsert_arc_pk(&mut txn, &schema, pk1.clone(), new1.clone(), Some(old1.clone()))
        .unwrap();
    tx::stage_delete_with_old(&mut txn, &schema, pk2.clone(), Some(old2.clone())).unwrap();
    tx::session::stage_upsert_arc_pk(&mut txn, &schema, pk3.clone(), new3.clone(), None).unwrap();

    let schemas = BTreeMap::from([(schema.id, Arc::clone(&schema))]);
    let mut fast_ops = commit_index_ops(&shared, &txn, &schemas).unwrap();
    let transitions = vec![
        maintain::Transition {
            old: Some(RowSide { pk_key: &pk1, values: &old1 }),
            new: Some(RowSide { pk_key: &pk1, values: &new1 }),
        },
        maintain::Transition {
            old: Some(RowSide { pk_key: &pk2, values: &old2 }),
            new: None,
        },
        maintain::Transition {
            old: None,
            new: Some(RowSide { pk_key: &pk3, values: &new3 }),
        },
    ];
    let mut ref_ops = maintain::batch_ops(&shared.store, &schema, &transitions).unwrap();
    fast_ops.sort();
    ref_ops.sort();
    assert_eq!(fast_ops, ref_ops, "fast composite index ops must match maintain::batch_ops byte-for-byte");

    let sel = parse_statement("SELECT o_amt FROM orders WHERE o_id = ?").unwrap();
    let out = super::try_execute_param_fast(&shared, &mut sess, &sel, &[Value::Int(999)])
        .await
        .unwrap()
        .expect("fast select should match");
    match out {
        ExecOutcome::Rows { rows, .. } => assert!(rows.is_empty()),
        other => panic!("unexpected outcome: {other:?}"),
    }
    tx::rollback(&shared.sql_ts, txn);
}
